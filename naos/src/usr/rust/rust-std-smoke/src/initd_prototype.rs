//! Opt-in native process and terminal handoff probe for initd.

use std::ffi::{CStr, CString};
use std::time::Duration;

use naos_idl::{
    CallError, Invocation, OwnedHandle, ProtocolClientEndpoint, ResourceTransferBuilder,
    console_frontend, directory, file, memory_object, process, service_directory,
    terminal_job_control, terminal_manager, terminal_master, terminal_slave,
};
use naos_sys as sys;
use servicekit::Context;
use tokio::time::Instant;

const SHELL: &CStr = c"/bin/busybox";
const TERMINAL_URI: &str = "naos://system/terminal";
const DIRECTORY_OPEN_READ: u64 = 1;
const TERMINAL_OPEN_READ_WRITE: u64 = 3;
const TERMINAL_CLONE_SHARED_DESCRIPTION: u64 = 8;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
const REAP_TIMEOUT: Duration = Duration::from_secs(5);

type ProbeResult<T> = Result<T, String>;

macro_rules! call {
    ($submit:path, $take:path, $target:expr, $request:expr, $deadline:expr) => {
        invoke(
            $deadline,
            stringify!($submit),
            |wire, budget| {
                $submit(
                    $target,
                    &$request,
                    ResourceTransferBuilder::new(),
                    wire,
                    budget,
                )
            },
            $take,
        )
        .await
    };
}

async fn invoke<T>(
    deadline: Instant,
    operation: &str,
    submit: impl FnOnce(&mut [u8], u64) -> Result<Invocation, CallError>,
    take: impl FnOnce(&mut Invocation, &mut [u8]) -> Result<T, CallError>,
) -> ProbeResult<T> {
    if Instant::now() >= deadline {
        return Err(format!("{operation}: deadline elapsed"));
    }
    let describe = |error| format!("{operation}: {error:?}");
    let budget = remaining_budget(deadline);
    let mut invocation = submit(&mut [0; 512], budget).map_err(describe)?;
    completed(invocation.get(), deadline)
        .await
        .map_err(describe)?;
    take(&mut invocation, &mut [0; 512]).map_err(describe)
}

fn remaining_budget(deadline: Instant) -> u64 {
    deadline
        .saturating_duration_since(Instant::now())
        .as_micros()
        .max(1) as u64
}

async fn completed(handle: sys::Handle, deadline: Instant) -> Result<(), CallError> {
    let event = tokio::time::timeout_at(deadline, servicekit::wait_ready_async(&[handle], None))
        .await
        .map_err(|_| CallError::Status(sys::STATUS_WAIT_TIMED_OUT))?
        .map_err(CallError::Status)?;
    if event.readable {
        Ok(())
    } else {
        Err(CallError::InvalidInvocation)
    }
}

fn endpoint(handle: OwnedHandle) -> ProtocolClientEndpoint {
    // The endpoint takes ownership of the transferred handle.
    unsafe { ProtocolClientEndpoint::from_raw(handle.into_raw()) }
}

fn take_handle(resource: Option<OwnedHandle>, binding: &str) -> ProbeResult<OwnedHandle> {
    resource.ok_or_else(|| format!("{binding} response did not carry a handle"))
}

async fn materialize(root: &ProtocolClientEndpoint, deadline: Instant) -> ProbeResult<OwnedHandle> {
    let (open, mut resources) = call!(
        directory::submit_open,
        directory::take_open,
        root,
        directory::open_request {
            mode: DIRECTORY_OPEN_READ,
            flags: 0,
            path: SHELL.to_bytes()
        },
        deadline
    )?;
    let file = endpoint(take_handle(resources.take(open.object), "File")?);
    let (snapshot, mut resources) = call!(
        file::submit_materialize,
        file::take_materialize,
        &file,
        file::materialize_request {},
        deadline
    )?;
    let object = endpoint(take_handle(
        resources.take(snapshot.object),
        "MemoryObject",
    )?);
    let info = call!(
        memory_object::submit_get_info,
        memory_object::take_get_info,
        &object,
        memory_object::get_info_request {},
        deadline
    )?;
    if info.flags & u64::from(sys::MEMORY_FLAG_IMMUTABLE) == 0
        || info.size == 0
        || info.size != snapshot.length
    {
        return Err(format!(
            "invalid executable snapshot size={} flags={:#x}",
            info.size, info.flags
        ));
    }
    log(&format!("sealed BusyBox bytes={}", snapshot.length));
    Ok(unsafe { OwnedHandle::from_raw(object.into_raw()) })
}

