use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use initd_config::{
    Manifest, OutputValue, PhaseValue, ProtocolCatalog, PublicationKindValue,
    SystemProtocolCatalog, ValidatedManifest,
};
use naos_idl::{CallError, ProtocolClientEndpoint, managed_service_launcher, service_directory};
use servicekit::managed_boot::{self as boot, Dependency};
use servicekit::{Context, sys};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep_until};

use crate::policy::{
    Exit, ReapOutcome, Restart, classify_reap, dependencies_changed, generation_matches,
    milliseconds, reap_with_force, restart_after_reap, start_before_deadline,
};
use crate::session::{SessionAvailability, SessionPlan};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Control {
    Run,
    Stop(Exit),
}

#[derive(Clone, Debug)]
struct Protocol {
    pub(crate) uuid: [u8; 16],
    pub(crate) kind: u8,
    pub(crate) binding: u8,
    pub(crate) min: u64,
    pub(crate) max: u64,
    pub(crate) features: u64,
}

impl Protocol {
    fn matches(&self, value: &service_directory::PublicationSnapshot) -> bool {
        value.publication_id != 0
            && value.kind == self.kind
            && value.binding == self.binding
            && value.protocol_uuid == self.uuid
            && (self.min..=self.max).contains(&value.revision)
            && value.features & self.features == self.features
    }
}

struct Publication {
    protocol: Protocol,
    provider: Option<usize>,
}

struct Service {
    name: String,
    inputs: Vec<String>,
    gates: Vec<String>,
    ready: Vec<String>,
    timeout: Duration,
    grace: Duration,
    restart: Restart,
    oom_protect: bool,
    uses_logd: bool,
    credentials: Option<(u32, u32)>,
}

fn resolve_service_credentials(
    user: Option<&str>,
    group: Option<&str>,
) -> Option<(u32, u32)> {
    if user.is_none() && group.is_none() {
        return None;
    }
    let resolve_id = |spec: &str, is_group: bool| -> u32 {
        if let Ok(id) = spec.parse::<u32>() {
            return id;
        }
        match spec {
            "root" => return 0,
            "nobody" | "nogroup" => return 65534,
            _ => {}
        }
        let path = if is_group { "/etc/group" } else { "/etc/passwd" };
        if let Ok(text) = std::fs::read_to_string(path) {
            for line in text.lines() {
                let mut fields = line.trim().split(':');
                let Some(name) = fields.next() else { continue };
                let _pw = fields.next();
                let Some(id_str) = fields.next() else { continue };
                if name == spec {
                    if let Ok(id) = id_str.parse::<u32>() {
                        return id;
                    }
                }
            }
        }
        65534
    };
    let uid = user.map(|u| resolve_id(u, false)).unwrap_or(0);
    let gid = group.map(|g| resolve_id(g, true)).unwrap_or(uid);
    if uid == 0 && gid == 0 {
        None
    } else {
        Some((uid, gid))
    }
}

struct Plan {
    services: Vec<Service>,
    publications: BTreeMap<String, Publication>,
    session: Option<SessionPlan>,
    logd_slot: Option<usize>,
}

type Snapshots = BTreeMap<String, service_directory::PublicationSnapshot>;

enum State {
    Idle,
    Active {
        control: watch::Sender<Control>,
        inputs: Vec<Dependency>,
        deadline: Instant,
        owner: Option<u64>,
        ready_at: Option<Instant>,
        stop: Option<Exit>,
    },
    Backoff(Instant),
    Retired,
}

struct Slot {
    state: State,
    delay: Duration,
    generation: u64,
}

enum ProcessEvent {
    Started {
        slot: usize,
        generation: u64,
        owner: u64,
    },
    Exited {
        slot: usize,
        generation: u64,
        exit: Exit,
    },
    Unreaped {
        slot: usize,
        generation: u64,
    },
}

type PublicationEvent = (
    String,
    Result<service_directory::PublicationSnapshot, CallError>,
);

