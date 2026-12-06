//! Boot-authority regression smoke used when this binary temporarily replaces vfsd.

use std::ffi::CString;
use std::time::Duration;

use naos_idl::{
    CallError, OwnedHandle, ProtocolClientEndpoint, ResourceTransferBuilder, boot_launch_control,
    memory_object, service_directory,
};
use servicekit::managed_boot::{self, Grant, GrantOperation};
use servicekit::{Context, sys};
use tokio::time::Instant;

const BOOT_DRIVER_URI: &str = "naos://service/boot/module/pdrv-vblk";
const PLATFORM_ROOTS: [&str; 3] = [
    "naos://kernel/firmware/root",
    "naos://kernel/hw/acpi-fixed",
    "naos://kernel/hw/acpi-resource-authority",
];

fn endpoint(handle: OwnedHandle) -> ProtocolClientEndpoint {
    unsafe { ProtocolClientEndpoint::from_raw(handle.into_raw()) }
}

fn log(message: &str) {
    let message = CString::new(format!("rust-smoke-suite: vfsd boot authority {message}"))
        .expect("boot authority smoke diagnostic contains no NUL");
    super::native_smoke::log(message.as_bytes_with_nul());
}

fn expect_access_denied<T>(result: Result<T, CallError>, operation: &str) -> Result<(), String> {
    match result {
        Err(CallError::Status(sys::STATUS_ACCESS_DENIED)) => Ok(()),
        Err(CallError::Outcome {
            protocol_error: -13,
            ..
        }) => Ok(()),
        Err(error) => Err(format!("{operation} expected EACCES, got {error:?}")),
        Ok(_) => Err(format!("{operation} unexpectedly succeeded")),
    }
}

fn boot_module_grant(binding: u8) -> Grant {
    Grant {
        uri: BOOT_DRIVER_URI.into(),
        operation: GrantOperation::Resolve,
        binding,
        protocol_uuid: memory_object::PROTOCOL_UUID,
        min_revision: memory_object::PROTOCOL_REVISION,
        max_revision: memory_object::PROTOCOL_REVISION,
        features: memory_object::PROTOCOL_FEATURES,
        protocol_rights: sys::MEMORY_RIGHT_READ | sys::MEMORY_RIGHT_MAP | sys::MEMORY_RIGHT_INFO,
        meta_rights: sys::RIGHT_TRANSFER | sys::RIGHT_WAIT | sys::RIGHT_INSPECT,
    }
}

async fn prepare_platform(
    context: Context,
    launch: &ProtocolClientEndpoint,
    arguments: &OwnedHandle,
    dependencies: &[managed_boot::Dependency],
    deadline: Instant,
) -> Result<(ProtocolClientEndpoint, u64), CallError> {
    let wire = managed_boot::encode_dependencies(dependencies)?;
    let mut resources = ResourceTransferBuilder::new();
    let request = boot_launch_control::prepare_early_request {
        role: 1,
        argv_env: resources
            .push_duplicate(arguments)
            .map_err(CallError::Resource)?,
        dependency_count: dependencies.len() as u32,
        dependencies: &wire,
        stdin_stream: resources
            .push_move(managed_boot::duplicate(context.stdin_stream())?)
            .map_err(CallError::Resource)?,
        stdout_stream: resources
            .push_move(managed_boot::duplicate(context.stdout_stream())?)
            .map_err(CallError::Resource)?,
        stderr_stream: resources
            .push_move(managed_boot::duplicate(context.stderr_stream())?)
            .map_err(CallError::Resource)?,
        stdin_source: 1,
        stdout_source: 1,
        stderr_source: 1,
        grant_count: 0,
        derive_views: 0,
        grants: Vec::new(),
        allow_process_spawn: 0,
    };
    let (reply, mut handles) = servicekit::managed_boot_call!(
        boot_launch_control::submit_prepare_early,
        boot_launch_control::take_prepare_early,
        launch,
        request,
        deadline,
        boot_launch_control::PREPARE_EARLY_REQUEST_HEADER_BYTES + wire.len(),
        boot_launch_control::PREPARE_EARLY_RESPONSE_HEADER_BYTES,
        resources
    )?;
    let process = handles
        .take(reply.process)
        .ok_or(CallError::InvalidHandle)?;
    Ok((endpoint(process), reply.pid))
}