async fn clone_directory(
    directory: &ProtocolClientEndpoint,
    deadline: Instant,
) -> ProbeResult<OwnedHandle> {
    let (cloned, mut resources) = call!(
        directory::submit_clone_binding,
        directory::take_clone_binding,
        directory,
        directory::clone_binding_request {},
        deadline
    )?;
    take_handle(resources.take(cloned.directory), "Directory.clone_binding")
}

async fn open_pty(
    directory: &ProtocolClientEndpoint,
    deadline: Instant,
) -> ProbeResult<(
    ProtocolClientEndpoint,
    ProtocolClientEndpoint,
    ProtocolClientEndpoint,
)> {
    let (connected, mut resources) = call!(
        service_directory::submit_connect,
        service_directory::take_connect,
        directory,
        service_directory::connect_request {
            expected_uuid: terminal_manager::PROTOCOL_UUID,
            requested_rights: sys::PROTOCOL_RIGHT_INVOKE,
            requested_revision: terminal_manager::PROTOCOL_REVISION,
            requested_features: terminal_manager::PROTOCOL_FEATURES,
            uri: TERMINAL_URI,
        },
        deadline
    )?;
    let manager = endpoint(take_handle(
        resources.take(connected.client),
        "TerminalManager",
    )?);
    let (pair, mut resources) = call!(
        terminal_manager::submit_create_pty,
        terminal_manager::take_create_pty,
        &manager,
        terminal_manager::create_pty_request {
            attributes: terminal_manager::Termios {
                input_flags: 0,
                output_flags: 0,
                control_flags: 0,
                local_flags: 0,
                line: 0,
                control_chars: [0; 32],
                padding0: 0,
                padding1: 0,
                padding2: 0,
                input_baud: 38400,
                output_baud: 38400,
            },
            size: terminal_manager::Winsize {
                rows: 24,
                columns: 80,
                x_pixels: 0,
                y_pixels: 0,
            },
            locked: 0,
            mode: TERMINAL_OPEN_READ_WRITE
        },
        deadline
    )?;
    let master = endpoint(take_handle(resources.take(pair.master), "TerminalMaster")?);
    call!(
        terminal_master::submit_grant_slave,
        terminal_master::take_grant_slave,
        &master,
        terminal_master::grant_slave_request {},
        deadline
    )?;
    let (opened, mut resources) = call!(
        terminal_manager::submit_open_pty_slave,
        terminal_manager::take_open_pty_slave,
        &manager,
        terminal_manager::open_pty_slave_request {
            locator: pair.slave_locator,
            mode: TERMINAL_OPEN_READ_WRITE
        },
        deadline
    )?;
    let slave = endpoint(take_handle(resources.take(opened.slave), "TerminalSlave")?);
    let job = endpoint(take_handle(
        resources.take(opened.job_control),
        "TerminalJobControl",
    )?);
    Ok((master, slave, job))
}

fn self_process() -> ProbeResult<ProtocolClientEndpoint> {
    let mut handle = sys::HANDLE_INVALID;
    let status = unsafe { sys::_na_process_handle_open(0, &mut handle) };
    if status != sys::STATUS_OK || handle == sys::HANDLE_INVALID {
        return Err(format!("open own Process: {status}"));
    }
    Ok(unsafe { ProtocolClientEndpoint::from_raw(handle) })
}

struct Session {
    root: ProtocolClientEndpoint,
    cwd: ProtocolClientEndpoint,
    directory: OwnedHandle,
    _master: ProtocolClientEndpoint,
    slave: ProtocolClientEndpoint,
    job: ProtocolClientEndpoint,
    sid: i64,
}

impl Session {
    async fn new(context: Context, deadline: Instant) -> ProbeResult<Self> {
        let (root, cwd) =
            servicekit::take_root_and_current().ok_or("root/cwd bootstrap is unavailable")?;
        let root = unsafe { ProtocolClientEndpoint::from_raw(root) };
        let cwd = unsafe { ProtocolClientEndpoint::from_raw(cwd) };
        if !root.is_valid() || !cwd.is_valid() {
            return Err("root/cwd bootstrap is incomplete".into());
        }
        let mut directory = sys::HANDLE_INVALID;
        let status = unsafe {
            sys::_na_handle_duplicate(context.service_directory_handle(), 0, &mut directory)
        };
        if status != sys::STATUS_OK || directory == sys::HANDLE_INVALID {
            return Err(format!("duplicate bootstrap ServiceDirectory: {status}"));
        }
        let directory = endpoint(unsafe { OwnedHandle::from_raw(directory) });
        let (master, slave, job) = open_pty(&directory, deadline).await?;
        let process = self_process()?;
        let session = call!(
            process::submit_set_session,
            process::take_set_session,
            &process,
            process::set_session_request {},
            deadline
        )?;
        call!(
            terminal_job_control::submit_attach,
            terminal_job_control::take_attach,
            &job,
            terminal_job_control::attach_request { force: 0 },
            deadline
        )?;
        let directory = unsafe { OwnedHandle::from_raw(directory.into_raw()) };
        Ok(Self {
            root,
            cwd,
            directory,
            _master: master,
            slave,
            job,
            sid: session.session,
        })
    }