async fn follow_publication(
    directory: Arc<ProtocolClientEndpoint>,
    uri: String,
    events: mpsc::Sender<PublicationEvent>,
) {
    let mut current =
        boot::inspect(&directory, &uri, Instant::now() + Duration::from_secs(30)).await;
    loop {
        let observed = current.as_ref().ok().map(|value| value.publication_id);
        if events.send((uri.clone(), current)).await.is_err() {
            return;
        }
        let Some(observed) = observed else { return };
        let deadline = Instant::now() + Duration::from_secs(30);
        current = loop {
            match boot::watch(&directory, &uri, observed).await {
                Err(CallError::Outcome {
                    protocol_error: -28,
                    ..
                }) if Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                result => break result,
            }
        };
    }
}

pub(crate) async fn stop_and_reap(
    process: &ProtocolClientEndpoint,
    grace: Duration,
    wait: std::pin::Pin<
        &mut impl Future<Output = Result<naos_idl::process::wait_response, CallError>>,
    >,
) -> Result<(), CallError> {
    let grace_end = Instant::now() + grace;
    let _ = boot::terminate(process, false, grace_end).await;
    let result = reap_with_force(
        grace_end,
        Duration::from_secs(5),
        wait,
        |force_end| async move {
            match boot::terminate(process, true, force_end).await {
                Ok(())
                | Err(CallError::Outcome {
                    protocol_error: -2, ..
                }) => Ok(()),
                Err(error) => Err(error),
            }
        },
    )
    .await?;
    stopped(process, result, Instant::now() + Duration::from_secs(1)).await
}

async fn stopped(
    process: &ProtocolClientEndpoint,
    result: Result<naos_idl::process::wait_response, CallError>,
    deadline: Instant,
) -> Result<(), CallError> {
    match result {
        Ok(_) => Ok(()),
        Err(
            error @ CallError::Outcome {
                protocol_error: -10,
                ..
            },
        ) => {
            if boot::process_identity(process, deadline).await?.start_state == 2 {
                Ok(())
            } else {
                Err(error)
            }
        }
        Err(error) => Err(error),
    }
}
async fn run_service(
    launcher: Arc<ProtocolClientEndpoint>,
    name: String,
    inputs: Vec<Dependency>,
    deadline: Instant,
    grace: Duration,
    oom_protect: bool,
    credentials: Option<(u32, u32)>,
    mut control: watch::Receiver<Control>,
    events: mpsc::Sender<ProcessEvent>,
    slot: usize,
    generation: u64,
) {
    let exit = |exit| ProcessEvent::Exited {
        slot,
        generation,
        exit,
    };
    let (process, pid) = match boot::prepare(&launcher, &name, &inputs, deadline).await {
        Ok(value) => value,
        Err(error) => {
            log::warn!("service={name} generation={generation} prepare failed error={error:?}");
            let result = match *control.borrow() {
                Control::Stop(reason) => reason,
                Control::Run if boot::stale_publication(error) => Exit::Dependency,
                Control::Run => Exit::Failed,
            };
            let _ = events.send(exit(result)).await;
            return;
        }
    };
    let process = boot::endpoint(process);
    let identity = match boot::process_identity(&process, deadline).await {
        Ok(identity) if identity.pid == pid && identity.instance_id != 0 => identity,
        _ => {
            drop(process);
            let _ = events.send(exit(Exit::Failed)).await;
            return;
        }
    };
    let before_start = *control.borrow();
    if let Control::Stop(reason) = before_start {
        drop(process);
        let _ = events.send(exit(reason)).await;
        return;
    }
    if oom_protect {
        if let Err(error) = boot::set_oom_score_adj(&process, -1000, deadline).await {
            log::warn!("service={name} pid={pid} failed to apply oom_protect: {error:?}");
        }
    }
    if let Some((uid, gid)) = credentials {
        if let Err(error) = boot::set_credentials(&process, uid, gid, deadline).await {
            log::warn!(
                "service={name} pid={pid} failed to drop privileges to {uid}:{gid}: {error:?}"
            );
            drop(process);
            let _ = events.send(exit(Exit::Failed)).await;
            return;
        }
    }
    let started = start_before_deadline(deadline, boot::start(&process, deadline)).await;
    if let Err(error) = started {
        if boot::start_rejected(error) {
            log::warn!(
                "service={name} generation={generation} start rejected pid={pid} error={error:?}"
            );
            drop(process);
            let _ = events
                .send(exit(if boot::stale_publication(error) {
                    Exit::Dependency
                } else {
                    Exit::Failed
                }))
                .await;
            return;
        }
    }
    let wait = boot::wait_exit(&process);
    tokio::pin!(wait);
    if let Err(error) = started {
        log::warn!("service={name} generation={generation} start failed pid={pid} error={error:?}");
        let event = match classify_reap(stop_and_reap(&process, grace, wait.as_mut()).await) {
            ReapOutcome::Reaped => exit(Exit::Failed),
            ReapOutcome::Unreaped => ProcessEvent::Unreaped { slot, generation },
        };
        let _ = events.send(event).await;
        return;
    }

    if events
        .send(ProcessEvent::Started {
            slot,
            generation,
            owner: identity.instance_id,
        })
        .await
        .is_err()
    {
        let _ = stop_and_reap(&process, grace, wait.as_mut()).await;
        return;
    }

    let stop = async {
        loop {
            if let Control::Stop(reason) = *control.borrow_and_update() {
                return reason;
            }
            if control.changed().await.is_err() {
                return Exit::Dependency;
            }
        }
    };
    let event = tokio::select! {
        biased;
        result = &mut wait => match result {
            Ok(outcome) => {
                log::info!("service={name} generation={generation} exit pid={pid} status={}", outcome.status);
                exit(if outcome.pid == pid as i64 && outcome.status == 0 { Exit::Clean } else { Exit::Failed })
            }
            Err(error) => {
                log::error!("service={name} generation={generation} wait failed pid={pid} error={error:?}");
                ProcessEvent::Unreaped { slot, generation }
            }
        },
        reason = stop => {
            match classify_reap(stop_and_reap(&process, grace, wait.as_mut()).await) {
                ReapOutcome::Reaped => exit(reason),
                ReapOutcome::Unreaped => {
                    log::error!("service={name} generation={generation} stop failed pid={pid}");
                    ProcessEvent::Unreaped { slot, generation }
                }
            }
        }
    };
    let _ = events.send(event).await;
}

