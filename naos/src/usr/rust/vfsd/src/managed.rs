//! Configset validation and kernel-owned managed boot preparation.

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::time::Duration;

use crate::hook_elf::kernel_accepts_hook_elf;
use initd_config::{Manifest, PhaseValue, ProtocolCatalog, SystemProtocolCatalog};
use naos_idl::{
    CallError, FailInvocation, MethodReply, OwnedHandle, ProtocolClientEndpoint,
    ProtocolServerEndpoint, ResourceTransferBuilder, boot_launch_control, directory, log_service,
    managed_service_launcher, service_directory, terminal_manager, terminal_slave,
};
use servicekit::{Context, managed_boot, managed_boot_call, sys};
use tokio::task::JoinSet;
use tokio::time::Instant;

const DISPLAY_RIGHT_WRITER: u64 = 1 << 3;
const SYSTEM_STATUS_RIGHT_INSPECT: u64 = 1 << 27;
const SYSTEM_STATUS_RIGHT_PROCESS_LIST: u64 = 1 << 42;
const SYSTEM_STATUS_RIGHT_PROCESS_CONTROL: u64 = 1 << 44;
const SYSTEM_INFO_RIGHT_INSPECT: u64 = 1 << 40;
const SYSTEM_INFO_RIGHT_PUBLISH: u64 = 1 << 41;

#[derive(Clone)]
pub struct BootPlan {
    pub manifest: initd_config::ValidatedManifest,
}

pub fn parse_config(bytes: &[u8]) -> Result<BootPlan, String> {
    let digest = initd_config::sha256_hex(bytes);
    log::info!(
        "boot configset bytes={} sha256={}",
        bytes.len(),
        core::str::from_utf8(&digest).unwrap_or("")
    );
    let manifest = Manifest::parse(bytes).map_err(|error| {
        alloc::format!(
            "{}: {} ({}:{})",
            error.field,
            error.message,
            error.line.unwrap_or(0),
            error.column.unwrap_or(0)
        )
    })?;
    let validated = manifest.validate(&SystemProtocolCatalog).map_err(|error| {
        alloc::format!(
            "{}: {} ({}:{})",
            error.field,
            error.message,
            error.line.unwrap_or(0),
            error.column.unwrap_or(0)
        )
    })?;
    Ok(BootPlan {
        manifest: validated,
    })
}

pub async fn precheck_required_modules(
    context: &Context,
    plan: &BootPlan,
    deadline: Instant,
) -> Result<(), CallError> {
    let directory = unsafe {
        managed_boot::endpoint(managed_boot::duplicate(context.service_directory_handle())?)
    };
    let catalog = SystemProtocolCatalog;
    let memory_object = catalog
        .protocol("MemoryObject")
        .ok_or(CallError::Status(sys::STATUS_INVALID_ARGUMENT))?;
    for token in &plan.manifest.manifest.boot.required_modules {
        match token.as_str() {
            "ld-naos" | "vfsd" | "platformd" | "pcied" | "rootfsd" => continue,
            token if token.starts_with("pdrv-") && token.len() > 5 => {
                let uri = alloc::format!("naos://service/boot/module/{token}");
                let publication = managed_boot::inspect(&directory, &uri, deadline).await?;
                if publication.publication_id == 0
                    || publication.kind != 1
                    || publication.owner_pid != 0
                    || publication.owner_instance != 0
                    || publication.protocol_uuid != memory_object.uuid
                    || publication.binding != sys::BINDING_MEMORY_OBJECT as u8
                {
                    return Err(CallError::Status(sys::STATUS_ACCESS_DENIED));
                }
            }
            _ => return Err(CallError::Status(sys::STATUS_INVALID_ARGUMENT)),
        }
    }
    for token in &plan.manifest.manifest.boot.library_modules {
        let uri = alloc::format!("naos://service/boot/module/{token}");
        let publication = managed_boot::inspect(&directory, &uri, deadline).await?;
        if publication.publication_id == 0
            || publication.kind != 1
            || publication.owner_pid != 0
            || publication.owner_instance != 0
            || publication.protocol_uuid != memory_object.uuid
            || publication.binding != sys::BINDING_MEMORY_OBJECT as u8
        {
            return Err(CallError::Status(sys::STATUS_ACCESS_DENIED));
        }
    }
    Ok(())
}

pub async fn read_configset(context: &Context, deadline: Instant) -> Result<Vec<u8>, CallError> {
    let mapped = managed_boot::map_configset(
        &unsafe {
            managed_boot::endpoint(managed_boot::duplicate(context.service_directory_handle())?)
        },
        deadline,
    )
    .await?;
    Ok(mapped.as_slice().to_vec())
}

fn encode_argv_env(argv: &[String], env: &BTreeMap<String, String>) -> Result<Vec<u8>, CallError> {
    if argv.len() > 256 || env.len() > 256 {
        return Err(CallError::Status(sys::STATUS_INVALID_ARGUMENT));
    }
    let mut encoded = Vec::new();
    encoded.extend_from_slice(&(argv.len() as u32).to_le_bytes());
    encoded.extend_from_slice(&(env.len() as u32).to_le_bytes());
    for value in argv
        .iter()
        .chain(env.iter().flat_map(|(key, value)| [key, value]))
    {
        if value.as_bytes().contains(&0) {
            return Err(CallError::Status(sys::STATUS_INVALID_ARGUMENT));
        }
        encoded.extend_from_slice(&(value.len() as u32).to_le_bytes());
        encoded.extend_from_slice(value.as_bytes());
    }
    if encoded.len() > 64 * 1024 {
        return Err(CallError::Status(sys::STATUS_INVALID_ARGUMENT));
    }
    Ok(encoded)
}

fn argv_env_object(
    argv: &[String],
    env: &BTreeMap<String, String>,
) -> Result<servicekit::memory::MemoryObject, CallError> {
    let bytes = encode_argv_env(argv, env)?;
    let object = servicekit::memory::MemoryObject::new_sealable(bytes.len())
        .map_err(|_| CallError::Status(sys::STATUS_RESOURCE_EXHAUSTED))?;
    object
        .write_at(0, &bytes)
        .map_err(|_| CallError::Status(sys::STATUS_IO_ERROR))?;
    Ok(object)
}

pub async fn open_launch_control(
    context: &Context,
    deadline: Instant,
) -> Result<ProtocolClientEndpoint, CallError> {
    let directory = unsafe {
        managed_boot::endpoint(managed_boot::duplicate(context.service_directory_handle())?)
    };
    let owned =
        managed_boot::resolve(&directory, servicekit::uri::BOOT_LAUNCH_CONTROL, deadline).await?;
    Ok(managed_boot::endpoint(owned))
}

pub async fn activate_boot_manager_view(
    context: &Context,
    plan: &BootPlan,
    deadline: Instant,
) -> Result<OwnedHandle, CallError> {
    let launch = open_launch_control(context, deadline).await?;
    let namespace = &plan.manifest.manifest.boot.namespace;
    let mut grants = Vec::new();
    add_namespace_grants(plan, namespace, &mut grants)?;
    add_boot_module_observe_grants(plan, &mut grants)?;
    let grant_bytes = managed_boot::encode_grants(&grants)?;
    let grant_table = if grant_bytes.is_empty() {
        None
    } else {
        Some(
            servicekit::memory::create_and_fill_read_only_async(&grant_bytes)
                .await
                .map_err(|_| CallError::Status(sys::STATUS_IO_ERROR))?,
        )
    };
    let mut resources = ResourceTransferBuilder::new();
    let grant_refs = match grant_table.as_ref() {
        Some(table) => vec![boot_launch_control::LaunchGrantTable {
            object: resources
                .push_duplicate(table)
                .map_err(CallError::Resource)?,
        }],
        None => Vec::new(),
    };
    let request = boot_launch_control::activate_boot_manager_request {
        grant_count: grants.len() as u32,
        derive_views: u8::from(namespace.derive_views),
        grants: grant_refs,
    };
    let (reply, mut received) = managed_boot::invoke(
        deadline,
        |budget| {
            let mut request_wire = vec![
                0;
                boot_launch_control::ACTIVATE_BOOT_MANAGER_REQUEST_HEADER_BYTES
                    + request.grants.len() * core::mem::size_of::<u32>()
            ];
            boot_launch_control::submit_activate_boot_manager(
                &launch,
                &request,
                resources,
                &mut request_wire,
                budget,
            )
        },
        |invocation| {
            let mut response_wire =
                [0; boot_launch_control::ACTIVATE_BOOT_MANAGER_RESPONSE_HEADER_BYTES];
            boot_launch_control::take_activate_boot_manager(invocation, &mut response_wire)
        },
    )
    .await?;
    received
        .take(reply.directory)
        .ok_or(CallError::InvalidHandle)
}

async fn current_dependencies(
    directory: &ProtocolClientEndpoint,
    uris: &[String],
    deadline: Instant,
) -> Result<(Vec<managed_boot::Dependency>, Vec<u8>), CallError> {
    let mut dependencies = Vec::with_capacity(uris.len());
    for uri in uris {
        let snapshot = managed_boot::inspect(directory, uri, deadline).await?;
        if snapshot.publication_id == 0 {
            return Err(CallError::Status(sys::STATUS_ACCESS_DENIED));
        }
        dependencies.push(managed_boot::Dependency {
            uri: uri.clone(),
            publication_id: snapshot.publication_id,
        });
    }
    let wire = managed_boot::encode_dependencies(&dependencies)?;
    Ok((dependencies, wire))
}