    async fn start_shell(&self, script: &CStr, deadline: Instant) -> ProbeResult<Child> {
        let began = Instant::now();
        let image = materialize(&self.root, deadline).await?;
        let materialized_us = began.elapsed().as_micros();
        let root = clone_directory(&self.root, deadline).await?;
        let cwd = clone_directory(&self.cwd, deadline).await?;
        let (cloned, mut resources) = call!(
            terminal_slave::submit_clone_binding,
            terminal_slave::take_clone_binding,
            &self.slave,
            terminal_slave::clone_binding_request {
                flags: TERMINAL_CLONE_SHARED_DESCRIPTION
            },
            deadline
        )?;
        let terminal = take_handle(
            resources.take(cloned.endpoint),
            "TerminalSlave.clone_binding",
        )?;
        let directory = self
            .directory
            .duplicate(0)
            .map_err(|status| format!("duplicate child directory: {status}"))?;
        let (pid, handle) = servicekit::boot::prepare_session_process(
            image,
            SHELL,
            &[c"sh", c"-c", script],
            &[c"PATH=/bin:/bin/sys", c"INITD_PROBE=ready"],
            [root, cwd],
            directory,
            terminal,
        )
        .map_err(|error| format!("prepare BusyBox: {error:?}"))?;
        let child = Child {
            pid: pid as i64,
            process: endpoint(handle),
        };
        let process = &child.process;
        call!(
            process::submit_set_process_group,
            process::take_set_process_group,
            process,
            process::set_process_group_request {
                process_group: child.pid
            },
            deadline
        )?;
        call!(
            terminal_job_control::submit_set_pgrp,
            terminal_job_control::take_set_pgrp,
            &self.job,
            terminal_job_control::set_pgrp_request { group: pid },
            deadline
        )?;
        let info = call!(
            process::submit_get_job_control_info,
            process::take_get_job_control_info,
            process,
            process::get_job_control_info_request {},
            deadline
        )?;
        if info.session != self.sid
            || info.process_group != child.pid
            || info.foreground_process_group != child.pid
            || info.has_controlling_tty != 1
        {
            return Err("shell did not inherit the expected foreground session".into());
        }

        if let Err(start) = call!(
            process::submit_start,
            process::take_start,
            process,
            process::start_request {},
            deadline
        ) {
            // A lost reply may already have started this instance.
            child.kill_and_reap().await?;
            return Err(start);
        }
        log(&format!(
            "foreground shell pid={pid} materialize_us={materialized_us} start_us={}",
            began.elapsed().as_micros()
        ));
        Ok(child)
    }

    async fn check_console_frontend(&self, deadline: Instant) -> ProbeResult<()> {
        let directory = endpoint(
            self.directory
                .duplicate(0)
                .map_err(|status| format!("duplicate hook ServiceDirectory: {status}"))?,
        );
        let frontend_deadline = deadline.min(Instant::now() + Duration::from_secs(5));
        let protocol = console_frontend::protocol_descriptor();
        let frontend = loop {
            match servicekit::managed_boot::connect(
                &directory,
                "naos://system/console",
                &protocol,
                sys::PROTOCOL_RIGHT_INVOKE,
                frontend_deadline,
            )
            .await
            {
                Ok(frontend) => break frontend,
                Err(CallError::Outcome {
                    protocol_error: -2, ..
                }) if Instant::now() < frontend_deadline => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(CallError::Outcome {
                    protocol_error: -2, ..
                })
                | Err(CallError::Status(sys::STATUS_WAIT_TIMED_OUT)) => {
                    log("ConsoleFrontend get_status skipped (not published)");
                    return Ok(());
                }
                Err(error) => return Err(format!("connect ConsoleFrontend: {error:?}")),
            }
        };
        let status = call!(
            console_frontend::submit_get_status,
            console_frontend::take_get_status,
            &frontend,
            console_frontend::get_status_request {},
            deadline
        )?;
        if status.rows == 0
            || status.columns == 0
            || status.display_online != 1
            || status.input_online != 1
        {
            return Err(format!(
                "ConsoleFrontend status unavailable rows={} columns={} display_online={} input_online={}",
                status.rows, status.columns, status.display_online, status.input_online
            ));
        }
        log(&format!(
            "ConsoleFrontend get_status rows={} columns={} display_online={} input_online={}",
            status.rows, status.columns, status.display_online, status.input_online
        ));
        Ok(())
    }
}