impl Plan {
    fn from_manifest(config: ValidatedManifest) -> Result<Self, String> {
        let catalog = SystemProtocolCatalog;
        let manifest = config.manifest;
        let mut services = Vec::new();
        let mut index_map = BTreeMap::new();
        for index in config.startup_order {
            let service = &manifest.services[index];
            if !matches!(service.phase, PhaseValue::System) {
                continue;
            }
            index_map.insert(index, services.len());
            let uses_logd = matches!(service.stdio.stdout, Some(OutputValue::Logd))
                || matches!(service.stdio.stderr, Some(OutputValue::Logd));
            services.push(Service {
                name: service.name.clone(),
                inputs: service
                    .requires
                    .iter()
                    .chain(&service.when_present)
                    .cloned()
                    .collect(),
                gates: service.when_present.clone(),
                ready: service.ready.uris.clone(),
                timeout: milliseconds(service.ready.timeout_ms, 30_000),
                grace: milliseconds(service.stop_grace_ms, 2000),
                restart: Restart::from_config(&service.restart),
                oom_protect: service.oom_protect,
                uses_logd,
                credentials: resolve_service_credentials(
                    service.user.as_deref(),
                    service.group.as_deref(),
                ),
            });
        }
        let session = manifest.session.as_ref().map(SessionPlan::from_config);
        let mut needed = std::collections::BTreeSet::new();
        for service in &services {
            needed.extend(service.inputs.iter().cloned());
            needed.extend(service.ready.iter().cloned());
        }
        if let Some(session) = &session {
            needed.insert(session.terminal_uri.clone());
            needed.extend(session.frontend_uri.iter().cloned());
        }
        if needed.len() > boot::MAX_GRANTS {
            return Err("publication observation limit exceeded".into());
        }
        let mut publications = BTreeMap::new();
        for uri in needed {
            let provider = config
                .providers
                .get(&uri)
                .ok_or_else(|| format!("missing publication {uri}"))?;
            let (name, kind, min, max, bits, owner) = match *provider {
                initd_config::Provider::External(index) => {
                    let entry = &manifest.externals[index];
                    (
                        &entry.protocol,
                        entry.kind,
                        entry.min_revision,
                        entry.max_revision,
                        &entry.features,
                        None,
                    )
                }
                initd_config::Provider::Service(index) => {
                    let entry = manifest.services[index]
                        .provides
                        .iter()
                        .find(|entry| entry.uri == uri)
                        .ok_or_else(|| format!("provider omitted {uri}"))?;
                    (
                        &entry.protocol,
                        entry.kind,
                        entry.min_revision,
                        entry.max_revision,
                        &entry.features,
                        index_map.get(&index).copied(),
                    )
                }
            };
            let info = catalog
                .protocol(name)
                .ok_or_else(|| format!("unknown protocol {name}"))?;
            let (kind, binding) = match kind {
                PublicationKindValue::Listener => (2, sys::BINDING_SERVER_END),
                PublicationKindValue::Resource if name == "MemoryObject" => {
                    (1, sys::BINDING_MEMORY_OBJECT)
                }
                PublicationKindValue::Resource => (1, sys::BINDING_KERNEL_VIEW),
            };
            let features = bits.iter().fold(0, |mask, bit| mask | (1u64 << bit));
            publications.insert(
                uri,
                Publication {
                    protocol: Protocol {
                        uuid: info.uuid,
                        kind,
                        binding: binding as u8,
                        min: min.unwrap_or(info.revision),
                        max: max.unwrap_or(info.revision),
                        features,
                    },
                    provider: owner,
                },
            );
        }
        let logd_slot = publications
            .get(servicekit::uri::SYSTEM_LOG)
            .and_then(|pub_entry| pub_entry.provider);
        Ok(Self {
            services,
            publications,
            session,
            logd_slot,
        })
    }

