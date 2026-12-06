use std::sync::Arc;
use std::time::Duration;

use naos_idl::{
    CallError, ProtocolClientEndpoint, managed_service_launcher, process, terminal_job_control,
};
use servicekit::managed_boot::{self as boot, Dependency};
use servicekit::{managed_boot_call, sys};
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until};

use crate::policy::{Exit, ExitAction, Restart, milliseconds, start_before_deadline};
use crate::supervisor::stop_and_reap;

#[derive(Clone)]
pub(crate) struct SessionPlan {
    pub(crate) terminal_uri: String,
    pub(crate) frontend_uri: Option<String>,
    frontend_wait: Duration,
    hook_timeout: Duration,
    hook_grace: Duration,
    shell_timeout: Duration,
    shell_grace: Duration,
    shell_restart: Restart,
}

impl SessionPlan {
    pub(crate) fn from_config(config: &initd_config::Session) -> Self {
        Self {
            terminal_uri: config.terminal_uri.clone(),
            frontend_uri: config.frontend_uri.clone(),
            frontend_wait: milliseconds(config.frontend_wait_ms, 30_000),
            hook_timeout: milliseconds(config.hook.timeout_ms, 300_000),
            hook_grace: milliseconds(config.hook.stop_grace_ms, 2000),
            shell_timeout: Duration::from_secs(30),
            shell_grace: milliseconds(config.shell.stop_grace_ms, 2000),
            shell_restart: Restart::from_config(&config.shell.restart),
        }
    }
}

#[derive(Clone, Copy, Default, Eq, PartialEq)]
pub(crate) struct SessionAvailability {
    pub(crate) terminal: Option<u64>,
    pub(crate) frontend: Option<u64>,
    pub(crate) frontend_unavailable: bool,
}

fn describe(error: CallError) -> String {
    format!("{error:?}")
}

fn self_process() -> Result<ProtocolClientEndpoint, CallError> {
    let mut raw = sys::HANDLE_INVALID;
    let status = unsafe { sys::_na_process_handle_open(0, &mut raw) };
    if status != sys::STATUS_OK {
        return Err(CallError::Status(status));
    }
    if raw == sys::HANDLE_INVALID {
        return Err(CallError::InvalidHandle);
    }
    Ok(unsafe { ProtocolClientEndpoint::from_raw(raw) })
}

async fn establish_session() -> Result<(), CallError> {
    let process = self_process()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let info = managed_boot_call!(
        process::submit_get_job_control_info,
        process::take_get_job_control_info,
        &process,
        process::get_job_control_info_request {},
        deadline,
        process::GET_JOB_CONTROL_INFO_REQUEST_HEADER_BYTES,
        process::GET_JOB_CONTROL_INFO_RESPONSE_HEADER_BYTES
    )?;
    if info.session == unsafe { sys::_s_current_pid() } {
        return Ok(());
    }
    managed_boot_call!(
        process::submit_set_session,
        process::take_set_session,
        &process,
        process::set_session_request {},
        deadline,
        process::SET_SESSION_REQUEST_HEADER_BYTES,
        process::SET_SESSION_RESPONSE_HEADER_BYTES
    )
    .map(|_| ())
}

struct Terminal {
    _slave: ProtocolClientEndpoint,
    job: ProtocolClientEndpoint,
}

impl Terminal {
    async fn open(
        launcher: &ProtocolClientEndpoint,
        publication_id: u64,
        deadline: Instant,
    ) -> Result<Self, CallError> {
        let (reply, mut resources) = managed_boot_call!(
            managed_service_launcher::submit_open_session_terminal,
            managed_service_launcher::take_open_session_terminal,
            launcher,
            managed_service_launcher::open_session_terminal_request {
                publication_id,
                deadline_ticks: boot::deadline_ticks(deadline)?,
            },
            deadline,
            managed_service_launcher::OPEN_SESSION_TERMINAL_REQUEST_HEADER_BYTES,
            managed_service_launcher::OPEN_SESSION_TERMINAL_RESPONSE_HEADER_BYTES
        )?;
        let slave = boot::endpoint(
            resources
                .take(reply.slave)
                .ok_or(CallError::InvalidHandle)?,
        );
        let job = boot::endpoint(
            resources
                .take(reply.job_control)
                .ok_or(CallError::InvalidHandle)?,
        );
        managed_boot_call!(
            terminal_job_control::submit_attach,
            terminal_job_control::take_attach,
            &job,
            terminal_job_control::attach_request { force: 0 },
            deadline,
            terminal_job_control::ATTACH_REQUEST_HEADER_BYTES,
            terminal_job_control::ATTACH_RESPONSE_HEADER_BYTES
        )?;
        Ok(Self { _slave: slave, job })
    }

    async fn detach(self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let _ = managed_boot_call!(
            terminal_job_control::submit_detach,
            terminal_job_control::take_detach,
            &self.job,
            terminal_job_control::detach_request {},
            deadline,
            terminal_job_control::DETACH_REQUEST_HEADER_BYTES,
            terminal_job_control::DETACH_RESPONSE_HEADER_BYTES
        );
    }