async fn prepare_early_role(
    context: &Context,
    launch: &ProtocolClientEndpoint,
    directory: &ProtocolClientEndpoint,
    plan: &BootPlan,
    service: &initd_config::Service,
    deadline: Instant,
) -> Result<(u64, u64, OwnedHandle), CallError> {
    // The role selects the kernel-admitted boot image lifecycle only. Its
    // ServiceDirectory authority always comes from this service's manifest.
    let role = match service.image.module.as_deref() {
        Some("platformd") => 1,
        Some("pcied") => 2,
        Some("rootfsd") => 3,
        _ => return Err(CallError::Status(sys::STATUS_ACCESS_DENIED)),
    };
    let (dependencies, wire) = current_dependencies(directory, &service.requires, deadline).await?;
    let mut argv = Vec::with_capacity(service.args.len() + 1);
    argv.push(
        service
            .image
            .module
            .as_deref()
            .unwrap_or(&service.name)
            .to_string(),
    );
    argv.extend(service.args.iter().cloned());
    let argv_env = argv_env_object(&argv, &service.env)?;
    let argv_env = servicekit::memory::into_immutable_async(argv_env)
        .await
        .map_err(|_| CallError::Status(sys::STATUS_IO_ERROR))?;
    let grants = service_grants(plan, service)?;
    let grant_wire = managed_boot::encode_grants(&grants)?;
    let grant_table = if grant_wire.is_empty() {
        None
    } else {
        Some(
            servicekit::memory::create_and_fill_read_only_async(&grant_wire)
                .await
                .map_err(|_| CallError::Status(sys::STATUS_IO_ERROR))?,
        )
    };
    let mut resources = ResourceTransferBuilder::new();
    let argv_env_slot = resources
        .push_duplicate(&argv_env)
        .map_err(|_| CallError::Status(sys::STATUS_INVALID_ARGUMENT))?;
    let grant_refs = match grant_table.as_ref() {
        Some(table) => vec![boot_launch_control::LaunchGrantTable {
            object: resources
                .push_duplicate(table)
                .map_err(CallError::Resource)?,
        }],
        None => Vec::new(),
    };
    let stdin = managed_boot::duplicate(context.stdin_stream())?;
    let stdout = managed_boot::duplicate(context.stdout_stream())?;
    let stderr = managed_boot::duplicate(context.stderr_stream())?;
    let (stdin_source, stdout_source, stderr_source) = stdio_selectors(
        service.stdio.stdin,
        service.stdio.stdout,
        service.stdio.stderr,
    );
    let stdin_slot = resources.push_move(stdin).map_err(CallError::Resource)?;
    let stdout_slot = resources.push_move(stdout).map_err(CallError::Resource)?;
    let stderr_slot = resources.push_move(stderr).map_err(CallError::Resource)?;
    let request = boot_launch_control::prepare_early_request {
        role,
        argv_env: argv_env_slot,
        dependency_count: dependencies.len() as u32,
        dependencies: &wire,
        stdin_stream: stdin_slot,
        stdout_stream: stdout_slot,
        stderr_stream: stderr_slot,
        stdin_source,
        stdout_source,
        stderr_source,
        grant_count: grants.len() as u32,
        derive_views: u8::from(service.namespace.derive_views),
        grants: grant_refs,
        allow_process_spawn: u8::from(service.allow_process_spawn),
    };
    let (reply, mut received) = managed_boot::invoke(
        deadline,
        |budget| {
            let mut request_wire = vec![
                0;
                boot_launch_control::PREPARE_EARLY_REQUEST_HEADER_BYTES
                    + wire.len()
                    + request.grants.len() * core::mem::size_of::<u32>()
            ];
            boot_launch_control::submit_prepare_early(
                launch,
                &request,
                resources,
                &mut request_wire,
                budget,
            )
        },
        |invocation| {
            let mut response_wire = [0; boot_launch_control::PREPARE_EARLY_RESPONSE_HEADER_BYTES];
            boot_launch_control::take_prepare_early(invocation, &mut response_wire)
        },
    )
    .await?;
    let process = received
        .take(reply.process)
        .ok_or(CallError::InvalidHandle)?;
    if reply.pid == 0 || reply.instance_id == 0 {
        return Err(CallError::InvalidInvocation);
    }
    Ok((reply.pid, reply.instance_id, process))
}

pub type EarlyMonitors = JoinSet<(u64, Result<i64, CallError>)>;

pub struct EarlyStartup {
    pub monitors: EarlyMonitors,
    pub instances: BTreeMap<usize, (u64, u64)>,
}

async fn wait_early_ready(
    directory: &ProtocolClientEndpoint,
    service: &initd_config::Service,
    pid: u64,
    instance_id: u64,
    deadline: Instant,
) -> Result<(), CallError> {
    for uri in &service.ready.uris {
        let publication = service
            .provides
            .iter()
            .find(|publication| publication.uri == *uri)
            .ok_or(CallError::Status(sys::STATUS_INVALID_ARGUMENT))?;
        let protocol = SystemProtocolCatalog
            .protocol(&publication.protocol)
            .ok_or(CallError::Status(sys::STATUS_INVALID_ARGUMENT))?;
        let (kind, binding) = match publication.kind {
            initd_config::PublicationKindValue::Listener => (2, sys::BINDING_SERVER_END as u8),
            initd_config::PublicationKindValue::Resource => (1, sys::BINDING_MEMORY_OBJECT as u8),
        };
        let features = feature_mask(&publication.features);
        let mut snapshot = managed_boot::inspect(directory, uri, deadline).await?;
        while snapshot.publication_id == 0 {
            snapshot = tokio::time::timeout_at(deadline, managed_boot::watch(directory, uri, 0))
                .await
                .map_err(|_| CallError::Status(sys::STATUS_WAIT_TIMED_OUT))??;
        }
        if snapshot.owner_pid != pid
            || snapshot.owner_instance != instance_id
            || snapshot.kind != kind
            || snapshot.binding != binding
            || snapshot.protocol_uuid != protocol.uuid
            || snapshot.revision < publication.min_revision.unwrap_or(protocol.revision)
            || snapshot.revision > publication.max_revision.unwrap_or(protocol.revision)
            || snapshot.features & features != features
        {
            log::error!(
                "boot role publication conflict service={} uri={uri} owner={}",
                service.name,
                snapshot.owner_instance
            );
            return Err(CallError::Status(sys::STATUS_ACCESS_DENIED));
        }
    }
    Ok(())
}

pub async fn start_early(
    context: &Context,
    plan: &BootPlan,
    deadline: Instant,
) -> Result<EarlyStartup, CallError> {
    let launch = open_launch_control(context, deadline).await?;
    let directory = unsafe {
        managed_boot::endpoint(managed_boot::duplicate(context.service_directory_handle())?)
    };
    let mut monitors = JoinSet::new();
    let mut instances = BTreeMap::new();
    for index in &plan.manifest.startup_order {
        let service = &plan.manifest.manifest.services[*index];
        if !matches!(service.phase, PhaseValue::Early) {
            continue;
        }
        let deadline = deadline.min(
            Instant::now()
                + Duration::from_millis(u64::from(service.ready.timeout_ms.unwrap_or(30_000))),
        );
        let role_name = service.image.module.as_deref().unwrap_or(&service.name);
        let prepare_result = tokio::select! {
            biased;
            exit = monitors.join_next(), if !monitors.is_empty() => {
                log::error!("early role exited before handoff outcome={exit:?}");
                return Err(CallError::Status(sys::STATUS_IO_ERROR));
            }
            result = prepare_early_role(context, &launch, &directory, plan, service, deadline) => result,
        };
        let (pid, instance_id, process) = match prepare_result {
            Ok(prepared) => prepared,
            Err(error) => {
                log::error!("early role preparation failed role={role_name} error={error:?}");
                return Err(error);
            }
        };
        let endpoint = managed_boot::endpoint(managed_boot::duplicate(process.get())?);
        let commit_result = tokio::select! {
            biased;
            exit = monitors.join_next(), if !monitors.is_empty() => {
                log::error!("early role exited before handoff outcome={exit:?}");
                return Err(CallError::Status(sys::STATUS_IO_ERROR));
            }
            result = managed_boot::start(&endpoint, deadline) => result,
        };
        if let Err(error) = commit_result {
            return Err(error);
        }
        monitors.spawn(async move {
            let endpoint = managed_boot::endpoint(process);
            (
                pid,
                managed_boot::wait_exit(&endpoint)
                    .await
                    .map(|outcome| outcome.status),
            )
        });
        instances.insert(*index, (pid, instance_id));
        log::info!(
            "boot role started role={}",
            service.image.module.as_deref().unwrap_or(&service.name)
        );
        tokio::select! {
            biased;
            exit = monitors.join_next() => {
                log::error!("early role exited before readiness outcome={exit:?}");
                return Err(CallError::Status(sys::STATUS_IO_ERROR));
            }
            result = wait_early_ready(&directory, service, pid, instance_id, deadline) => result?,
        }
    }
    Ok(EarlyStartup {
        monitors,
        instances,
    })
}