    fn match_publication<'a>(
        &self,
        snapshots: &'a Snapshots,
        uri: &str,
    ) -> Option<&'a service_directory::PublicationSnapshot> {
        let value = snapshots.get(uri)?;
        let publication = self.publications.get(uri)?;
        publication.protocol.matches(value).then_some(value)
    }

    fn collect_inputs(
        &self,
        slots: &[Slot],
        healthy: &[bool],
        snapshots: &Snapshots,
        slot: usize,
    ) -> Option<Vec<Dependency>> {
        self.services[slot]
            .inputs
            .iter()
            .map(|uri| {
                let value = self.match_publication(snapshots, uri)?;
                if let Some(provider) = self.publications.get(uri)?.provider {
                    let State::Active {
                        owner: Some(owner), ..
                    } = &slots[provider].state
                    else {
                        return None;
                    };
                    if !healthy[provider] || *owner != value.owner_instance {
                        return None;
                    }
                }
                Some(Dependency {
                    uri: uri.clone(),
                    publication_id: value.publication_id,
                })
            })
            .collect()
    }

    fn outputs_ready(&self, snapshots: &Snapshots, slot: usize, owner: u64) -> bool {
        self.services[slot].ready.iter().all(|uri| {
            self.match_publication(snapshots, uri)
                .is_some_and(|value| value.owner_instance == owner)
        })
    }

    fn active_dependent(&self, slots: &[Slot], provider: usize) -> bool {
        self.services.iter().enumerate().any(|(index, service)| {
            matches!(slots[index].state, State::Active { .. })
                && service
                    .inputs
                    .iter()
                    .any(|uri| self.publications[uri].provider == Some(provider))
        })
    }
}