struct Child {
    pid: i64,
    process: ProtocolClientEndpoint,
}

impl Child {
    async fn kill_and_reap(&self) -> ProbeResult<process::wait_response> {
        // This is the PID of our own unreaped child. The prototype uses the
        // existing signal ABI until Process.terminate is available.
        let target = sys::SignalTarget {
            id: self.pid,
            flags: sys::SIGNAL_TARGET_PROCESS,
        };
        let status = unsafe { sys::_s_sigsend(&target, sys::SIGKILL, std::ptr::null()) };
        if status != 0 {
            return Err(format!("SIGKILL pid={}: {status}", self.pid));
        }
        self.reap(Instant::now() + REAP_TIMEOUT)
            .await
            .map_err(|error| format!("wait after SIGKILL pid={}: {error:?}", self.pid))
    }

    async fn reap(&self, deadline: Instant) -> Result<process::wait_response, CallError> {
        // Exercise the kernel deadline of a Process.wait invocation.
        let mut invocation = process::submit_wait(
            &self.process,
            &process::wait_request { flags: 0 },
            ResourceTransferBuilder::new(),
            &mut [0; process::WAIT_REQUEST_HEADER_BYTES],
            remaining_budget(deadline),
        )?;
        // Allow time for the kernel's own deadline outcome to arrive.
        completed(invocation.get(), deadline + Duration::from_secs(1)).await?;
        let outcome = process::take_wait(
            &mut invocation,
            &mut [0; process::WAIT_RESPONSE_HEADER_BYTES],
        )?;
        if outcome.pid != self.pid {
            return Err(CallError::InvalidHandle);
        }
        Ok(outcome)
    }
}

async fn probe(context: Context) -> ProbeResult<()> {
    let deadline = Instant::now() + STARTUP_TIMEOUT;
    let session = Session::new(context, deadline).await?;
    session.check_console_frontend(deadline).await?;
    let child = session.start_shell(
        c"[ -t 0 ] && [ -t 1 ] && [ -t 2 ] && [ \"$INITD_PROBE\" = ready ] && [ -r data/banner.txt ]",
        deadline,
    ).await?;
    let outcome = match child.reap(deadline).await {
        Ok(outcome) => outcome,
        Err(error) => {
            child.kill_and_reap().await?;
            return Err(format!("wait for shell pid={}: {error:?}", child.pid));
        }
    };
    if outcome.status != 0 {
        return Err(format!(
            "shell failed root/cwd, argv/env or stdio checks: status={}",
            outcome.status
        ));
    }
    log(&format!(
        "shell reaped status=0 peak_rss_pages={}",
        outcome.peak_rss_pages
    ));

    let blocked = session
        .start_shell(c"while :; do :; done", Instant::now() + STARTUP_TIMEOUT)
        .await?;
    let wait_error = match blocked
        .reap(Instant::now() + Duration::from_millis(250))
        .await
    {
        Ok(outcome) => {
            return Err(format!(
                "timeout shell exited early status={}",
                outcome.status
            ));
        }
        Err(error) => error,
    };
    let outcome = blocked.kill_and_reap().await?;
    if !matches!(
        wait_error,
        CallError::Outcome {
            reason: sys::OUTCOME_REASON_OPERATION_DEADLINE,
            ..
        }
    ) || outcome.signals_delivered == 0
    {
        return Err(format!(
            "timeout case completion={wait_error:?} status={} signals={}",
            outcome.status, outcome.signals_delivered
        ));
    }
    log("timed-out shell killed and reaped");
    Ok(())
}

pub async fn run(context: Context) -> i64 {
    match probe(context).await {
        Ok(()) => {
            log("passed");
            0
        }
        Err(error) => {
            log(&format!("failed: {error}"));
            1
        }
    }
}

fn log(message: &str) {
    let message = CString::new(format!("rust-smoke-suite: initd prototype {message}"))
        .expect("prototype diagnostic contains no NUL");
    super::native_smoke::log(message.as_bytes_with_nul());
}