pub async fn commit_init_profiles(
    launch: &ProtocolClientEndpoint,
    filesystem_root: &ProtocolClientEndpoint,
    plan: &BootPlan,
    initd: &OwnedHandle,
    deadline: Instant,
) -> Result<(), CallError> {
    const HOOK_IMAGE: &str = "/bin/sh";
    let mut policies = Vec::new();
    let mut images = BTreeMap::new();
    let mut sealed_bytes = 0u64;
    let mut hook_argv = None;
    for (index, service) in plan.manifest.manifest.services.iter().enumerate() {
        if matches!(service.phase, PhaseValue::System) {
            let path = service
                .image
                .path
                .as_deref()
                .ok_or(CallError::Status(sys::STATUS_INVALID_ARGUMENT))?;
            let mut argv = vec![path.to_string()];
            argv.extend(service.args.iter().cloned());
            policies.push((
                index as u32 + 1,
                if service.allow_process_spawn { 4u8 } else { 1u8 },
                service.name.as_str(),
                path,
                argv,
                &service.env,
                service.root,
                service.stdio.stdin,
                service.stdio.stdout,
                service.stdio.stderr,
                service.requires.as_slice(),
                service.when_present.as_slice(),
            ));
        }
    }
    if let Some(session) = &plan.manifest.manifest.session {
        let argv = if session.shell.argv.is_empty() {
            vec![session.shell.path.clone()]
        } else {
            session.shell.argv.clone()
        };
        policies.push((
            0x7fff_ff01,
            2,
            "@shell",
            session.shell.path.as_str(),
            argv,
            &session.shell.env,
            initd_config::RootModeValue::System,
            Some(initd_config::StdinValue::Inherit),
            Some(initd_config::OutputValue::Inherit),
            Some(initd_config::OutputValue::Inherit),
            core::slice::from_ref(&session.terminal_uri),
            session
                .frontend_uri
                .as_ref()
                .map_or(&[][..], core::slice::from_ref),
        ));
    }

    // Charge all required service and shell images before considering the
    // optional hook, so the hook can never consume their sealed-image budget.
    for policy in &policies {
        let path = policy.3;
        if images.contains_key(path) {
            continue;
        }
        let (image, size) = materialize_path_from_root(filesystem_root, path, deadline).await?;
        sealed_bytes = sealed_bytes
            .checked_add(size)
            .filter(|total| *total <= plan.manifest.sealed_image_budget)
            .ok_or(CallError::Status(sys::STATUS_RESOURCE_EXHAUSTED))?;
        images.insert(path, image);
    }
    if let Some(session) = plan.manifest.manifest.session.as_ref() {
        let mut optional_interpreter = None;
        let interpreter_size = if images.contains_key(HOOK_IMAGE) {
            Some(0)
        } else {
            let interpreter_result =
                materialize_path_from_root(filesystem_root, HOOK_IMAGE, deadline).await;
            match interpreter_result {
                Ok((image, size)) if size <= 64 * 1024 * 1024 => {
                    match servicekit::memory::map_read_at(&image, 0, size as usize) {
                        Ok(mapped) if kernel_accepts_hook_elf(mapped.as_slice()) => {
                            optional_interpreter = Some(image);
                            Some(size)
                        }
                        Ok(_) => {
                            log::warn!(
                                "optional /etc/init.sh hook skipped: /bin/sh is not a supported ELF image"
                            );
                            None
                        }
                        Err(_) => {
                            log::warn!(
                                "optional /etc/init.sh hook skipped: unable to validate /bin/sh"
                            );
                            None
                        }
                    }
                }
                Ok(_) => {
                    log::warn!(
                        "optional /etc/init.sh hook skipped: /bin/sh exceeds the supported image size"
                    );
                    None
                }
                Err(CallError::Outcome {
                    protocol_error: -2, ..
                }) => None,
                Err(error) => {
                    log::warn!(
                        "optional /etc/init.sh hook skipped: interpreter preparation failed: {error:?}"
                    );
                    None
                }
            }
        };
        if let Some(interpreter_size) = interpreter_size {
            let hook_budget_fits = sealed_bytes
                .checked_add(interpreter_size)
                .is_some_and(|total| total <= plan.manifest.sealed_image_budget);
            if !hook_budget_fits {
                log::warn!(
                    "optional /etc/init.sh hook skipped: interpreter exceeds remaining sealed image budget"
                );
            } else {
                let hook_script_result =
                    materialize_path_from_root(filesystem_root, "/etc/init.sh", deadline).await;
                match hook_script_result {
                    Ok((script_object, script_size)) if script_size <= 64 * 1024 => {
                        match servicekit::memory::map_read_at(
                            &script_object,
                            0,
                            script_size as usize,
                        ) {
                            Ok(mapped) => match String::from_utf8(mapped.as_slice().to_vec()) {
                                Ok(script) => {
                                    let argv = vec![
                                        "sh".to_string(),
                                        "-c".to_string(),
                                        script,
                                        "/etc/init.sh".to_string(),
                                    ];
                                    match encode_argv_env(&argv, &session.shell.env) {
                                        Ok(_) => {
                                            if let Some(image) = optional_interpreter {
                                                images.insert(HOOK_IMAGE, image);
                                                sealed_bytes += interpreter_size;
                                            }
                                            hook_argv = Some(argv);
                                        }
                                        Err(error) => log::warn!(
                                            "optional /etc/init.sh hook skipped: launch arguments exceed encoding limits: {error:?}"
                                        ),
                                    }
                                }
                                Err(_) => log::warn!(
                                    "optional /etc/init.sh hook skipped: script is not UTF-8"
                                ),
                            },
                            Err(_) => log::warn!(
                                "optional /etc/init.sh hook skipped: unable to map script"
                            ),
                        }
                    }
                    Ok(_) => {
                        log::warn!("optional /etc/init.sh hook skipped: script exceeds 64 KiB")
                    }
                    Err(CallError::Outcome {
                        protocol_error: -2, ..
                    }) => {}
                    Err(error) => log::warn!(
                        "optional /etc/init.sh hook skipped: script preparation failed: {error:?}"
                    ),
                }
            }
        }
        if let Some(argv) = hook_argv {
            policies.push((
                0x7fff_ff02,
                3,
                "@hook",
                HOOK_IMAGE,
                argv,
                &session.shell.env,
                initd_config::RootModeValue::System,
                Some(initd_config::StdinValue::Eof),
                Some(initd_config::OutputValue::Klog),
                Some(initd_config::OutputValue::Klog),
                core::slice::from_ref(&session.terminal_uri),
                &[][..],
            ));
        }
    }
    let mut profile_count = policies.len() as u32;
    const generation: u32 = 1;
    for (
        policy_id,
        profile_kind,
        name,
        path,
        argv,
        env,
        root,
        stdin,
        stdout,
        stderr,
        required,
        optional,
    ) in policies
    {
        let mut stage_accepted = false;
        let result: Result<(), CallError> = async {
            let elf = match images.entry(path) {
                alloc::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
                alloc::collections::btree_map::Entry::Vacant(entry) => {
                    let (image, size) =
                        materialize_path_from_root(filesystem_root, path, deadline).await?;
                    sealed_bytes = sealed_bytes
                        .checked_add(size)
                        .filter(|total| *total <= plan.manifest.sealed_image_budget)
                        .ok_or(CallError::Status(sys::STATUS_RESOURCE_EXHAUSTED))?;
                    entry.insert(image)
                }
            };
            let argv_env = argv_env_object(&argv, env)?;
            let argv_env = servicekit::memory::into_immutable_async(argv_env)
                .await
                .map_err(|_| CallError::Status(sys::STATUS_IO_ERROR))?;
            let grants = profile_grants(plan, name)?;
            let grant_bytes = managed_boot::encode_grants(&grants)?;
            let grant_table = if grant_bytes.is_empty() {
                None
            } else {
                Some(
                    servicekit::memory::create_and_fill_read_only_async(&grant_bytes)
                        .await
                        .map_err(|_| CallError::Status(sys::STATUS_IO_ERROR))?,
                )
            };
            let dependency_wire = staged_dependencies(required, optional, profile_kind == 2)?;
            let dependency_count = (required.len() + optional.len()) as u32;
            let (stdin_source, stdout_source, stderr_source) = stdio_selectors(stdin, stdout, stderr);
            let root_mode = match root {
                initd_config::RootModeValue::None => 0,
                initd_config::RootModeValue::System => 1,
            };
            let mut resources = ResourceTransferBuilder::new();
            let elf_slot = resources.push_duplicate(elf).map_err(CallError::Resource)?;
            let argv_slot = resources
                .push_duplicate(&argv_env)
                .map_err(CallError::Resource)?;
            let grant_references = match grant_table.as_ref() {
                Some(table) => vec![boot_launch_control::LaunchGrantTable {
                    object: resources
                        .push_duplicate(table)
                        .map_err(CallError::Resource)?,
                }],
                None => Vec::new(),
            };
            let request = boot_launch_control::stage_profile_request {
                generation,
                policy_id,
                profile_kind,
                root_mode,
                image_path_size: path.len() as u32,
                image_path: path.as_bytes(),
                stdin_source,
                stdout_source,
                stderr_source,
                sealed_elf: elf_slot,
                argv_env: argv_slot,
                dependency_count,
                dependencies: &dependency_wire,
                grant_count: grants.len() as u32,
                grants: grant_references,
            };
            managed_boot::invoke(
                deadline,
                |budget| {
                    let mut wire = vec![
                        0;
                        boot_launch_control::STAGE_PROFILE_REQUEST_HEADER_BYTES
                            + dependency_wire.len()
                            + path.len()
                            + 16
                    ];
                    let invocation = boot_launch_control::submit_stage_profile(
                        launch, &request, resources, &mut wire, budget,
                    )?;
                    stage_accepted = true;
                    Ok(invocation)
                },
                |invocation| {
                    let mut wire = [0; boot_launch_control::STAGE_PROFILE_RESPONSE_HEADER_BYTES];
                    boot_launch_control::take_stage_profile(invocation, &mut wire)
                },
            )
            .await?;
            log::debug!(
                "boot profile staged generation={generation} service={name} image={path} root={root:?} stdio={stdin_source}/{stdout_source}/{stderr_source} requires={required:?} gates={optional:?} grants={grants:?}"
            );
            Ok(())
        }
        .await;
        if let Err(error) = result {
            let rejected_by_kernel = matches!(
                error,
                CallError::Outcome {
                    protocol_error,
                    ..
                } if protocol_error < 0
            );
            if profile_kind == 3 && (!stage_accepted || rejected_by_kernel) {
                log::warn!("optional /etc/init.sh hook skipped: profile staging failed: {error:?}");
                profile_count -= 1;
                continue;
            }
            return Err(error);
        }
    }
    let mut resources = ResourceTransferBuilder::new();
    let initd = resources
        .push_duplicate(initd)
        .map_err(CallError::Resource)?;
    let request = boot_launch_control::commit_profiles_request {
        generation,
        initd,
        profile_count,
    };
    let commit_result = managed_boot::invoke(
        deadline,
        |budget| {
            let mut wire = [0; boot_launch_control::COMMIT_PROFILES_REQUEST_HEADER_BYTES];
            boot_launch_control::submit_commit_profiles(
                launch, &request, resources, &mut wire, budget,
            )
        },
        |invocation| {
            let mut wire = [0; boot_launch_control::COMMIT_PROFILES_RESPONSE_HEADER_BYTES];
            boot_launch_control::take_commit_profiles(invocation, &mut wire)
        },
    )
    .await;
    commit_result?;
    Ok(())
}

pub async fn materialize_path(
    context: &Context,
    path: &str,
    deadline: Instant,
) -> Result<(OwnedHandle, u64), CallError> {
    let service_directory = service_directory_endpoint(context)?;
    let filesystem_root = connect_vfs_root(&service_directory, deadline).await?;
    materialize_path_from_root(&filesystem_root, path, deadline).await
}

pub fn service_directory_endpoint(context: &Context) -> Result<ProtocolClientEndpoint, CallError> {
    Ok(unsafe {
        managed_boot::endpoint(managed_boot::duplicate(context.service_directory_handle())?)
    })
}

pub async fn connect_vfs_root(
    service_directory: &ProtocolClientEndpoint,
    deadline: Instant,
) -> Result<ProtocolClientEndpoint, CallError> {
    managed_boot::connect(
        service_directory,
        servicekit::uri::FS_VFS,
        &directory::protocol_descriptor(),
        sys::PROTOCOL_RIGHT_INVOKE,
        deadline,
    )
    .await
}