async fn supervise(
    plan: Plan,
    directory: Arc<ProtocolClientEndpoint>,
    launcher: Arc<ProtocolClientEndpoint>,
) -> Result<(), String> {
    let mut slots: Vec<_> = plan
        .services
        .iter()
        .map(|service| Slot {
            state: State::Idle,
            delay: service.restart.initial,
            generation: 0,
        })
        .collect();
    let (process_tx, mut process_rx) = mpsc::channel(128);
    let (publication_tx, mut publication_rx) = mpsc::channel(512);
    let mut tasks = tokio::task::JoinSet::new();
    for uri in plan.publications.keys() {
        tasks.spawn(follow_publication(
            directory.clone(),
            uri.clone(),
            publication_tx.clone(),
        ));
    }
    drop(publication_tx);
    let (session_tx, session_rx) = watch::channel(SessionAvailability::default());
    let mut session = plan.session.clone().map(|config| {
        let launcher = launcher.clone();
        tokio::spawn(async move { crate::session::supervise(config, launcher, session_rx).await })
    });
    let mut snapshots = Snapshots::new();
    let mut reported_conflicts = BTreeMap::<String, u64>::new();
    loop {
        // A batch of process exits is applied before interpreting publications.
        while let Ok(event) = process_rx.try_recv() {
            apply_process_event(&plan, &mut slots, event)?;
        }
        let now = Instant::now();
        let mut next = None::<Instant>;
        let mut healthy = vec![false; slots.len()];
        let mut stop = vec![None; slots.len()];
        for index in 0..slots.len() {
            let service = &plan.services[index];
            let generation = slots[index].generation;
            let inputs = plan.collect_inputs(&slots, &healthy, &snapshots, index);
            if let State::Active {
                inputs: expected,
                deadline,
                owner,
                ready_at,
                stop: pending,
                ..
            } = &mut slots[index].state
            {
                if pending.is_some() {
                    continue;
                }
                if let Some(owner) = *owner {
                    for uri in &service.ready {
                        let Some(value) = snapshots.get(uri) else {
                            continue;
                        };
                        if value.publication_id != 0
                            && value.owner_instance != owner
                            && reported_conflicts.get(uri) != Some(&value.publication_id)
                        {
                            reported_conflicts.insert(uri.clone(), value.publication_id);
                            log::warn!(
                                "service={} generation={generation} conflicting publication uri={uri} publication={} owner={} expected_owner={owner}",
                                service.name,
                                value.publication_id,
                                value.owner_instance
                            );
                        }
                    }
                }
                if dependencies_changed(expected, inputs.as_deref()) {
                    stop[index] = Some(Exit::Dependency);
                } else if let Some(instance) =
                    owner.filter(|owner| plan.outputs_ready(&snapshots, index, *owner))
                {
                    if ready_at.is_none() {
                        *ready_at = Some(now);
                        log::info!(
                            "service={} ready generation={generation} owner={instance}",
                            service.name
                        );
                    }
                    healthy[index] = true;
                } else if ready_at.is_some() {
                    stop[index] = Some(Exit::Dependency);
                } else if now >= *deadline {
                    stop[index] = Some(Exit::Failed);
                } else {
                    next = Some(next.map_or(*deadline, |next| next.min(*deadline)));
                }
            }
        }
        for index in (0..slots.len()).rev() {
            if let Some(reason) = stop[index] {
                if plan.active_dependent(&slots, index) {
                    continue;
                }
                if let State::Active { control, stop, .. } = &mut slots[index].state {
                    *stop = Some(reason);
                    let _ = control.send(Control::Stop(reason));
                }
            }
        }
        for index in 0..slots.len() {
            if let State::Backoff(until) = slots[index].state {
                if now < until {
                    next = Some(next.map_or(until, |next| next.min(until)));
                    continue;
                }
                slots[index].state = State::Idle;
            }
            if !matches!(slots[index].state, State::Idle) || plan.active_dependent(&slots, index) {
                continue;
            }
            if plan.services[index].uses_logd {
                if let Some(logd_slot) = plan.logd_slot {
                    if logd_slot != index
                        && !healthy[logd_slot]
                        && slots[logd_slot].generation <= 1
                        && matches!(
                            slots[logd_slot].state,
                            State::Idle | State::Active { ready_at: None, .. }
                        )
                    {
                        continue;
                    }
                }
            }
            let Some(inputs) = plan.collect_inputs(&slots, &healthy, &snapshots, index) else {
                continue;
            };
            let service = &plan.services[index];
            let deadline = now + service.timeout;
            let (control, receive) = watch::channel(Control::Run);
            slots[index].generation += 1;
            slots[index].state = State::Active {
                control,
                inputs: inputs.clone(),
                deadline,
                owner: None,
                ready_at: None,
                stop: None,
            };
            tasks.spawn(run_service(
                launcher.clone(),
                service.name.clone(),
                inputs,
                deadline,
                service.grace,
                service.oom_protect,
                service.credentials,
                receive,
                process_tx.clone(),
                index,
                slots[index].generation,
            ));
        }
        if let Some(session) = plan.session.as_ref() {
            let available = |uri: &str| {
                let value = plan.match_publication(&snapshots, uri)?;
                let publication = plan.publications.get(uri)?;
                if let Some(provider) = publication.provider {
                    let State::Active {
                        owner: Some(owner), ..
                    } = &slots[provider].state
                    else {
                        return None;
                    };
                    if !healthy[provider] || *owner != value.owner_instance {
                        return None;
                    }
                }
                Some(value.publication_id)
            };
            session_tx.send_if_modified(|state| {
                let updated = SessionAvailability {
                    terminal: available(&session.terminal_uri),
                    frontend: session.frontend_uri.as_deref().and_then(available),
                    frontend_unavailable: session.frontend_uri.as_ref().is_some_and(|uri| {
                        plan.publications[uri].provider.is_some_and(|provider| {
                            matches!(slots[provider].state, State::Retired | State::Backoff(_))
                                || plan.services[provider].gates.iter().any(|gate| {
                                    snapshots.contains_key(gate)
                                        && plan.match_publication(&snapshots, gate).is_none()
                                })
                        })
                    }),
                };
                if *state == updated {
                    return false;
                }
                *state = updated;
                true
            });
        }
        let alarm = async {
            if let Some(next) = next {
                sleep_until(next).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        let session_exit = async {
            match session.as_mut() {
                Some(session) => session.await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            Some(event) = process_rx.recv() => apply_process_event(&plan, &mut slots, event)?,
            Some((uri, value)) = publication_rx.recv() => {
                let value = value.map_err(|error| format!("observe uri={uri} error={error:?}"))?;
                snapshots.insert(uri, value);
            }
            result = session_exit => return result.map_err(|error| format!("session task: {error}"))?,
            Some(result) = tasks.join_next() => {
                result.map_err(|error| format!("supervision task: {error}"))?;
            }
            _ = alarm => {}
        }
    }
}

fn apply_process_event(plan: &Plan, slots: &mut [Slot], event: ProcessEvent) -> Result<(), String> {
    match event {
        ProcessEvent::Started {
            slot,
            generation,
            owner,
        } => {
            if generation_matches(slots[slot].generation, generation) {
                if let State::Active { owner: state, .. } = &mut slots[slot].state {
                    *state = Some(owner);
                }
            }
        }
        ProcessEvent::Exited {
            slot,
            generation,
            exit,
        } => {
            if !generation_matches(slots[slot].generation, generation) {
                return Ok(());
            }
            let restart = &plan.services[slot].restart;
            let record = &mut slots[slot];
            let (exit, ready_at) = match &record.state {
                State::Active { stop, ready_at, .. } => (stop.unwrap_or(exit), *ready_at),
                _ => return Ok(()),
            };
            let now = Instant::now();
            let stable_for = ready_at.map_or(Duration::ZERO, |ready| now.duration_since(ready));
            let action = match restart_after_reap(
                ReapOutcome::Reaped,
                *restart,
                exit,
                record.delay,
                stable_for,
            ) {
                Ok(action) => action,
                Err(_) => return Err("reaped process was marked unreaped".into()),
            };
            match action {
                crate::policy::ExitAction::Retire => record.state = State::Retired,
                crate::policy::ExitAction::WaitForDependency => record.state = State::Idle,
                crate::policy::ExitAction::Backoff { wait, next_delay } => {
                    record.delay = next_delay;
                    record.state = State::Backoff(now + wait);
                }
            }
        }
        ProcessEvent::Unreaped { slot, generation } => {
            if restart_after_reap(
                ReapOutcome::Unreaped,
                plan.services[slot].restart,
                Exit::Failed,
                slots[slot].delay,
                Duration::ZERO,
            )
            .is_ok()
            {
                return Err("unreaped process entered restart policy".into());
            }
            return Err(format!(
                "service={} generation={generation} could not reap process",
                plan.services[slot].name
            ));
        }
    }
    Ok(())
}

fn is_protected_process_name(raw_name: &str, protected_names: &[String]) -> bool {
    let base = raw_name.rsplit('/').next().unwrap_or(raw_name);
    protected_names
        .iter()
        .any(|p| p == raw_name || p == base || (p == "rootfsd" && matches!(base, "ext4d" | "exfatd")))
        || matches!(
            base,
            "initd"
                | "vfsd"
                | "ext4d"
                | "exfatd"
                | "platformd"
                | "pcied"
                | "virtioblkd"
                | "virtioiod"
                | "virtio-consoled"
                | "virtio-inputd"
                | "virtio-netd"
                | "virtio-rngd"
                | "idle"
                | "mm_reclaimd"
        )
}

async fn protect_boot_services_oom(
    status: &ProtocolClientEndpoint,
    my_pid: u64,
    protected_names: &[String],
) {
    let deadline = Instant::now() + Duration::from_secs(2);
    match boot::open_process_control(status, my_pid, deadline).await {
        Ok(proc_handle) => {
            let ep = boot::endpoint(proc_handle);
            if let Err(err) =
                boot::set_oom_score_adj(&ep, -1000, Instant::now() + Duration::from_secs(2)).await
            {
                log::warn!("initd: set_oom_score_adj self failed: {err:?}");
            }
        }
        Err(err) => log::warn!("initd: open_process_control self pid={my_pid} failed: {err:?}"),
    }

    let (raw_count, bytes) = match boot::read_process_snapshot_bytes(
        status,
        64 * 1024,
        Instant::now() + Duration::from_secs(2),
    )
    .await
    {
        Ok(val) => val,
        Err(err) => {
            log::warn!("initd: read_process_snapshot_bytes failed: {err:?}");
            return;
        }
    };

    let rec_size = core::mem::size_of::<naos_idl::system_status::SystemProcessSnapshotRecord>();
    let count = (raw_count as usize).min(bytes.len() / rec_size.max(1));
    let mut protected_count = 0usize;
    for i in 0..count {
        let start = i * rec_size;
        let mut decoder = naos_idl::Decoder::new(&bytes[start..start + rec_size]);
        let Ok(rec) = naos_idl::system_status::SystemProcessSnapshotRecord::decode(&mut decoder)
        else {
            continue;
        };
        if rec.status.pid <= 1 || rec.status.pid == my_pid || rec.status.rss_pages == 0 {
            continue;
        }
        let name_end = rec.name.iter().position(|&b| b == 0).unwrap_or(rec.name.len());
        let name = String::from_utf8_lossy(&rec.name[..name_end]);
        if !is_protected_process_name(name.as_ref(), protected_names) {
            continue;
        }
        if let Ok(proc_handle) = boot::open_process_control(
            status,
            rec.status.pid,
            Instant::now() + Duration::from_secs(2),
        )
        .await
        {
            let ep = boot::endpoint(proc_handle);
            if boot::set_oom_score_adj(&ep, -1000, Instant::now() + Duration::from_secs(2))
                .await
                .is_ok()
            {
                protected_count += 1;
            }
        }
    }
    log::info!("oom protection applied to initd and {protected_count} early services");
}

async fn policy_oom_terminate_victim(
    status: &ProtocolClientEndpoint,
    my_pid: u64,
    protected_names: &[String],
) {
    let Ok((raw_count, bytes)) =
        boot::read_process_snapshot_bytes(status, 64 * 1024, Instant::now() + Duration::from_secs(2)).await
    else {
        return;
    };

    let rec_size = core::mem::size_of::<naos_idl::system_status::SystemProcessSnapshotRecord>();
    let count = (raw_count as usize).min(bytes.len() / rec_size.max(1));
    let mut best_pid: u64 = 0;
    let mut best_rss: u64 = 0;
    let mut best_name = String::new();
    for i in 0..count {
        let start = i * rec_size;
        let mut decoder = naos_idl::Decoder::new(&bytes[start..start + rec_size]);
        let Ok(rec) = naos_idl::system_status::SystemProcessSnapshotRecord::decode(&mut decoder) else {
            continue;
        };
        if rec.status.pid <= 1 || rec.status.pid == my_pid || rec.status.rss_pages == 0 {
            continue;
        }
        let name_end = rec.name.iter().position(|&b| b == 0).unwrap_or(rec.name.len());
        let name = String::from_utf8_lossy(&rec.name[..name_end]);
        if is_protected_process_name(name.as_ref(), protected_names) {
            continue;
        }
        if rec.status.rss_pages > best_rss {
            best_rss = rec.status.rss_pages;
            best_pid = rec.status.pid;
            best_name = name.into_owned();
        }
    }

    if best_pid == 0 {
        return;
    }
    log::warn!(
        "initd policy OOM: terminating pid={} name={} rss_pages={}",
        best_pid,
        best_name,
        best_rss
    );
    if let Ok(proc_handle) =
        boot::open_process_control(status, best_pid, Instant::now() + Duration::from_secs(2)).await
    {
        let ep = boot::endpoint(proc_handle);
        let _ = boot::terminate(&ep, true, Instant::now() + Duration::from_secs(2)).await;
    }
}

async fn memory_pressure_monitor(
    directory: Arc<ProtocolClientEndpoint>,
    protected_names: Vec<String>,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let status = match boot::resolve(&directory, "naos://service/system/status", deadline).await {
        Ok(h) => Some(Arc::new(boot::endpoint(h))),
        Err(err) => {
            log::warn!("initd: resolve naos://service/system/status failed: {err:?}");
            None
        }
    };

    let my_pid = std::process::id() as u64;
    if let Some(ref status_ep) = status {
        protect_boot_services_oom(status_ep, my_pid, &protected_names).await;
    }

    let pressure_handle = match boot::resolve(&directory, "naos://kernel/memory/pressure", deadline).await {
        Ok(h) => h,
        Err(err) => {
            log::warn!("initd: resolve naos://kernel/memory/pressure failed: {err:?}");
            return;
        }
    };
    let pressure_ep = boot::endpoint(pressure_handle);

    let mut last_level = boot::MemoryPressureLevel::Normal;
    let mut critical_since: Option<Instant> = None;
    loop {
        let Some(level) = boot::wait_memory_pressure_change(&pressure_ep, last_level).await else {
            continue;
        };
        last_level = level;
        match level {
            boot::MemoryPressureLevel::Critical => {
                let start = *critical_since.get_or_insert_with(Instant::now);
                if start.elapsed() >= Duration::from_millis(500) {
                    if let Some(ref status_ep) = status {
                        policy_oom_terminate_victim(status_ep, my_pid, &protected_names).await;
                    }
                    critical_since = Some(Instant::now());
                }
            }
            _ => {
                critical_since = None;
            }
        }
    }
}

async fn run_supervisor(context: Context) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    let directory = Arc::new(boot::endpoint(
        boot::duplicate(context.service_directory_handle())
            .map_err(|error| format!("bootstrap directory: {error:?}"))?,
    ));
    let config = {
        let mapping = boot::map_configset(&directory, deadline)
            .await
            .map_err(|error| format!("map configset: {error:?}"))?;
        let bytes = mapping.as_slice();
        let digest = initd_config::sha256_hex(bytes);
        log::info!(
            "configset bytes={} sha256={}",
            bytes.len(),
            core::str::from_utf8(&digest).unwrap_or("")
        );
        let manifest = Manifest::parse(bytes)
            .and_then(|manifest| manifest.validate(&SystemProtocolCatalog))
            .map_err(|error| format!("configset error: {error:?}"))?;
        manifest
    };
    let protected_names: Vec<String> = config
        .manifest
        .services
        .iter()
        .filter(|s| s.oom_protect)
        .map(|s| s.name.clone())
        .collect();
    let plan = Plan::from_manifest(config)?;
    tokio::spawn(memory_pressure_monitor(directory.clone(), protected_names));
    let launcher = Arc::new(
        boot::connect(
            &directory,
            servicekit::uri::MANAGED_SERVICE_LAUNCHER,
            &managed_service_launcher::protocol_descriptor(),
            sys::PROTOCOL_RIGHT_INVOKE,
            deadline,
        )
        .await
        .map_err(|error| format!("connect managed launcher: {error:?}"))?,
    );
    supervise(plan, directory, launcher).await
}

pub(crate) async fn run(context: Context) -> i64 {
    match run_supervisor(context).await {
        Ok(()) => 0,
        Err(error) => {
            log::error!("supervision failed error={error}");
            1
        }
    }
}
