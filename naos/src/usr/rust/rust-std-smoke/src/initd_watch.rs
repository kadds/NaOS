//! Opt-in ServiceDirectory watch lifecycle regression.

use std::ffi::CString;
use std::time::Duration;

use naos_idl::{
    CallError, OwnedHandle, ProtocolClientEndpoint, console_frontend, managed_service_launcher,
};
use naos_sys as sys;
use servicekit::{Context, managed_boot};
use tokio::time::Instant;

const WATCH_URI: &str = "naos://system/initd-smoke/watch";
const SERVICE_NAME: &str = "watch-probe";

fn log(message: &str) {
    let message = CString::new(format!("rust-smoke-suite: initd watch {message}"))
        .expect("watch diagnostic contains no NUL");
    super::native_smoke::log(message.as_bytes_with_nul());
}

fn endpoint(handle: OwnedHandle) -> ProtocolClientEndpoint {
    unsafe { ProtocolClientEndpoint::from_raw(handle.into_raw()) }
}

fn status_error(operation: &str, error: CallError) -> String {
    format!("{operation}: {error:?}")
}

async fn watch_once(
    directory: &ProtocolClientEndpoint,
    observed_id: u64,
) -> Result<naos_idl::service_directory::PublicationSnapshot, CallError> {
    tokio::time::timeout(
        Duration::from_secs(10),
        watch_once_inner(directory, observed_id, 0),
    )
    .await
    .unwrap_or(Err(CallError::Status(sys::STATUS_WAIT_TIMED_OUT)))
}

async fn watch_once_inner(
    directory: &ProtocolClientEndpoint,
    observed_id: u64,
    operation_budget: u64,
) -> Result<naos_idl::service_directory::PublicationSnapshot, CallError> {
    let mut request = vec![
        0;
        naos_idl::service_directory::WATCH_PUBLICATION_REQUEST_HEADER_BYTES
            + WATCH_URI.len()
    ];
    let mut invocation = naos_idl::service_directory::submit_watch_publication(
        directory,
        &naos_idl::service_directory::watch_publication_request {
            uri: WATCH_URI,
            observed_publication_id: observed_id,
        },
        naos_idl::ResourceTransferBuilder::new(),
        &mut request,
        operation_budget,
    )?;
    managed_boot::completed(invocation.get(), None).await?;
    let mut response = [0; naos_idl::service_directory::WATCH_PUBLICATION_RESPONSE_HEADER_BYTES];
    Ok(naos_idl::service_directory::take_watch_publication(&mut invocation, &mut response)?.value)
}