async fn open_logd_stream(
    logd: &ProtocolClientEndpoint,
    unit: &str,
    stream_kind: u8,
    default_level: u8,
    deadline: Instant,
) -> Result<OwnedHandle, CallError> {
    let unit_bytes = &unit.as_bytes()[..unit.len().min(32)];
    let request = log_service::open_stream_request {
        pid: 0,
        stream_kind,
        default_level,
        flags: 0,
        unit: unit_bytes,
    };
    let (reply, mut resources) = managed_boot_call!(
        log_service::submit_open_stream,
        log_service::take_open_stream,
        logd,
        request,
        deadline,
        log_service::OPEN_STREAM_REQUEST_HEADER_BYTES + unit_bytes.len(),
        log_service::OPEN_STREAM_RESPONSE_HEADER_BYTES
    )?;
    resources
        .take(reply.stream)
        .ok_or(CallError::Status(sys::STATUS_INVALID_HANDLE))
}

pub async fn materialize_path_from_root(
    filesystem_root: &ProtocolClientEndpoint,
    path: &str,
    deadline: Instant,
) -> Result<(OwnedHandle, u64), CallError> {
    if !path.starts_with('/') || path.as_bytes().contains(&0) || path.len() > 4095 {
        return Err(CallError::Status(sys::STATUS_INVALID_ARGUMENT));
    }
    let request = directory::open_request {
        mode: 1,
        flags: 0,
        path: path.as_bytes(),
    };
    let (reply, mut resources) = managed_boot_call!(
        directory::submit_open,
        directory::take_open,
        filesystem_root,
        request,
        deadline,
        directory::OPEN_REQUEST_HEADER_BYTES + path.len(),
        directory::OPEN_RESPONSE_HEADER_BYTES
    )?;
    let file = resources
        .take(reply.object)
        .ok_or(CallError::InvalidHandle)?;
    let file = managed_boot::endpoint(file);
    managed_boot::materialize(&file, deadline).await
}

fn staged_dependencies(
    required: &[String],
    gated: &[String],
    allow_missing_gate: bool,
) -> Result<Vec<u8>, CallError> {
    let mut wire = Vec::new();
    for (uris, id) in [(required, 0u64), (gated, allow_missing_gate as u64)] {
        for uri in uris {
            if uri.is_empty() || uri.len() > managed_boot::MAX_URI_BYTES {
                return Err(CallError::Status(sys::STATUS_INVALID_ARGUMENT));
            }
            wire.extend_from_slice(&(uri.len() as u16).to_le_bytes());
            wire.extend_from_slice(&id.to_le_bytes());
            wire.extend_from_slice(uri.as_bytes());
        }
    }
    Ok(wire)
}

fn stdio_selectors(
    stdin: Option<initd_config::StdinValue>,
    stdout: Option<initd_config::OutputValue>,
    stderr: Option<initd_config::OutputValue>,
) -> (u8, u8, u8) {
    let stdin = match stdin.unwrap_or(initd_config::StdinValue::Eof) {
        initd_config::StdinValue::Eof => 1,
        initd_config::StdinValue::Inherit => 2,
    };
    let output = |source: Option<initd_config::OutputValue>| match source
        .unwrap_or(initd_config::OutputValue::Klog)
    {
        initd_config::OutputValue::Klog => 1,
        initd_config::OutputValue::Inherit
        | initd_config::OutputValue::Null
        | initd_config::OutputValue::Logd => 2,
    };
    (stdin, output(stdout), output(stderr))
}

fn profile_grants(plan: &BootPlan, name: &str) -> Result<Vec<managed_boot::Grant>, CallError> {
    let mut grants = Vec::new();
    if let Some(service) = plan
        .manifest
        .manifest
        .services
        .iter()
        .find(|service| service.name == name)
    {
        return service_grants(plan, service);
    } else if let Some(session) = &plan.manifest.manifest.session {
        add_namespace_grants(plan, &session.namespace, &mut grants)?;
        if name == "@hook" {
            add_namespace_grants(plan, &session.hook_namespace, &mut grants)?;
        }
        add_library_module_grants(plan, &mut grants)?;
    }
    Ok(grants)
}

fn service_grants(
    plan: &BootPlan,
    service: &initd_config::Service,
) -> Result<Vec<managed_boot::Grant>, CallError> {
    let mut grants = Vec::new();
    add_namespace_grants(plan, &service.namespace, &mut grants)?;
    add_library_module_grants(plan, &mut grants)?;
    for publication in &service.provides {
        let operation = match publication.kind {
            initd_config::PublicationKindValue::Listener => managed_boot::GrantOperation::Listen,
            initd_config::PublicationKindValue::Resource => managed_boot::GrantOperation::Register,
        };
        let mut grant = manifest_grant(
            plan,
            &publication.uri,
            &publication.protocol,
            operation,
            &[],
        )?;
        grant.min_revision = publication.min_revision.unwrap_or(grant.min_revision);
        grant.max_revision = publication.max_revision.unwrap_or(grant.max_revision);
        grant.features = feature_mask(&publication.features);
        if operation == managed_boot::GrantOperation::Register {
            grant.meta_rights |= sys::RIGHT_DUPLICATE | sys::RIGHT_TRANSFER;
            grant.protocol_rights = sys::PROTOCOL_RIGHT_INVOKE;
            if publication.protocol == "MemoryObject" {
                grant.protocol_rights |= sys::MEMORY_RIGHT_READ
                    | sys::MEMORY_RIGHT_WRITE
                    | sys::MEMORY_RIGHT_MAP
                    | sys::MEMORY_RIGHT_INFO
                    | sys::MEMORY_RIGHT_SEAL;
            }
        }
        grants.push(grant);
    }
    Ok(grants)
}

fn feature_mask(features: &[u8]) -> u64 {
    features.iter().fold(0, |mask, bit| mask | (1_u64 << *bit))
}

fn add_namespace_grants(
    plan: &BootPlan,
    namespace: &initd_config::Namespace,
    grants: &mut Vec<managed_boot::Grant>,
) -> Result<(), CallError> {
    for (items, operation) in [
        (&namespace.resolve, managed_boot::GrantOperation::Resolve),
        (&namespace.connect, managed_boot::GrantOperation::Connect),
        (&namespace.observe, managed_boot::GrantOperation::Observe),
        (&namespace.listen, managed_boot::GrantOperation::Listen),
    ] {
        for item in items {
            let grant = namespace_grant(plan, item, operation)?;
            merge_grant(grants, grant)?;
        }
    }
    Ok(())
}

fn add_library_module_grants(
    plan: &BootPlan,
    grants: &mut Vec<managed_boot::Grant>,
) -> Result<(), CallError> {
    let rights = [
        "memory_object_read".to_string(),
        "memory_object_map".to_string(),
        "memory_object_info".to_string(),
    ];
    for token in &plan.manifest.manifest.boot.library_modules {
        let uri = alloc::format!("naos://service/boot/module/{token}");
        let mut grant = manifest_grant(
            plan,
            &uri,
            "MemoryObject",
            managed_boot::GrantOperation::Resolve,
            &rights,
        )?;
        // The loader keeps one source handle for the mapped image and a
        // second local handle while scanning ELF metadata. DUPLICATE does not
        // grant TRANSFER, so this cannot re-export the boot image capability.
        grant.meta_rights |= sys::RIGHT_DUPLICATE;
        merge_grant(grants, grant)?;
    }
    Ok(())
}

fn add_boot_module_observe_grants(
    plan: &BootPlan,
    grants: &mut Vec<managed_boot::Grant>,
) -> Result<(), CallError> {
    for token in plan
        .manifest
        .manifest
        .boot
        .required_modules
        .iter()
        .chain(&plan.manifest.manifest.boot.library_modules)
    {
        if token == "configset" {
            continue;
        }
        let uri = alloc::format!("naos://service/boot/module/{token}");
        let grant = manifest_grant(
            plan,
            &uri,
            "MemoryObject",
            managed_boot::GrantOperation::Observe,
            &[],
        )?;
        merge_grant(grants, grant)?;
    }
    Ok(())
}

fn merge_grant(
    grants: &mut Vec<managed_boot::Grant>,
    grant: managed_boot::Grant,
) -> Result<(), CallError> {
    if let Some(existing) = grants
        .iter_mut()
        .find(|existing| existing.operation == grant.operation && existing.uri == grant.uri)
    {
        if existing.protocol_uuid != grant.protocol_uuid
            || existing.binding != grant.binding
            || existing.min_revision != grant.min_revision
            || existing.max_revision != grant.max_revision
            || existing.features != grant.features
        {
            return Err(CallError::Status(sys::STATUS_INVALID_ARGUMENT));
        }
        existing.protocol_rights |= grant.protocol_rights;
        existing.meta_rights |= grant.meta_rights;
    } else {
        grants.push(grant);
    }
    Ok(())
}

fn protocol_for_uri(plan: &BootPlan, uri: &str) -> Option<String> {
    for external in &plan.manifest.manifest.externals {
        if external.uri == uri {
            return Some(external.protocol.clone());
        }
    }
    for service in &plan.manifest.manifest.services {
        if let Some(publication) = service
            .provides
            .iter()
            .find(|publication| publication.uri == uri)
        {
            return Some(publication.protocol.clone());
        }
    }
    None
}

fn connect_rights_for_namespace(
    plan: &BootPlan,
    namespace: &initd_config::Namespace,
    uri: &str,
) -> Result<u64, CallError> {
    let grant =
        namespace_grant_for_uri(plan, namespace, managed_boot::GrantOperation::Connect, uri)?;
    Ok(grant.protocol_rights)
}

fn namespace_grant_for_uri(
    plan: &BootPlan,
    namespace: &initd_config::Namespace,
    operation: managed_boot::GrantOperation,
    uri: &str,
) -> Result<managed_boot::Grant, CallError> {
    let entries = match operation {
        managed_boot::GrantOperation::Resolve => &namespace.resolve,
        managed_boot::GrantOperation::Connect => &namespace.connect,
        managed_boot::GrantOperation::Observe => &namespace.observe,
        managed_boot::GrantOperation::Listen => &namespace.listen,
        managed_boot::GrantOperation::Register => {
            return Err(CallError::Status(sys::STATUS_INVALID_ARGUMENT));
        }
    };
    let entry = entries
        .iter()
        .find(|entry| entry.uri == uri)
        .ok_or(CallError::Status(sys::STATUS_ACCESS_DENIED))?;
    namespace_grant(plan, entry, operation)
}

