//! Native VFS mount manager.
//!
//! vfsd owns only the system namespace and mount topology. The root
//! filesystem data plane is provided by the independently bootstrapped
//! rootfsd worker through the authorized PCI block-device catalog; no archive
//! or local filesystem fallback is part of the startup path.

use servicekit::Context;

#[cfg(target_os = "linux")]
#[path = "host.rs"]
mod host;

#[cfg(target_os = "naos")]
use servicekit::boot;

#[cfg(target_os = "naos")]
use naos_idl::{
    CallError, OwnedHandle, ProtocolClientEndpoint, ResourceTransferBuilder, process, vfs,
};
#[cfg(target_os = "naos")]
use servicekit::publish_listener;
#[cfg(target_os = "naos")]
use servicekit::server::EndpointResource;
#[cfg(target_os = "naos")]
use vfsd::backend::RamFs;
#[cfg(target_os = "naos")]
use vfsd::server::VfsServer;

#[cfg(target_os = "naos")]
const FS_BYTE_BUDGET: u64 = 64 << 20;
#[cfg(target_os = "naos")]
const ROOT_MOUNT_TIMEOUT: core::time::Duration = core::time::Duration::from_secs(30);

#[cfg(target_os = "naos")]
async fn wait_worker_exit(handle: OwnedHandle) -> Result<i64, CallError> {
    let endpoint = unsafe { ProtocolClientEndpoint::from_raw(handle.into_raw()) };
    let mut request_wire = [0; process::WAIT_REQUEST_HEADER_BYTES];
    let mut invocation = process::submit_wait(
        &endpoint,
        &process::wait_request { flags: 0 },
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )?;
    let ready = servicekit::wait_ready_async(&[invocation.get()], None)
        .await
        .map_err(CallError::Status)?;
    if !ready.readable {
        return Err(CallError::Status(servicekit::sys::STATUS_IO_ERROR));
    }
    let mut reply_wire = [0; process::WAIT_RESPONSE_HEADER_BYTES];
    Ok(process::take_wait(&mut invocation, &mut reply_wire)?.status)
}

#[cfg(target_os = "linux")]
pub async fn run(context: Context) -> i64 {
    host::run(context).await
}

