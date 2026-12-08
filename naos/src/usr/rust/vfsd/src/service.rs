//! Native VFS mount manager.
//!
//! vfsd owns only the system namespace and mount topology. The root
//! filesystem data plane is provided by the independently bootstrapped
//! rootfsd worker through the authorized PCI block-device catalog; no archive
//! or local filesystem fallback is part of the startup path.

use servicekit::Context;

#[cfg(target_os = "naos")]
use servicekit::boot;

#[cfg(target_os = "linux")]
#[path = "host.rs"]
mod host;

#[cfg(target_os = "naos")]
use naos_idl::{vfs, CallError, OwnedHandle, ProtocolClientEndpoint};
#[cfg(target_os = "naos")]
use servicekit::publish_listener;
#[cfg(target_os = "naos")]
use vfsd::server::VfsServer;
#[cfg(target_os = "naos")]
use vfsd::{backend::RamFs, managed};

#[cfg(target_os = "naos")]
const FS_BYTE_BUDGET: u64 = 64 << 20;
#[cfg(target_os = "naos")]
const ROOT_MOUNT_TIMEOUT: core::time::Duration = core::time::Duration::from_secs(30);
#[cfg(target_os = "naos")]
const INITD_IMAGE_PATH: &str = "/bin/sys/initd";
#[cfg(target_os = "naos")]
const INITD_IMAGE_MAX_BYTES: u64 = 64 << 20;

#[cfg(target_os = "naos")]
async fn wait_worker_exit(handle: OwnedHandle) -> Result<i64, CallError> {
    let endpoint = unsafe { ProtocolClientEndpoint::from_raw(handle.into_raw()) };
    Ok(servicekit::managed_boot::wait_exit(&endpoint).await?.status)
}

#[cfg(target_os = "linux")]
pub async fn run(context: Context) -> i64 {
    host::run(context).await
}