fn namespace_grant(
    plan: &BootPlan,
    entry: &initd_config::Grant,
    operation: managed_boot::GrantOperation,
) -> Result<managed_boot::Grant, CallError> {
    let rights = if matches!(
        operation,
        managed_boot::GrantOperation::Observe | managed_boot::GrantOperation::Listen
    ) {
        &[]
    } else {
        entry.rights.as_slice()
    };
    let mut grant = manifest_grant(plan, &entry.uri, &entry.protocol, operation, rights)?;
    grant.meta_rights =
        entry
            .meta_rights
            .iter()
            .fold(sys::RIGHT_WAIT | sys::RIGHT_INSPECT, |mask, right| {
                mask | match right {
                    initd_config::MetaRightValue::Wait => sys::RIGHT_WAIT,
                    initd_config::MetaRightValue::Inspect => sys::RIGHT_INSPECT,
                    initd_config::MetaRightValue::Duplicate => sys::RIGHT_DUPLICATE,
                    initd_config::MetaRightValue::Transfer => sys::RIGHT_TRANSFER,
                }
            });
    grant.min_revision = entry.min_revision.unwrap_or(grant.min_revision);
    grant.max_revision = entry.max_revision.unwrap_or(grant.max_revision);
    grant.features = feature_mask(&entry.features);
    if operation == managed_boot::GrantOperation::Observe {
        grant.protocol_rights = sys::SERVICE_DIRECTORY_RIGHT_OBSERVE;
    }
    Ok(grant)
}

fn grant_right(protocol: &str, right: &str) -> Option<u64> {
    Some(match (protocol, right) {
        (_, "invoke") => sys::PROTOCOL_RIGHT_INVOKE,
        ("Framebuffer", "display_writer") => DISPLAY_RIGHT_WRITER,
        ("SystemStatus", "system_status_inspect") => SYSTEM_STATUS_RIGHT_INSPECT,
        ("SystemStatus", "system_status_process_list") => SYSTEM_STATUS_RIGHT_PROCESS_LIST,
        ("SystemStatus", "system_status_process_control") => SYSTEM_STATUS_RIGHT_PROCESS_CONTROL,
        ("SystemInfo", "system_info_inspect") => SYSTEM_INFO_RIGHT_INSPECT,
        ("SystemInfo", "system_info_publish") => SYSTEM_INFO_RIGHT_PUBLISH,
        ("TerminalManager", "terminal_console_master") => sys::TERMINAL_RIGHT_CONSOLE_MASTER,
        ("MemoryObject", "memory_object_read") => sys::MEMORY_RIGHT_READ,
        ("MemoryObject", "memory_object_map") => sys::MEMORY_RIGHT_MAP,
        ("MemoryObject", "memory_object_info") => sys::MEMORY_RIGHT_INFO,
        ("Vfs", "vfs_mount") => sys::VFS_RIGHT_MOUNT,
        ("Vfs", "vfs_inspect") => sys::VFS_RIGHT_INSPECT,
        ("PciBlockDeviceCatalog", "pci_block_catalog_list") => sys::PCI_BLOCK_CATALOG_RIGHT_LIST,
        ("PciBlockDeviceCatalog", "pci_block_catalog_open") => sys::PCI_BLOCK_CATALOG_RIGHT_OPEN,
        ("InputSeat", "input_monitor") => sys::INPUT_RIGHT_MONITOR,
        ("InputAdmin", "input_admin") => sys::INPUT_RIGHT_ADMIN,
        ("RtcClock", "rtc_admin") => sys::RTC_RIGHT_ADMIN,
        _ => return None,
    })
}

fn manifest_grant(
    plan: &BootPlan,
    uri: &str,
    protocol_name: &str,
    operation: managed_boot::GrantOperation,
    rights: &[String],
) -> Result<managed_boot::Grant, CallError> {
    let catalog = SystemProtocolCatalog;
    let protocol = catalog
        .protocol(protocol_name)
        .ok_or(CallError::Status(sys::STATUS_INVALID_ARGUMENT))?;
    let mut protocol_rights = 0;
    for right in rights {
        if !catalog.has_right(protocol_name, right) {
            return Err(CallError::Status(sys::STATUS_ACCESS_DENIED));
        }
        protocol_rights |= grant_right(protocol_name, right)
            .ok_or(CallError::Status(sys::STATUS_ACCESS_DENIED))?;
    }
    let binding = if protocol_name == "MemoryObject" {
        sys::BINDING_MEMORY_OBJECT
    } else if plan
        .manifest
        .manifest
        .externals
        .iter()
        .find(|publication| publication.uri == uri)
        .is_some_and(|publication| {
            matches!(
                publication.kind,
                initd_config::PublicationKindValue::Resource
            )
        })
        || plan
            .manifest
            .manifest
            .services
            .iter()
            .flat_map(|service| &service.provides)
            .find(|publication| publication.uri == uri)
            .is_some_and(|publication| {
                matches!(
                    publication.kind,
                    initd_config::PublicationKindValue::Resource
                )
            })
    {
        sys::BINDING_KERNEL_VIEW
    } else {
        sys::BINDING_SERVER_END
    };
    if operation == managed_boot::GrantOperation::Observe {
        protocol_rights = sys::SERVICE_DIRECTORY_RIGHT_OBSERVE;
    }
    Ok(managed_boot::Grant {
        uri: uri.to_string(),
        operation,
        binding: binding as u8,
        protocol_uuid: protocol.uuid,
        min_revision: protocol.revision,
        max_revision: protocol.revision,
        features: protocol.features,
        protocol_rights,
        meta_rights: match operation {
            managed_boot::GrantOperation::Observe => sys::RIGHT_WAIT | sys::RIGHT_INSPECT,
            managed_boot::GrantOperation::Resolve | managed_boot::GrantOperation::Connect => {
                sys::RIGHT_WAIT | sys::RIGHT_INSPECT
            }
            managed_boot::GrantOperation::Listen | managed_boot::GrantOperation::Register => {
                sys::RIGHT_WAIT | sys::RIGHT_INSPECT
            }
        },
    })
}

pub async fn derive_initd_view(
    context: &Context,
    plan: &BootPlan,
    deadline: Instant,
) -> Result<OwnedHandle, CallError> {
    let source = unsafe {
        managed_boot::endpoint(managed_boot::duplicate(context.service_directory_handle())?)
    };
    let mut grants = Vec::new();
    let mut observed = BTreeMap::<String, String>::new();
    for service in &plan.manifest.manifest.services {
        if !matches!(service.phase, PhaseValue::System) {
            continue;
        }
        for uri in service
            .requires
            .iter()
            .chain(service.ready.uris.iter())
            .chain(service.when_present.iter())
        {
            let protocol = protocol_for_uri(plan, uri)
                .ok_or(CallError::Status(sys::STATUS_INVALID_ARGUMENT))?;
            observed.insert(uri.clone(), protocol);
        }
    }
    if let Some(session) = &plan.manifest.manifest.session {
        observed
            .entry(session.terminal_uri.clone())
            .or_insert_with(|| "TerminalManager".into());
        if let Some(frontend) = &session.frontend_uri {
            observed
                .entry(frontend.clone())
                .or_insert_with(|| "ConsoleFrontend".into());
        }
    }
    if observed.len() + 4 > initd_config::MAX_SERVICE_DIRECTORY_GRANTS {
        return Err(CallError::Status(sys::STATUS_RESOURCE_EXHAUSTED));
    }
    for (uri, protocol) in observed {
        grants.push(manifest_grant(
            plan,
            &uri,
            &protocol,
            managed_boot::GrantOperation::Observe,
            &[],
        )?);
    }
    let boot_namespace = &plan.manifest.manifest.boot.namespace;
    grants.push(namespace_grant_for_uri(
        plan,
        boot_namespace,
        managed_boot::GrantOperation::Connect,
        servicekit::uri::MANAGED_SERVICE_LAUNCHER,
    )?);
    let mut configset = namespace_grant_for_uri(
        plan,
        boot_namespace,
        managed_boot::GrantOperation::Resolve,
        servicekit::uri::BOOT_CONFIGSET,
    )?;
    configset.meta_rights = sys::RIGHT_INSPECT;
    grants.push(configset);
    if let Ok(mut pressure) = namespace_grant_for_uri(
        plan,
        boot_namespace,
        managed_boot::GrantOperation::Resolve,
        "naos://kernel/memory/pressure",
    ) {
        pressure.meta_rights = sys::RIGHT_INSPECT | sys::RIGHT_WAIT;
        grants.push(pressure);
    }
    if let Ok(status) = namespace_grant_for_uri(
        plan,
        boot_namespace,
        managed_boot::GrantOperation::Resolve,
        "naos://service/system/status",
    ) {
        grants.push(status);
    }
    managed_boot::derive_view(&source, &grants, deadline).await
}

struct BrokerState {
    context: Context,
    plan: BootPlan,
    launch: ProtocolClientEndpoint,
    initd: OwnedHandle,
    root: OwnedHandle,
    cwd: OwnedHandle,
    init_instance: u64,
    early_instances: BTreeMap<usize, (u64, u64)>,
    terminal: std::sync::Mutex<Option<(u64, alloc::sync::Arc<OwnedHandle>)>>,
    service_instances: std::sync::Mutex<BTreeMap<usize, (u64, u64)>>,
}

/// Accept launcher clients independently so a slow process preparation does
/// not prevent the persistent listener from accepting another authorized
/// initd request. Each channel is serialized by its own task.
pub async fn serve_managed_launcher(
    listener: OwnedHandle,
    context: Context,
    plan: BootPlan,
    launch: ProtocolClientEndpoint,
    initd: OwnedHandle,
    root: OwnedHandle,
    cwd: OwnedHandle,
    init_instance: u64,
    early_instances: BTreeMap<usize, (u64, u64)>,
) -> Result<(), CallError> {
    let state = alloc::sync::Arc::new(BrokerState {
        context,
        plan,
        launch,
        initd,
        root,
        cwd,
        init_instance,
        early_instances,
        terminal: std::sync::Mutex::new(None),
        service_instances: std::sync::Mutex::new(BTreeMap::new()),
    });
    let mut peers = tokio::task::JoinSet::new();
    loop {
        if peers.len() >= 16 {
            let _ = peers.join_next().await;
            continue;
        }
        match servicekit::wait_ready_async(&[listener.get()], None).await {
            Ok(ready) if ready.readable => {}
            Ok(ready) if ready.read_closed || ready.error => return Ok(()),
            Ok(_) => continue,
            Err(sys::STATUS_WOULD_BLOCK) => continue,
            Err(sys::STATUS_PEER_CLOSED) => return Ok(()),
            Err(status) => return Err(CallError::Status(status)),
        }
        let endpoint = match servicekit::accept_listener(&listener) {
            Ok(endpoint) => endpoint,
            Err(CallError::Status(sys::STATUS_WOULD_BLOCK)) => continue,
            Err(CallError::Status(sys::STATUS_PEER_CLOSED)) => return Ok(()),
            Err(error) => return Err(error),
        };
        let state = state.clone();
        peers.spawn(async move {
            if let Err(error) = serve_launcher_peer(endpoint, state).await {
                log::debug!("managed launcher peer ended: {error:?}");
            }
        });
    }
}