    async fn assign_foreground(
        &self,
        child: &ProtocolClientEndpoint,
        pid: u64,
        deadline: Instant,
    ) -> Result<(), CallError> {
        managed_boot_call!(
            process::submit_set_process_group,
            process::take_set_process_group,
            child,
            process::set_process_group_request {
                process_group: pid as i64
            },
            deadline,
            process::SET_PROCESS_GROUP_REQUEST_HEADER_BYTES,
            process::SET_PROCESS_GROUP_RESPONSE_HEADER_BYTES
        )?;
        managed_boot_call!(
            terminal_job_control::submit_set_pgrp,
            terminal_job_control::take_set_pgrp,
            &self.job,
            terminal_job_control::set_pgrp_request { group: pid },
            deadline,
            terminal_job_control::SET_PGRP_REQUEST_HEADER_BYTES,
            terminal_job_control::SET_PGRP_RESPONSE_HEADER_BYTES
        )
        .map(|_| ())
    }
}

async fn terminal_ready(
    availability: &mut watch::Receiver<SessionAvailability>,
) -> Result<u64, String> {
    loop {
        if let Some(id) = availability.borrow_and_update().terminal {
            return Ok(id);
        }
        availability
            .changed()
            .await
            .map_err(|_| "terminal observation stopped")?;
    }
}

async fn lost(
    availability: &mut watch::Receiver<SessionAvailability>,
    terminal_id: u64,
    frontend_id: Option<u64>,
) {
    loop {
        let current = *availability.borrow_and_update();
        if current.terminal != Some(terminal_id)
            || frontend_id.is_some_and(|id| current.frontend != Some(id))
        {
            return;
        }
        if availability.changed().await.is_err() {
            return;
        }
    }
}

async fn await_frontend(
    plan: &SessionPlan,
    availability: &mut watch::Receiver<SessionAvailability>,
    terminal_id: u64,
    deadline: Instant,
) -> Option<u64> {
    plan.frontend_uri.as_ref()?;
    loop {
        let current = *availability.borrow_and_update();
        if current.terminal != Some(terminal_id)
            || current.frontend.is_some()
            || current.frontend_unavailable
        {
            return current.frontend;
        }
        match tokio::time::timeout_at(deadline, availability.changed()).await {
            Ok(Ok(())) => {}
            _ => return None,
        }
    }
}

enum HookOutcome {
    Done,
    TerminalChanged,
}

async fn run_hook(
    plan: &SessionPlan,
    launcher: &ProtocolClientEndpoint,
    terminal: &Dependency,
    availability: &mut watch::Receiver<SessionAvailability>,
) -> Result<HookOutcome, String> {
    let deadline = Instant::now() + plan.hook_timeout;
    let (process, pid) =
        match boot::prepare(launcher, "@hook", std::slice::from_ref(terminal), deadline).await {
            Ok(child) => child,
            Err(CallError::Outcome {
                protocol_error: -2, ..
            }) => {
                log::info!("hook skipped reason=profile-absent");
                return Ok(HookOutcome::Done);
            }
            Err(error) if boot::stale_publication(error) => {
                return Ok(HookOutcome::TerminalChanged);
            }
            Err(error) => {
                log::warn!("hook prepare failed error={error:?}");
                return Ok(HookOutcome::Done);
            }
        };
    let process = boot::endpoint(process);
    if availability.borrow().terminal != Some(terminal.publication_id) {
        return Ok(HookOutcome::TerminalChanged);
    }
    let started = start_before_deadline(deadline, boot::start(&process, deadline)).await;
    if let Err(error) = started {
        if boot::start_rejected(error) {
            log::warn!("hook start rejected pid={pid} error={error:?}");
            return Ok(if boot::stale_publication(error) {
                HookOutcome::TerminalChanged
            } else {
                HookOutcome::Done
            });
        }
    }
    let wait = boot::wait_exit(&process);
    tokio::pin!(wait);
    if let Err(error) = started {
        stop_and_reap(&process, plan.hook_grace, wait.as_mut())
            .await
            .map_err(describe)?;
        log::warn!("hook start failed pid={pid} error={error:?}");
        return Ok(HookOutcome::Done);
    }
    log::info!("hook started pid={pid}");
    let stop = tokio::select! {
        biased;
        result = &mut wait => {
            let status = result.map_err(describe)?.status;
            if status != 0 {
                log::warn!("hook failed pid={pid} status={status}");
            }
            false
        }
        _ = lost(availability, terminal.publication_id, None) => true,
        _ = sleep_until(deadline) => true,
    };
    if stop {
        stop_and_reap(&process, plan.hook_grace, wait.as_mut())
            .await
            .map_err(describe)?;
        log::warn!("hook stopped pid={pid}");
    }
    Ok(HookOutcome::Done)
}