async fn exercise_early_slot(
    context: Context,
    source: &ProtocolClientEndpoint,
    deadline: Instant,
) -> Result<(), String> {
    let launch = endpoint(
        managed_boot::resolve(source, servicekit::uri::BOOT_LAUNCH_CONTROL, deadline)
            .await
            .map_err(|error| format!("resolve boot launch control: {error:?}"))?,
    );
    let mut dependencies = Vec::new();
    for uri in PLATFORM_ROOTS {
        let publication = managed_boot::inspect(source, uri, deadline)
            .await
            .map_err(|error| format!("inspect platform dependency {uri}: {error:?}"))?;
        if publication.publication_id == 0 {
            return Err(format!("platform dependency {uri} is unavailable"));
        }
        dependencies.push(managed_boot::Dependency {
            uri: uri.into(),
            publication_id: publication.publication_id,
        });
    }
    let name = b"platformd";
    let mut arguments = Vec::new();
    arguments.extend_from_slice(&1_u32.to_le_bytes());
    arguments.extend_from_slice(&0_u32.to_le_bytes());
    arguments.extend_from_slice(&(name.len() as u32).to_le_bytes());
    arguments.extend_from_slice(name);
    let arguments = servicekit::memory::create_and_fill_read_only_async(&arguments)
        .await
        .map_err(|error| format!("seal platform arguments: {error:?}"))?;
    let prepare = || prepare_platform(context, &launch, &arguments, &dependencies, deadline);

    let expect_busy = |result: Result<(ProtocolClientEndpoint, u64), CallError>| match result {
        Err(CallError::Outcome {
            protocol_error: -16,
            ..
        }) => Ok(()),
        Err(error) => Err(format!("occupied platform role expected EBUSY: {error:?}")),
        Ok(_) => Err("occupied platform role allowed another process".into()),
    };
    let (unstarted, unstarted_pid) = prepare()
        .await
        .map_err(|error| format!("prepare deferred platform role: {error:?}"))?;
    expect_busy(prepare().await)?;
    drop(unstarted);

    let (process, pid) = prepare()
        .await
        .map_err(|error| format!("prepare platform after dropping result: {error:?}"))?;
    if pid == unstarted_pid {
        return Err("reprepared platform role reused the aborted instance".into());
    }
    log("last deferred Process handle released the early role slot");
    managed_boot::start(&process, deadline)
        .await
        .map_err(|error| format!("start platform role: {error:?}"))?;
    managed_boot::start(&process, deadline)
        .await
        .map_err(|error| format!("repeat Process.start: {error:?}"))?;
    expect_busy(prepare().await)?;
    managed_boot::terminate(&process, true, deadline)
        .await
        .map_err(|error| format!("stop platform role: {error:?}"))?;
    tokio::time::timeout_at(deadline, managed_boot::wait_exit(&process))
        .await
        .map_err(|_| "platform role did not exit before deadline")?
        .map_err(|error| format!("reap platform role: {error:?}"))?;
    expect_busy(prepare().await)?;
    log("started early role rejected another instance after reap");
    Ok(())
}