async fn serve_launcher_peer(
    endpoint: ProtocolServerEndpoint,
    state: alloc::sync::Arc<BrokerState>,
) -> Result<(), CallError> {
    let mut request_wire = vec![0; 65_536];
    let mut reply_wire = vec![0; 65_536];
    loop {
        match servicekit::wait_ready_async(&[endpoint.get()], None).await {
            Ok(ready) if ready.readable => {}
            Ok(ready) if ready.read_closed || ready.error => return Ok(()),
            Ok(_) => continue,
            Err(sys::STATUS_WOULD_BLOCK) => continue,
            Err(sys::STATUS_PEER_CLOSED) => return Ok(()),
            Err(status) => return Err(CallError::Status(status)),
        }
        let incoming = match naos_idl::receive_request(&endpoint, &mut request_wire) {
            Ok(incoming) => incoming,
            Err(CallError::Status(sys::STATUS_PEER_CLOSED)) => return Ok(()),
            Err(CallError::Status(sys::STATUS_WOULD_BLOCK)) => continue,
            Err(error) => return Err(error),
        };
        dispatch_launcher_request(&state, incoming, &mut reply_wire).await?;
    }
}

async fn dispatch_launcher_request(
    state: &BrokerState,
    incoming: naos_idl::IncomingRequest<'_>,
    reply_wire: &mut [u8],
) -> Result<(), CallError> {
    if incoming.caller_instance != state.init_instance {
        if let Some(mut responder) = incoming.responder {
            responder
                .fail(FailInvocation::domain(errno(crate::errno::Errno::EAccess)))
                .map_err(CallError::Status)?;
        }
        return Ok(());
    }

    let method_id = incoming.method_id;
    let Some(mut responder) = incoming.responder else {
        return Ok(());
    };
    let protocol_violation = || FailInvocation::protocol_violation();
    match method_id {
        managed_service_launcher::METHOD_PREPARE => {
            let request = match managed_service_launcher::decode_prepare_request(incoming.wire) {
                Ok(request) => request,
                Err(_) => {
                    responder
                        .fail(protocol_violation())
                        .map_err(CallError::Status)?;
                    return Ok(());
                }
            };
            if managed_service_launcher::validate_prepare_request_received_resources(
                &request,
                &incoming.resources,
            )
            .is_err()
            {
                responder
                    .fail(protocol_violation())
                    .map_err(CallError::Status)?;
                return Ok(());
            }
            let mut handler = LauncherHandler { state };
            match handler.prepare(request).await {
                Ok(reply) => {
                    if managed_service_launcher::validate_prepare_response_resources(
                        &reply.response,
                        reply.resources.as_slice(),
                    )
                    .is_err()
                    {
                        responder
                            .fail(protocol_violation())
                            .map_err(CallError::Status)?;
                        return Ok(());
                    }
                    let written = match managed_service_launcher::encode_prepare_response(
                        &reply.response,
                        reply_wire,
                    ) {
                        Ok(written) => written,
                        Err(_) => {
                            responder
                                .fail(protocol_violation())
                                .map_err(CallError::Status)?;
                            return Ok(());
                        }
                    };
                    responder
                        .reply(&reply_wire[..written], reply.resources.as_slice())
                        .map_err(CallError::Status)?;
                    reply.resources.commit_move();
                }
                Err(failure) => responder.fail(failure).map_err(CallError::Status)?,
            }
        }
        managed_service_launcher::METHOD_OPEN_SESSION_TERMINAL => {
            let request =
                match managed_service_launcher::decode_open_session_terminal_request(incoming.wire)
                {
                    Ok(request) => request,
                    Err(_) => {
                        responder
                            .fail(protocol_violation())
                            .map_err(CallError::Status)?;
                        return Ok(());
                    }
                };
            if managed_service_launcher::validate_open_session_terminal_request_received_resources(
                &request,
                &incoming.resources,
            )
            .is_err()
            {
                responder
                    .fail(protocol_violation())
                    .map_err(CallError::Status)?;
                return Ok(());
            }
            let mut handler = LauncherHandler { state };
            match handler.open_session_terminal(request).await {
                Ok(reply) => {
                    if managed_service_launcher::validate_open_session_terminal_response_resources(
                        &reply.response,
                        reply.resources.as_slice(),
                    )
                    .is_err()
                    {
                        responder
                            .fail(protocol_violation())
                            .map_err(CallError::Status)?;
                        return Ok(());
                    }
                    let written =
                        match managed_service_launcher::encode_open_session_terminal_response(
                            &reply.response,
                            reply_wire,
                        ) {
                            Ok(written) => written,
                            Err(_) => {
                                responder
                                    .fail(protocol_violation())
                                    .map_err(CallError::Status)?;
                                return Ok(());
                            }
                        };
                    responder
                        .reply(&reply_wire[..written], reply.resources.as_slice())
                        .map_err(CallError::Status)?;
                    reply.resources.commit_move();
                }
                Err(failure) => responder.fail(failure).map_err(CallError::Status)?,
            }
        }
        _ => responder
            .fail(FailInvocation::unsupported())
            .map_err(CallError::Status)?,
    }
    Ok(())
}

fn errno(value: crate::errno::Errno) -> i64 {
    -(value.to_i32() as i64)
}

fn fail_call(error: CallError) -> FailInvocation {
    match error {
        CallError::Outcome {
            execution,
            reason,
            protocol_error,
        } => FailInvocation {
            execution,
            reason,
            protocol_error,
        },
        CallError::Status(sys::STATUS_WAIT_TIMED_OUT) => FailInvocation::domain(-110),
        CallError::Status(sys::STATUS_WOULD_BLOCK) => FailInvocation::domain(-11),
        CallError::Status(sys::STATUS_PEER_CLOSED) => {
            FailInvocation::not_delivered(naos_idl::REASON_PEER_CLOSED)
        }
        CallError::Status(sys::STATUS_ALREADY_CONSUMED) => FailInvocation::domain(-16),
        CallError::Status(sys::STATUS_OBJECT_REVOKED) => FailInvocation::domain(-116),
        CallError::Status(
            sys::STATUS_ACCESS_DENIED | sys::STATUS_WRONG_BINDING | sys::STATUS_WRONG_SCOPE,
        ) => FailInvocation::domain(-13),
        CallError::Status(sys::STATUS_INVALID_ARGUMENT | sys::STATUS_INVALID_MESSAGE) => {
            FailInvocation::domain(-22)
        }
        CallError::Status(sys::STATUS_RESOURCE_EXHAUSTED) => FailInvocation::domain(-12),
        CallError::Status(sys::STATUS_NOT_SUPPORTED) => FailInvocation::domain(-95),
        CallError::Status(_)
        | CallError::Codec(_)
        | CallError::Resource(_)
        | CallError::InvalidHandle
        | CallError::InvalidInvocation => FailInvocation::domain(-5),
    }
}

async fn wait_invocation(
    invocation: &naos_idl::Invocation,
    deadline: Instant,
) -> Result<(), CallError> {
    let budget = managed_boot::budget(deadline)?;
    let ready = servicekit::wait_ready_async(&[invocation.get()], Some(budget))
        .await
        .map_err(CallError::Status)?;
    if ready.readable {
        Ok(())
    } else {
        Err(CallError::Status(sys::STATUS_WAIT_TIMED_OUT))
    }
}

fn deadline_from_ticks(deadline_ticks: u64) -> Result<Instant, FailInvocation> {
    let remaining = deadline_ticks.saturating_sub(servicekit::monotonic_ticks());
    if remaining == 0 {
        return Err(FailInvocation::domain(-110));
    }
    Instant::now()
        .checked_add(Duration::from_micros(remaining))
        .ok_or_else(|| FailInvocation::domain(-22))
}

fn publication_contract(
    plan: &BootPlan,
    uri: &str,
) -> Result<(initd_config::ProtocolInfo, u8, u32, u64, u64, u64, bool), CallError> {
    let catalog = SystemProtocolCatalog;
    if let Some(publication) = plan
        .manifest
        .manifest
        .externals
        .iter()
        .find(|item| item.uri == uri)
    {
        let protocol = catalog
            .protocol(&publication.protocol)
            .ok_or(CallError::Status(sys::STATUS_INVALID_ARGUMENT))?;
        let binding = if publication.protocol == "MemoryObject" {
            sys::BINDING_MEMORY_OBJECT
        } else if matches!(
            publication.kind,
            initd_config::PublicationKindValue::Resource
        ) {
            sys::BINDING_KERNEL_VIEW
        } else {
            sys::BINDING_SERVER_END
        };
        let kind = if matches!(
            publication.kind,
            initd_config::PublicationKindValue::Resource
        ) {
            1
        } else {
            2
        };
        let features = publication
            .features
            .iter()
            .fold(0u64, |bits, feature| bits | (1u64 << *feature));
        return Ok((
            protocol,
            kind,
            binding,
            publication.min_revision.unwrap_or(protocol.revision),
            publication.max_revision.unwrap_or(protocol.revision),
            features,
            true,
        ));
    }
    for service in &plan.manifest.manifest.services {
        if let Some(publication) = service.provides.iter().find(|item| item.uri == uri) {
            let protocol = catalog
                .protocol(&publication.protocol)
                .ok_or(CallError::Status(sys::STATUS_INVALID_ARGUMENT))?;
            let binding = if publication.protocol == "MemoryObject" {
                sys::BINDING_MEMORY_OBJECT
            } else if matches!(
                publication.kind,
                initd_config::PublicationKindValue::Resource
            ) {
                sys::BINDING_KERNEL_VIEW
            } else {
                sys::BINDING_SERVER_END
            };
            let kind = if matches!(
                publication.kind,
                initd_config::PublicationKindValue::Resource
            ) {
                1
            } else {
                2
            };
            let features = publication
                .features
                .iter()
                .fold(0u64, |bits, feature| bits | (1u64 << *feature));
            return Ok((
                protocol,
                kind,
                binding,
                publication.min_revision.unwrap_or(protocol.revision),
                publication.max_revision.unwrap_or(protocol.revision),
                features,
                false,
            ));
        }
    }
    Err(CallError::Status(sys::STATUS_ACCESS_DENIED))
}