async fn run_shell(
    plan: &SessionPlan,
    launcher: &ProtocolClientEndpoint,
    terminal: &Terminal,
    availability: &mut watch::Receiver<SessionAvailability>,
    inputs: &[Dependency],
    frontend_id: Option<u64>,
) -> Result<(Exit, Duration), String> {
    let deadline = Instant::now() + plan.shell_timeout;
    let (child, pid) = match boot::prepare(launcher, "@shell", inputs, deadline).await {
        Ok(child) => child,
        Err(error) => {
            log::warn!("shell prepare failed error={error:?}");
            let exit = if boot::stale_publication(error) {
                Exit::Dependency
            } else {
                Exit::Failed
            };
            return Ok((exit, Duration::ZERO));
        }
    };
    let process = boot::endpoint(child);
    if let Err(error) = terminal.assign_foreground(&process, pid, deadline).await {
        log::warn!("shell foreground setup failed pid={pid} error={error:?}");
        return Ok((Exit::Failed, Duration::ZERO));
    }
    let terminal_id = inputs[0].publication_id;
    let current = *availability.borrow();
    if current.terminal != Some(terminal_id)
        || frontend_id.is_some_and(|id| current.frontend != Some(id))
    {
        return Ok((Exit::Dependency, Duration::ZERO));
    }

    let started = start_before_deadline(deadline, boot::start(&process, deadline)).await;
    if let Err(error) = started {
        if boot::start_rejected(error) {
            log::warn!("shell start rejected pid={pid} error={error:?}");
            let exit = if boot::stale_publication(error) {
                Exit::Dependency
            } else {
                Exit::Failed
            };
            return Ok((exit, Duration::ZERO));
        }
    }
    let wait = boot::wait_exit(&process);
    tokio::pin!(wait);
    if let Err(error) = started {
        log::warn!("shell start failed pid={pid} error={error:?}");
        stop_and_reap(&process, plan.shell_grace, wait.as_mut())
            .await
            .map_err(describe)?;
        return Ok((Exit::Failed, Duration::ZERO));
    }
    log::info!(
        "shell started pid={pid} terminal_publication={terminal_id} frontend={frontend_id:?}"
    );
    let ready_at = Instant::now();
    tokio::select! {
        biased;
        result = &mut wait => {
            let result = result.map_err(describe)?;
            let exit = if result.status == 0 { Exit::Clean } else { Exit::Failed };
            Ok((exit, ready_at.elapsed()))
        }
        _ = lost(availability, terminal_id, frontend_id) => {
            stop_and_reap(&process, plan.shell_grace, wait.as_mut()).await.map_err(describe)?;
            Ok((Exit::Dependency, Duration::ZERO))
        }
    }
}

pub(crate) async fn supervise(
    plan: SessionPlan,
    launcher: Arc<ProtocolClientEndpoint>,
    mut availability: watch::Receiver<SessionAvailability>,
) -> Result<(), String> {
    establish_session().await.map_err(describe)?;
    let mut hook_done = false;
    let mut delay = plan.shell_restart.initial;
    loop {
        let terminal_id = terminal_ready(&mut availability).await?;
        let frontend_deadline = Instant::now() + plan.frontend_wait;
        let deadline = Instant::now() + plan.shell_timeout;
        let terminal = match Terminal::open(&launcher, terminal_id, deadline).await {
            Ok(terminal) => terminal,
            Err(error) => {
                log::warn!(
                    "session terminal open failed publication={terminal_id} error={error:?}"
                );
                tokio::time::sleep(plan.shell_restart.initial).await;
                continue;
            }
        };
        let mut inputs = vec![Dependency {
            uri: plan.terminal_uri.clone(),
            publication_id: terminal_id,
        }];
        if !hook_done {
            match run_hook(&plan, &launcher, &inputs[0], &mut availability).await? {
                HookOutcome::Done => hook_done = true,
                HookOutcome::TerminalChanged => {
                    terminal.detach().await;
                    lost(&mut availability, terminal_id, None).await;
                    continue;
                }
            }
        }
        let frontend_id =
            await_frontend(&plan, &mut availability, terminal_id, frontend_deadline).await;
        if availability.borrow().terminal != Some(terminal_id) {
            terminal.detach().await;
            continue;
        }
        if let (Some(uri), Some(publication_id)) = (&plan.frontend_uri, frontend_id) {
            inputs.push(Dependency {
                uri: uri.clone(),
                publication_id,
            });
        }
        let result = run_shell(
            &plan,
            &launcher,
            &terminal,
            &mut availability,
            &inputs,
            frontend_id,
        )
        .await;
        terminal.detach().await;
        let (exit, stable_for) = result?;
        match plan.shell_restart.after_exit(exit, delay, stable_for) {
            ExitAction::Retire => return std::future::pending().await,
            ExitAction::WaitForDependency => continue,
            ExitAction::Backoff { wait, next_delay } => {
                tokio::time::sleep(wait).await;
                delay = next_delay;
            }
        }
    }
}