async fn run_supervisor(context: Context) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(20);
    let directory = endpoint(
        managed_boot::duplicate(context.service_directory_handle())
            .map_err(|error| status_error("duplicate restricted initd view", error))?,
    );
    let undeclared = managed_boot::Grant {
        uri: "naos://system/initd-smoke/undeclared".into(),
        operation: managed_boot::GrantOperation::Observe,
        binding: sys::BINDING_SERVER_END as u8,
        protocol_uuid: console_frontend::PROTOCOL_UUID,
        min_revision: console_frontend::PROTOCOL_REVISION,
        max_revision: console_frontend::PROTOCOL_REVISION,
        features: console_frontend::PROTOCOL_FEATURES,
        protocol_rights: 0,
        meta_rights: 0,
    };
    match managed_boot::derive_view(&directory, &[undeclared], deadline).await {
        Err(CallError::Status(sys::STATUS_ACCESS_DENIED))
        | Err(CallError::Outcome {
            protocol_error: -13,
            ..
        }) => {}
        Err(error) => return Err(status_error("derive undeclared URI", error)),
        Ok(_) => return Err("initd derived a view for an undeclared URI".into()),
    }
    log("initd derivation outside the configured view denied");

    let before = managed_boot::inspect(&directory, WATCH_URI, deadline)
        .await
        .map_err(|error| status_error("inspect initial publication", error))?;
    if before.publication_id != 0 {
        return Err(format!(
            "watch URI unexpectedly published before launch: {before:?}"
        ));
    }
    log("inspect absent before managed launch");

    let mut hanging_wire = vec![
        0;
        naos_idl::service_directory::WATCH_PUBLICATION_REQUEST_HEADER_BYTES
            + WATCH_URI.len()
    ];
    let mut hanging = naos_idl::service_directory::submit_watch_publication(
        &directory,
        &naos_idl::service_directory::watch_publication_request {
            uri: WATCH_URI,
            observed_publication_id: 0,
        },
        naos_idl::ResourceTransferBuilder::new(),
        &mut hanging_wire,
        0,
    )
    .map_err(|error| status_error("submit initial watch", error))?;

    let launcher = managed_boot::connect(
        &directory,
        servicekit::uri::MANAGED_SERVICE_LAUNCHER,
        &managed_service_launcher::protocol_descriptor(),
        sys::PROTOCOL_RIGHT_INVOKE,
        deadline,
    )
    .await
    .map_err(|error| status_error("connect managed launcher", error))?;
    let (process_handle, pid) = managed_boot::prepare(&launcher, SERVICE_NAME, &[], deadline)
        .await
        .map_err(|error| status_error("prepare watch provider", error))?;
    let process = endpoint(process_handle);
    managed_boot::start(&process, deadline)
        .await
        .map_err(|error| status_error("start watch provider", error))?;

    managed_boot::completed(
        hanging.get(),
        Some(managed_boot::budget(deadline).map_err(|error| status_error("watch budget", error))?),
    )
    .await
    .map_err(|error| status_error("watch publication", error))?;
    let mut response = [0; naos_idl::service_directory::WATCH_PUBLICATION_RESPONSE_HEADER_BYTES];
    let first = naos_idl::service_directory::take_watch_publication(&mut hanging, &mut response)
        .map_err(|error| status_error("take initial watch", error))?
        .value;
    if first.publication_id == 0 || first.owner_pid != pid {
        return Err(format!(
            "watch returned unexpected first publication: {first:?}, pid={pid}"
        ));
    }
    log("inspect-to-watch publication observed");

    let mut cancel_wire = vec![
        0;
        naos_idl::service_directory::WATCH_PUBLICATION_REQUEST_HEADER_BYTES
            + WATCH_URI.len()
    ];
    let mut canceled = naos_idl::service_directory::submit_watch_publication(
        &directory,
        &naos_idl::service_directory::watch_publication_request {
            uri: WATCH_URI,
            observed_publication_id: first.publication_id,
        },
        naos_idl::ResourceTransferBuilder::new(),
        &mut cancel_wire,
        0,
    )
    .map_err(|error| status_error("submit cancel watch", error))?;
    match servicekit::wait_ready_async(&[canceled.get()], Some(20_000)).await {
        Err(sys::STATUS_WAIT_TIMED_OUT) => {}
        Ok(ready) if !ready.readable => {}
        Ok(_) => {
            return Err("watch for unchanged publication completed before cancellation".into());
        }
        Err(error) => return Err(format!("wait for hanging watch: {error}")),
    }
    match tokio::time::timeout_at(deadline, watch_once(&directory, first.publication_id)).await {
        Ok(Err(CallError::Outcome {
            protocol_error: -114,
            ..
        })) => {}
        Ok(Err(error)) => return Err(status_error("duplicate watch must return EALREADY", error)),
        _ => return Err("second watch on the same URI was accepted".into()),
    }
    if canceled.cancel() != sys::STATUS_OK {
        return Err("cancel watch invocation failed".into());
    }
    managed_boot::completed(
        canceled.get(),
        Some(managed_boot::budget(deadline).map_err(|error| status_error("cancel budget", error))?),
    )
    .await
    .map_err(|error| status_error("await canceled watch", error))?;
    let mut canceled_response =
        [0; naos_idl::service_directory::WATCH_PUBLICATION_RESPONSE_HEADER_BYTES];
    match naos_idl::service_directory::take_watch_publication(&mut canceled, &mut canceled_response)
    {
        Err(CallError::Outcome {
            reason: naos_idl::REASON_CANCEL_REQUESTED,
            ..
        }) => {}
        other => {
            return Err(format!(
                "canceled watch returned unexpected result: {other:?}"
            ));
        }
    }
    log("hanging watch canceled and drained");

    match tokio::time::timeout_at(
        deadline,
        watch_once_inner(&directory, first.publication_id, 30_000),
    )
    .await
    {
        Ok(Err(CallError::Outcome {
            reason: sys::OUTCOME_REASON_OPERATION_DEADLINE,
            ..
        })) => {}
        Ok(Err(error)) => return Err(status_error("watch operation deadline", error)),
        _ => return Err("watch operation deadline did not release the registration".into()),
    }
    log("expired watch released its registration");

    let identity = managed_boot::process_identity(&process, deadline)
        .await
        .map_err(|error| status_error("provider identity while listener closed", error))?;
    if identity.pid != pid || identity.start_state != 1 {
        return Err(format!(
            "provider exited while listener was closed: {identity:?}"
        ));
    }
    let missing = tokio::time::timeout_at(deadline, watch_once(&directory, first.publication_id))
        .await
        .map_err(|_| "watch listener peer close timed out")?
        .map_err(|error| status_error("watch listener peer close", error))?;
    if missing.publication_id != 0 {
        return Err(format!("closed listener still published: {missing:?}"));
    }
    match servicekit::wait_ready_async(&[process.get()], Some(1_000)).await {
        Err(sys::STATUS_WAIT_TIMED_OUT) => {}
        _ => return Err("provider Process became ready when only its listener closed".into()),
    }
    log("last listener peer close removed publication while process stayed alive");

    let rebound = tokio::time::timeout_at(deadline, watch_once(&directory, 0))
        .await
        .map_err(|_| "watch same-owner rebind timed out")?
        .map_err(|error| status_error("watch same-owner rebind", error))?;
    if rebound.publication_id == 0
        || rebound.publication_id == first.publication_id
        || rebound.owner_pid != pid
        || rebound.owner_instance != first.owner_instance
    {
        return Err(format!(
            "same-owner rebind did not get a fresh publication: first={first:?} rebound={rebound:?}"
        ));
    }
    log("same-owner rebind observed with fresh publication id");

    managed_boot::terminate(&process, true, deadline)
        .await
        .map_err(|error| status_error("terminate watch provider", error))?;
    tokio::time::timeout_at(deadline, managed_boot::wait_exit(&process))
        .await
        .map_err(|_| "provider did not exit before deadline")?
        .map_err(|error| status_error("reap watch provider", error))?;
    let removed = managed_boot::inspect(&directory, WATCH_URI, deadline)
        .await
        .map_err(|error| status_error("inspect after provider exit", error))?;
    if removed.publication_id != 0 {
        return Err("provider exit left its rebound listener published".into());
    }
    log("provider exit removed its remaining publication");

    let (authority_probe, authority_pid) =
        managed_boot::prepare(&launcher, "daemon-authority-probe", &[], deadline)
            .await
            .map_err(|error| status_error("prepare daemon authority probe", error))?;
    let authority_probe = endpoint(authority_probe);
    managed_boot::start(&authority_probe, deadline)
        .await
        .map_err(|error| status_error("start daemon authority probe", error))?;
    let result = tokio::time::timeout_at(deadline, managed_boot::wait_exit(&authority_probe))
        .await
        .map_err(|_| "daemon authority probe did not exit before deadline")?
        .map_err(|error| status_error("reap daemon authority probe", error))?;
    if result.pid != authority_pid as i64 || result.status != 0 {
        return Err(format!(
            "daemon authority probe exited with status {}",
            result.status
        ));
    }
    Ok(())
}