#[cfg(target_os = "naos")]
pub async fn run(context: Context) -> i64 {
    let boot_started = tokio::time::Instant::now();
    let config_deadline = boot_started + ROOT_MOUNT_TIMEOUT;
    let mut vfs_server = VfsServer::new_external(RamFs::new(FS_BYTE_BUDGET));
    let bootstrap_context = context;
    let config_bytes = match managed::read_configset(&bootstrap_context, config_deadline).await {
        Ok(bytes) => bytes,
        Err(error) => {
            log::error!("boot configset unavailable: {error:?}");
            return 1;
        }
    };
    let plan = match managed::parse_config(&config_bytes) {
        Ok(plan) => plan,
        Err(error) => {
            log::error!("boot config invalid: {error}");
            return 1;
        }
    };
    let manager_directory =
        match managed::activate_boot_manager_view(&bootstrap_context, &plan, config_deadline).await
        {
            Ok(directory) => directory,
            Err(error) => {
                log::error!("boot manager ServiceDirectory activation failed: {error:?}");
                return 1;
            }
        };
    let context = bootstrap_context.with_service_directory(manager_directory.get());
    let boot_timeout = core::time::Duration::from_millis(u64::from(plan.manifest.root_timeout_ms));
    let boot_deadline = boot_started + boot_timeout;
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
    if let Err(error) = managed::precheck_required_modules(&context, &plan, boot_deadline).await {
        log::error!("required boot module precheck failed: {error:?}");
        return 1;
    }
    let early_start = managed::start_early(&context, &plan, boot_deadline);
    tokio::pin!(early_start);

    let mut request_wire = vec![0_u8; 65_536];
    let mut reply_wire = vec![0_u8; 65_536];
    let admin_listeners = [(admin_listener.get(), true)];
    let mut early_startup: Option<managed::EarlyStartup> = None;
    while !vfs_server.root_route_ready() || early_startup.is_none() {
        tokio::select! {
            biased;
            exit = async { early_startup.as_mut().unwrap().monitors.join_next().await }, if early_startup.is_some() => {
                log::error!("rootfsd worker stopped before root commit, early process outcome={exit:?}");
                return 1;
            }
            result = &mut early_start, if early_startup.is_none() => match result {
                Ok(startup) => {
                    log::info!("early roles ready count={}", startup.monitors.len());
                    early_startup = Some(startup);
                }
                Err(error) => {
                    log::error!("early role launch failed: {error:?}");
                    return 1;
                }
            },
            result = tokio::time::timeout_at(boot_deadline,
                vfs_server.serve_once_async_with_listeners(
                    &admin_listeners, &mut request_wire, &mut reply_wire,
                )
            ) => match result {
                Ok(Ok(())) => {}
                Ok(Err(status)) if status == servicekit::sys::STATUS_WAIT_TIMED_OUT
                    || status == servicekit::sys::STATUS_WOULD_BLOCK => {}
                Ok(Err(status)) => {
                    log::error!("vfs mount manager stopped before root commit: {status}");
                    return 1;
                }
                Err(_) => {
                    log::error!("system root did not commit within {boot_timeout:?}");
                    return 1;
                }
            }
        }
    }
    let mut early_startup = early_startup.unwrap();

    // The root Directory route is published only after the worker's root
    // binding has committed, so consumers cannot obtain a placeholder root.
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
    let initd_startup_started = tokio::time::Instant::now();

    let directory_endpoint_started = tokio::time::Instant::now();
    let service_directory = match managed::service_directory_endpoint(&context) {
        Ok(endpoint) => endpoint,
        Err(error) => {
            log::error!("initd ServiceDirectory endpoint unavailable: {error:?}");
            return 1;
        }
    };
    log::info!(
        "startup phase=initd_service_directory_endpoint elapsed_us={}",
        directory_endpoint_started.elapsed().as_micros()
    );
    let vfs_connect_started = tokio::time::Instant::now();
    let filesystem_root = match managed::connect_vfs_root(&service_directory, boot_deadline).await {
        Ok(endpoint) => endpoint,
        Err(error) => {
            log::error!("initd VFS root connection failed: {error:?}");
            return 1;
        }
    };
    log::info!(
        "startup phase=initd_vfs_connect elapsed_us={}",
        vfs_connect_started.elapsed().as_micros()
    );

    // Materialize the supervisor from the committed root through the same
    // File API used for managed system images. The vfs server must continue
    // servicing requests while this self-client is waiting for File RPCs.
    let initd_materialize_started = tokio::time::Instant::now();
    let vfs_listeners = [(data_listener.get(), false), (admin_listener.get(), true)];
    let init = {
        let init_materialize =
            managed::materialize_path_from_root(&filesystem_root, INITD_IMAGE_PATH, boot_deadline);
        tokio::pin!(init_materialize);
        let init = loop {
            tokio::select! {
                biased;
                exit = early_startup.monitors.join_next() => {
                    log::error!("early role exited while materializing initd outcome={exit:?}");
                    return 1;
                }
                result = &mut init_materialize => match result {
                    Ok((image, size)) if size > 0 && size <= INITD_IMAGE_MAX_BYTES => {
                        break servicekit::memory::MemoryObject::from_owned(image);
                    }
                    Ok((_, size)) => {
                        log::error!("system initd has invalid size: {size}");
                        return 1;
                    }
                    Err(error) => {
                        log::error!("system initd materialization failed path={INITD_IMAGE_PATH}: {error:?}");
                        return 1;
                    }
                },
                result = tokio::time::timeout_at(
                    boot_deadline,
                    vfs_server.serve_once_async_with_listeners(
                        &vfs_listeners, &mut request_wire, &mut reply_wire,
                    ),
                ) => match result {
                    Ok(Ok(())) => {}
                    Ok(Err(status)) if status == servicekit::sys::STATUS_WAIT_TIMED_OUT
                        || status == servicekit::sys::STATUS_WOULD_BLOCK => {}
                    Ok(Err(status)) => {
                        log::error!("vfs stopped while materializing initd: {status}");
                        return 1;
                    }
                    Err(_) => {
                        log::error!("system initd materialization timed out");
                        return 1;
                    }
                }
            }
        };
        init
    };
    log::info!(
        "startup phase=initd_image_materialize elapsed_us={}",
        initd_materialize_started.elapsed().as_micros()
    );

    let launcher_listener_started = tokio::time::Instant::now();
    let launcher_listener = match publish_listener(
        context.service_directory_handle(),
        servicekit::uri::MANAGED_SERVICE_LAUNCHER,
        &naos_idl::managed_service_launcher::protocol_descriptor(),
    ) {
        Ok(listener) => listener,
        Err(status) => {
            log::error!("publish managed launcher failed: {status}");
            return 1;
        }
    };
    log::info!(
        "startup phase=managed_launcher_publish elapsed_us={}",
        launcher_listener_started.elapsed().as_micros()
    );

    let directory_bindings_started = tokio::time::Instant::now();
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
    let broker_root = match vfs_server.new_directory_binding(root, root) {
        Ok(handle) => handle,
        Err(status) => {
            log::error!("broker root endpoint creation failed: {status}");
            return 1;
        }
    };
    let broker_cwd = match vfs_server.new_directory_binding(root, root) {
        Ok(handle) => handle,
        Err(status) => {
            log::error!("broker cwd endpoint creation failed: {status}");
            return 1;
        }
    };
    log::info!(
        "startup phase=initd_directory_bindings elapsed_us={}",
        directory_bindings_started.elapsed().as_micros()
    );
    let service_directory_started = tokio::time::Instant::now();
    let service_directory = match managed::derive_initd_view(&context, &plan, boot_deadline).await {
        Ok(directory) => directory,
        Err(error) => {
            log::error!("initd service directory view failed: {error:?}");
            return 1;
        }
    };
    log::info!(
        "startup phase=initd_service_directory elapsed_us={}",
        service_directory_started.elapsed().as_micros()
    );
    let prepare_init_started = tokio::time::Instant::now();
    let (init_pid, init_process) =
        match boot::prepare_init(&context, init, root_handle, cwd_handle, service_directory) {
            Ok(process) => process,
            Err(error) => {
                log::error!("initd preparation failed: {error:?}");
                return 1;
            }
        };
    log::info!(
        "startup phase=initd_prepare_process elapsed_us={}",
        prepare_init_started.elapsed().as_micros()
    );
    let launch_control_started = tokio::time::Instant::now();
    let launch_control = match managed::open_launch_control(&context, boot_deadline).await {
        Ok(endpoint) => endpoint,
        Err(error) => {
            log::error!("boot launch control unavailable: {error:?}");
            return 1;
        }
    };
    log::info!(
        "startup phase=launch_control_open elapsed_us={}",
        launch_control_started.elapsed().as_micros()
    );
    let profile_setup_started = tokio::time::Instant::now();
    {
        let profiles = managed::commit_init_profiles(
            &launch_control,
            &filesystem_root,
            &plan,
            &init_process,
            boot_deadline,
        );
        tokio::pin!(profiles);
        loop {
            tokio::select! {
                biased;
                exit = early_startup.monitors.join_next() => {
                    log::error!("early role exited before profile commit outcome={exit:?}");
                    return 1;
                }
                result = &mut profiles => match result {
                    Ok(()) => break,
                    Err(error) => {
                        log::error!("managed profile commit failed: {error:?}");
                        return 1;
                    }
                },
                result = tokio::time::timeout_at(boot_deadline,
                    vfs_server.serve_once_async_with_listeners(
                        &vfs_listeners,
                        &mut request_wire, &mut reply_wire)) => match result {
                    Ok(Ok(())) => {},
                    Ok(Err(status)) if status == servicekit::sys::STATUS_WAIT_TIMED_OUT
                        || status == servicekit::sys::STATUS_WOULD_BLOCK => {},
                    Ok(Err(status)) => {
                        log::error!("vfs stopped while materializing managed images: {status}");
                        return 1;
                    }
                    Err(_) => {
                        log::error!("managed profile materialization timed out");
                        return 1;
                    }
                }
            }
        }
    }
    drop(filesystem_root);
    log::info!(
        "startup phase=initd_profiles_prepare_and_commit elapsed_us={}",
        profile_setup_started.elapsed().as_micros()
    );
    let process_endpoint_started = tokio::time::Instant::now();
    let init_endpoint = match servicekit::managed_boot::duplicate(init_process.get()) {
        Ok(handle) => servicekit::managed_boot::endpoint(handle),
        Err(error) => {
            log::error!("initd process endpoint failed: {error:?}");
            return 1;
        }
    };
    log::info!(
        "startup phase=initd_process_endpoint elapsed_us={}",
        process_endpoint_started.elapsed().as_micros()
    );
    let process_identity_started = tokio::time::Instant::now();
    let init_identity =
        match servicekit::managed_boot::process_identity(&init_endpoint, boot_deadline).await {
            Ok(identity) => identity,
            Err(error) => {
                log::error!("initd process identity unavailable for managed launcher: {error:?}");
                return 1;
            }
        };
    log::info!(
        "startup phase=initd_process_identity elapsed_us={}",
        process_identity_started.elapsed().as_micros()
    );
    let initd_start_started = tokio::time::Instant::now();
    tokio::select! {
        biased;
        exit = early_startup.monitors.join_next() => {
            log::error!("early role exited before initd handoff outcome={exit:?}");
            return 1;
        }
        result = servicekit::managed_boot::start(&init_endpoint, boot_deadline) => match result {
            Ok(()) => log::info!("initd started pid={init_pid}"),
            Err(error) => {
                log::error!("initd spawn failed: {error:?}");
                return 1;
            }
        },
    }
    log::info!(
        "startup phase=initd_process_start elapsed_us={}",
        initd_start_started.elapsed().as_micros()
    );
    log::info!(
        "startup phase=vfs_ready_to_initd_started elapsed_us={}",
        initd_startup_started.elapsed().as_micros()
    );

    let broker = managed::serve_managed_launcher(
        launcher_listener,
        context,
        plan.clone(),
        launch_control,
        match servicekit::managed_boot::duplicate(init_process.get()) {
            Ok(handle) => handle,
            Err(error) => {
                log::error!("managed initd process clone failed: {error:?}");
                return 1;
            }
        },
        broker_root,
        broker_cwd,
        init_identity.instance_id,
        core::mem::take(&mut early_startup.instances),
    );
    let mut broker_task = tokio::spawn(async move {
        if let Err(error) = broker.await {
            log::error!("managed launcher stopped: {error:?}");
            return Err(error);
        }
        Ok::<(), CallError>(())
    });

    let init_wait = wait_worker_exit(init_process);
    tokio::pin!(init_wait);
    loop {
        let result = tokio::select! {
            biased;
            exit = &mut init_wait => {
                log::error!("initd exited pid={init_pid} outcome={exit:?}");
                return 1;
            }
            exit = early_startup.monitors.join_next(), if !early_startup.monitors.is_empty() => {
                log::error!("early role exited unexpectedly outcome={exit:?}");
                log::error!("committed system root is unavailable");
                return 1;
            }
            result = &mut broker_task => {
                log::error!("managed launcher actor exited: {result:?}");
                return 1;
            }
            result = vfs_server.serve_once_async_with_listeners(&vfs_listeners, &mut request_wire, &mut reply_wire) => result,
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