async fn verify_dependencies(
    state: &BrokerState,
    dependencies: &[managed_boot::Dependency],
    deadline: Instant,
) -> Result<(), CallError> {
    let directory = unsafe {
        managed_boot::endpoint(managed_boot::duplicate(
            state.context.service_directory_handle(),
        )?)
    };
    for dependency in dependencies {
        let (protocol, kind, binding, minimum, maximum, required_features, external) =
            publication_contract(&state.plan, &dependency.uri)?;
        let mut request_wire = vec![
            0;
            service_directory::INSPECT_PUBLICATION_REQUEST_HEADER_BYTES
                + dependency.uri.len()
        ];
        let mut invocation = service_directory::submit_inspect_publication(
            &directory,
            &service_directory::inspect_publication_request {
                uri: &dependency.uri,
            },
            ResourceTransferBuilder::new(),
            &mut request_wire,
            managed_boot::budget(deadline)?,
        )?;
        wait_invocation(&invocation, deadline).await?;
        let mut response_wire =
            vec![0; service_directory::INSPECT_PUBLICATION_RESPONSE_HEADER_BYTES];
        let snapshot =
            service_directory::take_inspect_publication(&mut invocation, &mut response_wire)?.value;
        let owner_matches = if external {
            true
        } else if let Some(initd_config::Provider::Service(index)) =
            state.plan.manifest.providers.get(&dependency.uri)
        {
            let provider = &state.plan.manifest.manifest.services[*index];
            match provider.phase {
                PhaseValue::Early => {
                    state.early_instances.get(index).copied()
                        == Some((snapshot.owner_pid, snapshot.owner_instance))
                }
                PhaseValue::System => {
                    let instances = state
                        .service_instances
                        .lock()
                        .map_err(|_| CallError::Status(sys::STATUS_IO_ERROR))?;
                    instances.get(index).copied()
                        == Some((snapshot.owner_pid, snapshot.owner_instance))
                }
            }
        } else {
            false
        };
        if snapshot.publication_id != dependency.publication_id
            || snapshot.kind != kind
            || snapshot.binding != binding as u8
            || snapshot.protocol_uuid != protocol.uuid
            || snapshot.revision < minimum
            || snapshot.revision > maximum
            || snapshot.features & required_features != required_features
            || !owner_matches
        {
            return Err(CallError::Outcome {
                execution: naos_idl::EXECUTION_NONE,
                reason: naos_idl::REASON_NONE,
                protocol_error: -116,
            });
        }
    }
    Ok(())
}

struct LauncherHandler<'a> {
    state: &'a BrokerState,
}