pub async fn supervise(context: Context) -> i64 {
    match run_supervisor(context).await {
        Ok(()) => {
            log("passed");
            // The isolated scratch tree has no normal vfsd restart owner. Stay
            // alive so its service-directory capability remains valid.
            std::future::pending::<()>().await;
            0
        }
        Err(error) => {
            log(&format!("failed: {error}"));
            1
        }
    }
}

pub async fn provider(context: Context) -> i64 {
    let mut info = sys::HandleInfo {
        struct_size: core::mem::size_of::<sys::HandleInfo>() as u32,
        ..sys::HandleInfo::default()
    };
    let status = unsafe { sys::_na_handle_get_info(context.service_directory_handle(), &mut info) };
    if status != sys::STATUS_OK
        || info.meta_rights & sys::RIGHT_TRANSFER != 0
        || info.protocol_rights & sys::SERVICE_DIRECTORY_RIGHT_CREATE_VIEW != 0
    {
        log("daemon directory unexpectedly exportable or derivable");
        return 1;
    }
    let descriptor = console_frontend::protocol_descriptor();
    let publish =
        || servicekit::publish_listener(context.service_directory_handle(), WATCH_URI, &descriptor);
    let first = match publish() {
        Ok(listener) => listener,
        Err(error) => {
            log(&format!("provider first publication failed: {error}"));
            return 1;
        }
    };
    log("provider first listener published");
    tokio::time::sleep(Duration::from_millis(1000)).await;
    drop(first);
    tokio::time::sleep(Duration::from_millis(1000)).await;
    let rebound = match publish() {
        Ok(listener) => listener,
        Err(error) => {
            log(&format!("provider rebind failed: {error}"));
            return 1;
        }
    };
    log("provider rebound listener published");
    std::future::pending::<()>().await;
    drop(rebound);
    0
}