async fn run_checks(context: Context) -> Result<servicekit::memory::MemoryObject, String> {
    let deadline = Instant::now() + Duration::from_secs(15);
    let source = endpoint(
        managed_boot::duplicate(context.service_directory_handle())
            .map_err(|error| format!("duplicate vfsd ServiceDirectory: {error:?}"))?,
    );
    let initial = managed_boot::inspect(&source, BOOT_DRIVER_URI, deadline)
        .await
        .map_err(|error| format!("inspect boot-module publication: {error:?}"))?;
    if initial.publication_id == 0 {
        return Err("pdrv-vblk was not published at boot".into());
    }
    let short_record = [0_u8; 59];
    let table = servicekit::memory::create_and_fill_read_only_async(&short_record)
        .await
        .map_err(|error| format!("seal malformed grant table: {error:?}"))?;
    let mut resources = ResourceTransferBuilder::new();
    let object = resources
        .push_duplicate(&table)
        .map_err(|error| format!("attach grant table: {error:?}"))?;
    match servicekit::managed_boot_call!(
        service_directory::submit_derive_view,
        service_directory::take_derive_view,
        &source,
        service_directory::derive_view_request {
            entry_count: 1,
            table_bytes: short_record.len() as u32,
            table: vec![service_directory::UriGrantTable { object }],
        },
        deadline,
        service_directory::DERIVE_VIEW_REQUEST_HEADER_BYTES + 16,
        service_directory::DERIVE_VIEW_RESPONSE_HEADER_BYTES,
        resources
    ) {
        Err(CallError::Outcome {
            protocol_error: -22,
            ..
        }) => {}
        Err(error) => {
            return Err(format!(
                "truncated grant table expected EINVAL, got {error:?}"
            ));
        }
        Ok(_) => return Err("truncated grant table was accepted".into()),
    }

    // The grant URI and protocol are valid, but the declared binding lies.
    // ServiceDirectory must reject it before removing the one-shot publication.
    let mismatched_view = managed_boot::derive_view(
        &source,
        &[boot_module_grant(sys::BINDING_KERNEL_VIEW as u8)],
        deadline,
    )
    .await
    .map_err(|error| format!("derive mismatched typed grant: {error:?}"))?;
    let mismatched_view = endpoint(mismatched_view);
    expect_access_denied(
        managed_boot::resolve(&mismatched_view, BOOT_DRIVER_URI, deadline).await,
        "resolve with mismatched MemoryObject binding",
    )?;
    log("rejected mismatched boot-module binding without consuming publication");
    let mut wrong_revision = boot_module_grant(sys::BINDING_MEMORY_OBJECT as u8);
    wrong_revision.min_revision += 1;
    wrong_revision.max_revision += 1;
    let wrong_revision = endpoint(
        managed_boot::derive_view(&source, &[wrong_revision], deadline)
            .await
            .map_err(|error| format!("derive revision-mismatched view: {error:?}"))?,
    );
    expect_access_denied(
        managed_boot::resolve(&wrong_revision, BOOT_DRIVER_URI, deadline).await,
        "resolve with mismatched MemoryObject revision",
    )?;

    let authorized_view = managed_boot::derive_view(
        &source,
        &[boot_module_grant(sys::BINDING_MEMORY_OBJECT as u8)],
        deadline,
    )
    .await
    .map_err(|error| format!("derive authorized typed grant: {error:?}"))?;
    let authorized_view = endpoint(authorized_view);
    let module = managed_boot::resolve(&authorized_view, BOOT_DRIVER_URI, deadline)
        .await
        .map_err(|error| {
            format!("authorized pdrv-vblk resolve after rejected mismatch: {error:?}")
        })?;
    let module = servicekit::memory::MemoryObject::from_owned(module);
    if !module.size().is_some_and(|size| size > 0) {
        return Err("authorized pdrv-vblk resolve returned an empty/unknown MemoryObject".into());
    }
    log("authorized typed grant consumed pdrv-vblk after mismatch rejection");
    let removed = tokio::time::timeout_at(
        deadline,
        managed_boot::watch(&source, BOOT_DRIVER_URI, initial.publication_id),
    )
    .await
    .map_err(|_| "watch after boot-module consumption timed out")?
    .map_err(|error| format!("watch consumed boot module: {error:?}"))?;
    if removed.publication_id != 0 {
        return Err("consumed boot-module publication remained present".into());
    }
    exercise_early_slot(context, &source, deadline).await?;
    Ok(module)
}

pub async fn run(context: Context) -> i64 {
    let module = match run_checks(context).await {
        Ok(module) => module,
        Err(error) => {
            log(&format!("smoke failed: {error}"));
            return 1;
        }
    };
    log("passed");
    // A replaced vfsd must remain alive after success so the supervisor does
    // not treat a passing smoke as an early-role process failure. Holding the
    // transferred one-shot object also keeps its authorized handoff observable.
    std::future::pending::<()>().await;
    drop(module);
    0
}