impl LauncherHandler<'_> {
    async fn prepare(
        &mut self,
        request: managed_service_launcher::prepare_request<'_>,
    ) -> Result<MethodReply<'static, managed_service_launcher::prepare_response>, FailInvocation>
    {
        let deadline = deadline_from_ticks(request.deadline_ticks)?;
        let dependencies =
            managed_boot::decode_dependencies(request.dependency_count, request.dependencies)
                .map_err(fail_call)?;
        let service = self
            .state
            .plan
            .manifest
            .manifest
            .services
            .iter()
            .enumerate()
            .find(|(_, service)| service.name == request.name);
        let session = self.state.plan.manifest.manifest.session.as_ref();
        let (profile_kind, policy_id, required, optional, root_mode, sources) =
            if let Some((index, service)) = service {
                if !matches!(service.phase, PhaseValue::System) {
                    return Err(FailInvocation::domain(errno(crate::errno::Errno::EAccess)));
                }
                let policy_id = index as u32 + 1;
                let required = service
                    .requires
                    .iter()
                    .chain(service.when_present.iter())
                    .cloned()
                    .collect::<Vec<_>>();
                (
                    if service.allow_process_spawn { 4u8 } else { 1u8 },
                    policy_id,
                    required,
                    Vec::new(),
                    matches!(service.root, initd_config::RootModeValue::System),
                    stdio_selectors(
                        service.stdio.stdin,
                        service.stdio.stdout,
                        service.stdio.stderr,
                    ),
                )
            } else if let Some(session) =
                session.filter(|_| request.name == "@shell" || request.name == "@hook")
            {
                let is_shell = request.name == "@shell";
                let required = vec![session.terminal_uri.clone()];
                let optional = if is_shell {
                    session.frontend_uri.iter().cloned().collect()
                } else {
                    Vec::new()
                };
                (
                    if is_shell { 2 } else { 3 },
                    if is_shell { 0x7fff_ff01 } else { 0x7fff_ff02 },
                    required,
                    optional,
                    true,
                    if is_shell { (2, 2, 2) } else { (1, 1, 1) },
                )
            } else {
                return Err(FailInvocation::domain(errno(crate::errno::Errno::EAccess)));
            };
        let mut expected = required.clone();
        expected.extend(optional.iter().cloned());
        expected.sort();
        let mut supplied: Vec<_> = dependencies
            .iter()
            .map(|dependency| dependency.uri.clone())
            .collect();
        supplied.sort();
        let required_present = required
            .iter()
            .all(|uri| supplied.binary_search(uri).is_ok());
        if !required_present
            || supplied
                .iter()
                .any(|uri| expected.binary_search(uri).is_err())
        {
            return Err(FailInvocation::domain(errno(crate::errno::Errno::EAccess)));
        }
        verify_dependencies(self.state, &dependencies, deadline)
            .await
            .map_err(fail_call)?;
        let launch = &self.state.launch;
        const generation: u32 = 1;
        let mut resources = ResourceTransferBuilder::new();
        let initd_slot = resources
            .push_duplicate(&self.state.initd)
            .map_err(|_| FailInvocation::domain(errno(crate::errno::Errno::EIo)))?;
        let mut roots = Vec::new();
        if root_mode {
            let root = clone_directory(&self.state.root, deadline)
                .await
                .map_err(fail_call)?;
            let cwd = clone_directory(&self.state.cwd, deadline)
                .await
                .map_err(fail_call)?;
            let root = resources
                .push_move(root)
                .map_err(|_| FailInvocation::domain(errno(crate::errno::Errno::EIo)))?;
            let cwd = resources
                .push_move(cwd)
                .map_err(|_| FailInvocation::domain(errno(crate::errno::Errno::EIo)))?;
            roots.push(boot_launch_control::LaunchRoot { root, cwd });
        }
        let mut stdio = Vec::new();
        let mut stdio_index = [u8::MAX; 3];
        if profile_kind == 2 {
            let terminal_id = dependencies
                .iter()
                .find(|dependency| dependency.uri == required[0])
                .map(|dependency| dependency.publication_id)
                .ok_or_else(|| FailInvocation::domain(-22))?;
            let anchor = self
                .state
                .terminal
                .lock()
                .map_err(|_| FailInvocation::domain(-5))?
                .as_ref()
                .filter(|(id, _)| *id == terminal_id)
                .map(|(_, handle)| handle.clone())
                .ok_or_else(|| FailInvocation::domain(-116))?;
            let slave = clone_terminal_slave(&anchor, deadline)
                .await
                .map_err(fail_call)?;
            // Keep the source binding only until the shell's own binding has
            // been cloned. Holding this anchor for the lifetime of vfsd keeps
            // ttyd's console pair open after consoled exits, so a replacement
            // consoled cannot create a new id-0 pair.
            let slot = resources
                .push_move(slave)
                .map_err(|_| FailInvocation::domain(errno(crate::errno::Errno::EIo)))?;
            let mut terminal = self
                .state
                .terminal
                .lock()
                .map_err(|_| FailInvocation::domain(-5))?;
            if terminal.as_ref().is_some_and(|(id, _)| *id == terminal_id) {
                terminal.take();
            }
            drop(terminal);
            stdio_index = [0; 3];
            stdio.push(boot_launch_control::LaunchStdio { stream: slot });
        } else if profile_kind == 1 || profile_kind == 4 {
            let service_ref = service.map(|(_, s)| s);
            let output_mode = |slot: usize| -> initd_config::OutputValue {
                let Some(s) = service_ref else {
                    return initd_config::OutputValue::Klog;
                };
                match slot {
                    1 => s.stdio.stdout.unwrap_or(initd_config::OutputValue::Klog),
                    _ => s.stdio.stderr.unwrap_or(initd_config::OutputValue::Klog),
                }
            };
            let mut logd_client: Option<ProtocolClientEndpoint> = None;
            let mut logd_failed = false;
            let mut sdir_ep: Option<ProtocolClientEndpoint> = None;
            for (index, source) in [sources.0, sources.1, sources.2].into_iter().enumerate() {
                if source != 2 {
                    continue;
                }
                let stream = if index == 0 {
                    managed_boot::duplicate(self.state.context.stdin_stream()).map_err(fail_call)?
                } else {
                    match output_mode(index) {
                        initd_config::OutputValue::Inherit => {
                            let raw = if index == 1 {
                                self.state.context.stdout_stream()
                            } else {
                                self.state.context.stderr_stream()
                            };
                            managed_boot::duplicate(raw).map_err(fail_call)?
                        }
                        initd_config::OutputValue::Null => {
                            if sdir_ep.is_none() {
                                sdir_ep = Some(
                                    service_directory_endpoint(&self.state.context)
                                        .map_err(fail_call)?,
                                );
                            }
                            let dir = sdir_ep.as_ref().expect("sdir_ep");
                            managed_boot::resolve(dir, servicekit::uri::KERNEL_NULL, deadline)
                                .await
                                .map_err(fail_call)?
                        }
                        initd_config::OutputValue::Logd => {
                            if sdir_ep.is_none() {
                                sdir_ep = Some(
                                    service_directory_endpoint(&self.state.context)
                                        .map_err(fail_call)?,
                                );
                            }
                            let dir = sdir_ep.as_ref().expect("sdir_ep");
                            let unit_name = service_ref.map_or("", |s| s.name.as_str());
                            let stream_kind = if index == 1 { 1u8 } else { 2u8 };
                            let default_level = if index == 1 { 2u8 } else { 3u8 };
                            let logd_deadline =
                                deadline.min(Instant::now() + Duration::from_secs(2));
                            let opened = if !logd_failed {
                                if logd_client.is_none() {
                                    match managed_boot::connect(
                                        dir,
                                        servicekit::uri::SYSTEM_LOG,
                                        &log_service::protocol_descriptor(),
                                        sys::PROTOCOL_RIGHT_INVOKE,
                                        logd_deadline,
                                    )
                                    .await
                                    {
                                        Ok(ep) => logd_client = Some(ep),
                                        Err(error) => {
                                            log::warn!(
                                                "logd unavailable for service={unit_name} slot={index}, falling back to klog: {error:?}"
                                            );
                                            logd_failed = true;
                                        }
                                    }
                                }
                                if let Some(client) = logd_client.as_ref() {
                                    match open_logd_stream(
                                        client,
                                        unit_name,
                                        stream_kind,
                                        default_level,
                                        logd_deadline,
                                    )
                                    .await
                                    {
                                        Ok(handle) => Some(handle),
                                        Err(error) => {
                                            log::warn!(
                                                "logd open_stream failed for service={unit_name} slot={index}, falling back to klog: {error:?}"
                                            );
                                            logd_failed = true;
                                            None
                                        }
                                    }
                                } else {
                                    None
                                }
                            } else {
                                None
                            };
                            match opened {
                                Some(handle) => handle,
                                None => managed_boot::resolve(
                                    dir,
                                    servicekit::uri::KERNEL_LOG_STREAM,
                                    deadline,
                                )
                                .await
                                .map_err(fail_call)?,
                            }
                        }
                        initd_config::OutputValue::Klog => unreachable!(),
                    }
                };
                let slot = resources
                    .push_move(stream)
                    .map_err(|_| FailInvocation::domain(errno(crate::errno::Errno::EIo)))?;
                stdio_index[index] = stdio.len() as u8;
                stdio.push(boot_launch_control::LaunchStdio { stream: slot });
            }
        }
        let (stdin_source, stdout_source, stderr_source) = sources;
        let request = boot_launch_control::prepare_system_request {
            generation,
            policy_id,
            initd: initd_slot,
            profile_kind,
            root_mode: if root_mode { 1 } else { 0 },
            stdin_source,
            stdout_source,
            stderr_source,
            dependency_count: dependencies.len() as u32,
            dependencies: request.dependencies,
            roots,
            stdio,
            stdio_index,
        };
        let mut call_wire = vec![0; 65_536];
        let mut invocation = boot_launch_control::submit_prepare_system(
            launch,
            &request,
            resources,
            &mut call_wire,
            managed_boot::budget(deadline).map_err(fail_call)?,
        )
        .map_err(fail_call)?;
        wait_invocation(&invocation, deadline)
            .await
            .map_err(fail_call)?;
        let mut response_wire = vec![0; boot_launch_control::PREPARE_SYSTEM_RESPONSE_HEADER_BYTES];
        let (reply, mut received) =
            boot_launch_control::take_prepare_system(&mut invocation, &mut response_wire)
                .map_err(fail_call)?;
        if let Some((index, _)) = service {
            self.state
                .service_instances
                .lock()
                .map_err(|_| FailInvocation::domain(-5))?
                .insert(index, (reply.pid, reply.instance_id));
        }
        let process = received
            .take(reply.process)
            .ok_or_else(|| FailInvocation::domain(errno(crate::errno::Errno::EIo)))?;
        let mut response_resources = ResourceTransferBuilder::new();
        let process_slot = response_resources
            .push_move(process)
            .map_err(|_| FailInvocation::domain(errno(crate::errno::Errno::EIo)))?;
        Ok(MethodReply::with_resources(
            managed_service_launcher::prepare_response {
                pid: reply.pid,
                process: process_slot,
            },
            response_resources,
        ))
    }

    async fn open_session_terminal(
        &mut self,
        request: managed_service_launcher::open_session_terminal_request,
    ) -> Result<
        MethodReply<'static, managed_service_launcher::open_session_terminal_response>,
        FailInvocation,
    > {
        let deadline = deadline_from_ticks(request.deadline_ticks)?;
        let session = self
            .state
            .plan
            .manifest
            .manifest
            .session
            .as_ref()
            .ok_or_else(|| FailInvocation::domain(errno(crate::errno::Errno::EAccess)))?;
        if request.publication_id == 0 {
            return Err(FailInvocation::domain(errno(crate::errno::Errno::EInval)));
        }
        verify_dependencies(
            self.state,
            &[managed_boot::Dependency {
                uri: session.terminal_uri.clone(),
                publication_id: request.publication_id,
            }],
            deadline,
        )
        .await
        .map_err(fail_call)?;
        let directory = unsafe {
            managed_boot::endpoint(
                managed_boot::duplicate(self.state.context.service_directory_handle())
                    .map_err(fail_call)?,
            )
        };
        let mut connect_wire = vec![
            0;
            service_directory::CONNECT_EXPECTED_REQUEST_HEADER_BYTES
                + session.terminal_uri.len()
        ];
        let connect_request = service_directory::connect_expected_request {
            expected_uuid: terminal_manager::PROTOCOL_UUID,
            requested_rights: connect_rights_for_namespace(
                &self.state.plan,
                &self.state.plan.manifest.manifest.boot.namespace,
                &session.terminal_uri,
            )
            .map_err(fail_call)?,
            requested_revision: terminal_manager::PROTOCOL_REVISION,
            requested_features: terminal_manager::PROTOCOL_FEATURES,
            uri: &session.terminal_uri,
            expected_publication_id: request.publication_id,
        };
        let mut connect = service_directory::submit_connect_expected(
            &directory,
            &connect_request,
            ResourceTransferBuilder::new(),
            &mut connect_wire,
            managed_boot::budget(deadline).map_err(fail_call)?,
        )
        .map_err(fail_call)?;
        wait_invocation(&connect, deadline)
            .await
            .map_err(fail_call)?;
        let mut connect_reply_wire = [0; service_directory::CONNECT_EXPECTED_RESPONSE_HEADER_BYTES];
        let (connect_reply, mut connected) =
            service_directory::take_connect_expected(&mut connect, &mut connect_reply_wire)
                .map_err(fail_call)?;
        let terminal = connected
            .take(connect_reply.client)
            .ok_or_else(|| FailInvocation::domain(errno(crate::errno::Errno::EIo)))?;
        let terminal = unsafe { managed_boot::endpoint(terminal) };
        let mut open_wire = [0; terminal_manager::OPEN_CONSOLE_REQUEST_HEADER_BYTES];
        let mut open = terminal_manager::submit_open_console(
            &terminal,
            &terminal_manager::open_console_request { mode: 3 },
            ResourceTransferBuilder::new(),
            &mut open_wire,
            managed_boot::budget(deadline).map_err(fail_call)?,
        )
        .map_err(fail_call)?;
        wait_invocation(&open, deadline).await.map_err(fail_call)?;
        let mut open_reply_wire = [0; terminal_manager::OPEN_CONSOLE_RESPONSE_HEADER_BYTES];
        let (reply, mut opened) =
            terminal_manager::take_open_console(&mut open, &mut open_reply_wire)
                .map_err(fail_call)?;
        let original_slave = opened
            .take(reply.slave)
            .ok_or_else(|| FailInvocation::domain(errno(crate::errno::Errno::EIo)))?;
        let job_control = opened
            .take(reply.job_control)
            .ok_or_else(|| FailInvocation::domain(errno(crate::errno::Errno::EIo)))?;
        let slave = clone_terminal_slave(&original_slave, deadline)
            .await
            .map_err(fail_call)?;
        *self
            .state
            .terminal
            .lock()
            .map_err(|_| FailInvocation::domain(-5))? = Some((
            request.publication_id,
            alloc::sync::Arc::new(original_slave),
        ));
        let mut resources = ResourceTransferBuilder::new();
        let slave = resources
            .push_move(slave)
            .map_err(|_| FailInvocation::domain(errno(crate::errno::Errno::EIo)))?;
        let job_control = resources
            .push_move(job_control)
            .map_err(|_| FailInvocation::domain(errno(crate::errno::Errno::EIo)))?;
        Ok(MethodReply::with_resources(
            managed_service_launcher::open_session_terminal_response { slave, job_control },
            resources,
        ))
    }
}

async fn clone_directory(
    anchor: &OwnedHandle,
    deadline: Instant,
) -> Result<OwnedHandle, CallError> {
    let endpoint =
        core::mem::ManuallyDrop::new(unsafe { ProtocolClientEndpoint::from_raw(anchor.get()) });
    let mut wire = [0; directory::CLONE_BINDING_REQUEST_HEADER_BYTES];
    let mut invocation = directory::submit_clone_binding(
        &endpoint,
        &directory::clone_binding_request {},
        ResourceTransferBuilder::new(),
        &mut wire,
        managed_boot::budget(deadline)?,
    )?;
    wait_invocation(&invocation, deadline).await?;
    let mut response_wire = [0; directory::CLONE_BINDING_RESPONSE_HEADER_BYTES];
    let (reply, mut resources) =
        directory::take_clone_binding(&mut invocation, &mut response_wire)?;
    resources
        .take(reply.directory)
        .ok_or(CallError::InvalidHandle)
}

async fn clone_terminal_slave(
    anchor: &OwnedHandle,
    deadline: Instant,
) -> Result<OwnedHandle, CallError> {
    let endpoint =
        core::mem::ManuallyDrop::new(unsafe { ProtocolClientEndpoint::from_raw(anchor.get()) });
    let request = terminal_slave::clone_binding_request { flags: 8 };
    let mut wire = [0; terminal_slave::CLONE_BINDING_REQUEST_HEADER_BYTES];
    let mut invocation = terminal_slave::submit_clone_binding(
        &endpoint,
        &request,
        ResourceTransferBuilder::new(),
        &mut wire,
        managed_boot::budget(deadline)?,
    )?;
    wait_invocation(&invocation, deadline).await?;
    let mut response_wire = [0; terminal_slave::CLONE_BINDING_RESPONSE_HEADER_BYTES];
    let (reply, mut resources) =
        terminal_slave::take_clone_binding(&mut invocation, &mut response_wire)?;
    resources
        .take(reply.endpoint)
        .ok_or(CallError::InvalidHandle)
}

pub fn system_services(plan: &BootPlan) -> impl Iterator<Item = &initd_config::Service> {
    plan.manifest
        .manifest
        .services
        .iter()
        .filter(|service| matches!(service.phase, PhaseValue::System))
}