#[cfg(target_os = "naos")]
pub async fn run(context: Context) -> i64 {
    let mut vfs_server = VfsServer::new_external(RamFs::new(FS_BYTE_BUDGET));
    let admin_listener = match publish_listener(
        context.service_directory_handle(),
        servicekit::uri::FS_VFS_ADMIN,
        &vfs::protocol_descriptor(),
    ) {
        Ok(listener) => listener,
        Err(status) => {
            log::error!("publish vfs mount authority failed: {status}");
            return 1;
        }
    };
    log::info!(
        "mount authority ready service={}",
        servicekit::uri::FS_VFS_ADMIN
    );

    // The kernel publishes only the filesystem worker as an early module.
    // vfsd creates it after its mount authority is ready and receives the
    // executable image from rootfsd only after the disk root is mounted.
    let rootfsd = match boot::open_executable_module(&context, servicekit::uri::BOOT_MODULE_ROOTFSD)
    {
        Ok(image) => image,
        Err(error) => {
            log::error!("rootfsd boot module unavailable: {error:?}");
            return 1;
        }
    };
    let (worker_pid, worker_process) =
        match boot::spawn_early_service(&context, rootfsd, "/bin/sys/exfatd") {
            Ok(worker) => worker,
            Err(error) => {
                log::error!("rootfsd worker bootstrap failed: {error:?}");
                return 1;
            }
        };
    log::info!("rootfsd worker bootstrap requested pid={worker_pid}");
    let worker_exit = wait_worker_exit(worker_process);
    tokio::pin!(worker_exit);

    let mut request_wire = vec![0_u8; 65_536];
    let mut reply_wire = vec![0_u8; 65_536];
    let admin_listeners = [(admin_listener.get(), true)];
    let mount_deadline = tokio::time::Instant::now() + ROOT_MOUNT_TIMEOUT;
    while !vfs_server.root_route_ready() {
        let step = vfs_server.serve_once_async_with_listeners(
            &admin_listeners,
            &mut request_wire,
            &mut reply_wire,
        );
        let result = tokio::select! {
            biased;
            exit = &mut worker_exit => {
                log::error!("rootfsd worker stopped before root commit pid={worker_pid} outcome={exit:?}");
                return 1;
            }
            result = tokio::time::timeout_at(mount_deadline, step) => match result {
                Ok(result) => result,
                Err(_) => {
                    log::error!("system root did not commit within {ROOT_MOUNT_TIMEOUT:?}");
                    return 1;
                }
            }
        };
        if let Err(status) = result {
            if status != servicekit::sys::STATUS_WAIT_TIMED_OUT
                && status != servicekit::sys::STATUS_WOULD_BLOCK
            {
                log::error!("vfs mount manager stopped before root commit: {status}");
                return 1;
            }
        }
        tokio::task::yield_now().await;
    }

    // The worker registered a bounded read-only image copied from
    // /bin/sys/init on the selected system volume. Resolve it only after the
    // worker's root binding has committed.
    let init = match boot::open_executable_module(&context, servicekit::uri::SYSTEM_INIT_IMAGE) {
        Ok(image) => image,
        Err(error) => {
            log::error!("disk system init image unavailable: {error:?}");
            return 1;
        }
    };

    // This is the only publication point for the root Directory route in the
    // mounted-root boot. init cannot obtain a placeholder namespace before
    // the worker bind handshake has completed.
    let data_listener = match publish_listener(
        context.service_directory_handle(),
        servicekit::uri::FS_VFS,
        &naos_idl::directory::protocol_descriptor(),
    ) {
        Ok(listener) => listener,
        Err(status) => {
            log::error!("publish committed vfs root route failed: {status}");
            return 1;
        }
    };
    log::info!("root route ready service={}", servicekit::uri::FS_VFS);
    log::info!("ready service={}", servicekit::uri::FS_VFS);

    let root = vfs_server.backend().root();
    let root_handle = match vfs_server.new_directory_binding(root, root) {
        Ok(handle) => handle,
        Err(status) => {
            log::error!("root endpoint creation failed: {status}");
            return 1;
        }
    };
    let cwd_handle = match vfs_server.new_directory_binding(root, root) {
        Ok(handle) => handle,
        Err(status) => {
            log::error!("cwd endpoint creation failed: {status}");
            return 1;
        }
    };
    let mut root_endpoint = match EndpointResource::from_owned(
        root_handle,
        &naos_idl::directory::protocol_descriptor(),
    ) {
        Ok(endpoint) => endpoint,
        Err(error) => {
            log::error!("root endpoint descriptor failed: {error:?}");
            return 1;
        }
    };
    let mut cwd_endpoint =
        match EndpointResource::from_owned(cwd_handle, &naos_idl::directory::protocol_descriptor())
        {
            Ok(endpoint) => endpoint,
            Err(error) => {
                log::error!("cwd endpoint descriptor failed: {error:?}");
                return 1;
            }
        };
    match boot::spawn_init(&context, init, &mut root_endpoint, &mut cwd_endpoint) {
        Ok(pid) => log::info!("init spawned pid={pid}"),
        Err(error) => {
            log::error!("init spawn failed: {error:?}");
            return 1;
        }
    }

    let listeners = [(data_listener.get(), false), (admin_listener.get(), true)];
    loop {
        let result = tokio::select! {
            biased;
            exit = &mut worker_exit => {
                log::error!("committed system root is unavailable: rootfsd stopped pid={worker_pid} outcome={exit:?}");
                return 1;
            }
            result = vfs_server.serve_once_async_with_listeners(&listeners, &mut request_wire, &mut reply_wire) => result,
        };
        if let Err(status) = result {
            if status != servicekit::sys::STATUS_WAIT_TIMED_OUT
                && status != servicekit::sys::STATUS_WOULD_BLOCK
            {
                log::error!("vfs service loop stopped: {status}");
                return 1;
            }
        }
        if !vfs_server.root_route_ready() {
            log::error!("committed system root is unavailable");
            return 1;
        }
        tokio::task::yield_now().await;
    }
}
