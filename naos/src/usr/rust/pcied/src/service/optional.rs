use super::*;
use naos_idl::{
    ResourceSlot, directory, display_device as display_idl, entropy_source as entropy,
    input_device as input_idl, network_device as net_idl, stream,
    transport::{RpcMethodReply, RpcOutcome},
    virtio_console as vcon_idl, virtio_device_access as access,
};
use servicekit::{
    managed_boot::{Grant, GrantOperation},
    server::{EndpointResource, Server},
    sys,
};
use std::time::Duration;

const OPTIONAL_PROFILE_RIGHTS: u32 = PCI_DRIVER_PROFILE_READ_CONFIG
    | PCI_DRIVER_PROFILE_DMA_DOMAIN
    | PCI_DRIVER_PROFILE_ROUTE_INTERRUPT;

const OPTIONAL_IMAGE_URI: &str = "naos://service/boot/module/pdrv-vio";

struct OptionalClass {
    name: &'static str,
    executable_path: &'static str,
    device_ids: &'static [u16],
    private_uri: &'static str,
    public_uri: &'static str,
    descriptor: fn() -> sys::ProtocolDescriptor,
}

const OPTIONAL_CLASSES: &[OptionalClass] = &[
    OptionalClass {
        name: "rng",
        executable_path: "/bin/drive/virtio-rngd",
        device_ids: &[0x1044],
        private_uri: crate::virtio_io::RNG_URI,
        public_uri: "naos://system/pci/rng",
        descriptor: entropy::protocol_descriptor,
    },
    OptionalClass {
        name: "net",
        executable_path: "/bin/drive/virtio-netd",
        device_ids: &[0x1000, 0x1041],
        private_uri: crate::virtio_net::NET_URI,
        public_uri: "naos://system/pci/net",
        descriptor: net_idl::protocol_descriptor,
    },
    OptionalClass {
        name: "console",
        executable_path: "/bin/drive/virtio-consoled",
        device_ids: &[0x1003, 0x1043],
        private_uri: crate::virtio_console::CONSOLE_URI,
        public_uri: "naos://system/pci/console",
        descriptor: vcon_idl::protocol_descriptor,
    },
    OptionalClass {
        name: "input",
        executable_path: "/bin/drive/virtio-inputd",
        device_ids: &[0x1052],
        private_uri: crate::virtio_input::INPUT_URI,
        public_uri: "naos://system/pci/input",
        descriptor: input_idl::protocol_descriptor,
    },
    OptionalClass {
        name: "gpu",
        executable_path: "/bin/drive/virtio-gpud",
        device_ids: &[0x1050],
        private_uri: crate::virtio_gpu::GPU_URI,
        public_uri: "naos://system/pci/gpu",
        descriptor: display_idl::protocol_descriptor,
    },
];

fn driver_binding_for(class: &OptionalClass, device_id: u16) -> DriverBinding {
    DriverBinding {
        compatible_id: DriverCompatibleId::Pci {
            vendor_id: 0x1af4,
            device_id,
        },
        image_uri: OPTIONAL_IMAGE_URI,
        executable_path: class.executable_path,
        profile_rights: OPTIONAL_PROFILE_RIGHTS,
        profile_bar_mask: 0,
    }
}

fn find_class(vendor_id: u16, device_id: u16) -> Option<&'static OptionalClass> {
    if vendor_id != 0x1af4 {
        return None;
    }
    OPTIONAL_CLASSES
        .iter()
        .find(|class| class.device_ids.contains(&device_id))
}

pub(super) fn private_grants(driver: &DriverBinding) -> Vec<Grant> {
    let DriverCompatibleId::Pci {
        vendor_id,
        device_id,
    } = driver.compatible_id
    else {
        return Vec::new();
    };
    if driver.image_uri != OPTIONAL_IMAGE_URI {
        return Vec::new();
    }
    let Some(class) = find_class(vendor_id, device_id) else {
        return Vec::new();
    };
    let desc = (class.descriptor)();
    let mut grants = vec![Grant {
        uri: class.private_uri.into(),
        operation: GrantOperation::Listen,
        binding: sys::BINDING_SERVER_END as u8,
        protocol_uuid: desc.uuid.bytes,
        min_revision: desc.revision,
        max_revision: desc.revision,
        features: desc.features,
        protocol_rights: sys::PROTOCOL_RIGHT_INVOKE,
        meta_rights: 0,
    }];
    if class.name == "console" {
        grants.push(Grant {
            uri: crate::virtio_console::CONSOLE_KLOG_PRIVATE_URI.into(),
            operation: GrantOperation::Resolve,
            binding: sys::BINDING_KERNEL_VIEW as u8,
            protocol_uuid: stream::PROTOCOL_UUID,
            min_revision: stream::PROTOCOL_REVISION,
            max_revision: stream::PROTOCOL_REVISION,
            features: stream::PROTOCOL_FEATURES,
            protocol_rights: sys::PROTOCOL_RIGHT_INVOKE,
            meta_rights: sys::RIGHT_WAIT | sys::RIGHT_INSPECT | sys::RIGHT_TRANSFER,
        });
        grants.push(Grant {
            uri: crate::virtio_console::CONSOLE_VFS_PRIVATE_URI.into(),
            operation: GrantOperation::Resolve,
            binding: sys::BINDING_CLIENT_END as u8,
            protocol_uuid: directory::PROTOCOL_UUID,
            min_revision: directory::PROTOCOL_REVISION,
            max_revision: directory::PROTOCOL_REVISION,
            features: directory::PROTOCOL_FEATURES,
            protocol_rights: sys::PROTOCOL_RIGHT_INVOKE,
            meta_rights: sys::RIGHT_WAIT | sys::RIGHT_INSPECT | sys::RIGHT_TRANSFER,
        });
    }
    grants
}

struct Slot {
    address: PciAddress,
    directory: OwnedHandle,
    #[cfg(feature = "pci-msi-route-smoke")]
    kill_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

struct Broker {
    class: &'static OptionalClass,
    generation: u64,
    slots: Vec<Option<Slot>>,
}

fn failure(protocol_error: i64) -> RpcOutcome {
    RpcOutcome {
        execution: 0,
        reason: 0,
        protocol_error,
    }
}

async fn connect(
    class: &'static OptionalClass,
    directory: &OwnedHandle,
) -> Result<EndpointResource, RpcOutcome> {
    let desc = (class.descriptor)();
    let endpoint = servicekit::connect_until(
        directory.get(),
        class.private_uri,
        desc.uuid.bytes,
        desc.protocol_rights,
        desc.revision,
        desc.features,
        Duration::from_secs(10),
    )
    .await
    .map_err(|_| failure(-19))?;
    // Transfer ownership to the reply only after checking the private endpoint.
    let handle = unsafe { OwnedHandle::from_raw(endpoint.into_raw()) };
    let info = naos_idl::handle_info(handle.get()).map_err(|_| failure(-5))?;
    if info.binding != sys::BINDING_CLIENT_END
        || info.scope != desc.scope
        || info.revision != desc.revision
        || info.features != desc.features
        || info.protocol_uuid.bytes != desc.uuid.bytes
    {
        return Err(failure(-13));
    }
    EndpointResource::from_owned_capability(
        handle,
        &desc,
        sys::RIGHT_TRANSFER | sys::RIGHT_WAIT | sys::RIGHT_INSPECT,
        desc.protocol_rights,
    )
    .map_err(|_| failure(-13))
}

impl access::VirtioDeviceAccessServiceKitHandler<()> for Broker {
    type Resource = EndpointResource;
    async fn open<'s>(
        &'s mut self,
        _: &mut (),
        value: access::open_request,
    ) -> Result<RpcMethodReply<access::open_response, Self::Resource>, RpcOutcome> {
        #[cfg(feature = "pci-msi-route-smoke")]
        if value.index & 0x8000_0000 != 0 {
            let idx = (value.index & 0x7fff_ffff) as usize;
            let slot = self
                .slots
                .get_mut(idx)
                .and_then(Option::as_mut)
                .ok_or_else(|| failure(-19))?;
            if let Some(kill_tx) = slot.kill_tx.take() {
                let _ = kill_tx.send(());
            }
            return Err(failure(-5));
        }
        let slot = self
            .slots
            .get(value.index as usize)
            .and_then(Option::as_ref)
            .ok_or_else(|| failure(-19))?;
        let mut reply = RpcMethodReply::new(access::open_response {
            generation: self.generation,
            endpoint: ResourceSlot::new(0).ok_or_else(|| failure(-5))?,
        });
        reply.resources.push(connect(self.class, &slot.directory).await?);
        Ok(reply)
    }

    async fn list<'s>(
        &'s mut self,
        _: &mut (),
        _value: access::list_request,
    ) -> Result<RpcMethodReply<access::list_response, Self::Resource>, RpcOutcome> {
        let mut slots = [access::VirtioDeviceSlot::default(); 16];
        let mut count = 0usize;
        for (idx, slot) in self.slots.iter().enumerate() {
            if count >= slots.len() {
                break;
            }
            slots[count] = access::VirtioDeviceSlot {
                index: idx as u32,
                online: u32::from(slot.is_some()),
            };
            count += 1;
        }
        Ok(RpcMethodReply::new(access::list_response {
            generation: self.generation,
            count: count as u32,
            slots,
        }))
    }
}

async fn run_class_broker(
    context: &Context,
    mut broker: Broker,
    mut exits: tokio::sync::mpsc::UnboundedReceiver<PciDriverExitEvent>,
) {
    let mut server = match Server::publish(
        &context.service_directory(),
        broker.class.public_uri,
        &access::protocol_descriptor(),
        access::validate_request_transport_resources,
    )
    .await
    {
        Ok(s) => s,
        Err(e) => {
            log::error!("publish {} broker: {e:?}", broker.class.name);
            return;
        }
    };
    log::info!(
        "published optional PCI broker class={} uri={} count={}",
        broker.class.name,
        broker.class.public_uri,
        broker.slots.len()
    );
    while broker.slots.iter().any(Option::is_some) {
        tokio::select! {
            event = exits.recv() => {
                let Some(event) = event else { return };
                for slot in &mut broker.slots {
                    if slot.as_ref().is_some_and(|s| s.address == event.address) {
                        log::warn!(
                            "removed optional PCI driver class={} address={}",
                            broker.class.name,
                            event.address
                        );
                        *slot = None;
                    }
                }
            }
            request = server.next() => {
                let request = match request {
                    Ok(r) => r,
                    Err(ServerError::PeerClosed | ServerError::Protocol) => continue,
                    Err(_) => return,
                };
                let result = access::dispatch_servicekit(&request.rpc_request(), &mut (), &mut broker).await;
                let _ = server.respond_dispatch(request, result).await;
            }
        }
    }
}

pub(super) async fn run(
    context: &Context,
    topology: &PlatformPciTopologyClient,
    tree: &PciFabricTree,
) {
    let mut image = None;
    let mut active_brokers: Vec<(
        Broker,
        tokio::sync::mpsc::UnboundedReceiver<PciDriverExitEvent>,
    )> = Vec::new();

    for class in OPTIONAL_CLASSES {
        let (sender, exits) = tokio::sync::mpsc::unbounded_channel();
        let mut broker = Broker {
            class,
            generation: tree.generation.pci_fabric_generation,
            slots: Vec::new(),
        };
        for root in &tree.roots {
            for function in &root.functions {
                if function.vendor_id != 0x1af4 || !class.device_ids.contains(&function.device_id) {
                    continue;
                }
                if image.is_none() {
                    image = match servicekit::boot::read_module(context, OPTIONAL_IMAGE_URI) {
                        Ok(i) => Some(i),
                        Err(e) => {
                            log::warn!("optional driver image: {e:?}");
                            return;
                        }
                    }
                }
                let binding = driver_binding_for(class, function.device_id);
                let result: Result<(), String> = async {
                    let cap = open_bound_function(topology, root, function).await?;
                    let caps = crate::virtio_pci::discover_function_capabilities(&cap)
                        .await
                        .map_err(|e| format!("{e:?}"))?;
                    if caps.pci_device_id != function.device_id {
                        return Err("PCI identity changed".into());
                    }
                    let prepared = grant_pci_driver_with_bar_mask(
                        function,
                        &cap,
                        &binding,
                        image.as_ref().unwrap(),
                        caps.bar_mask(),
                    )
                    .await?;
                    if class.name == "console" {
                        match servicekit::resolve_resource_transferable(
                            context.service_directory_handle(),
                            crate::virtio_console::KERNEL_LOG_STREAM_URI,
                        ) {
                            Ok(klog) => {
                                if let Err(status) = servicekit::register_service(
                                    prepared.manager_directory.get(),
                                    crate::virtio_console::CONSOLE_KLOG_PRIVATE_URI,
                                    klog,
                                ) {
                                    log::warn!(
                                        "Virtio console private klog register failed: status={status}"
                                    );
                                }
                            }
                            Err(error) => {
                                log::warn!(
                                    "Virtio console resolve {} failed: {error:?}",
                                    crate::virtio_console::KERNEL_LOG_STREAM_URI
                                );
                            }
                        }
                        match servicekit::connect_until(
                            context.service_directory_handle(),
                            "naos://service/fs/vfs",
                            directory::PROTOCOL_UUID,
                            sys::PROTOCOL_RIGHT_INVOKE,
                            directory::PROTOCOL_REVISION,
                            directory::PROTOCOL_FEATURES,
                            Duration::from_secs(6),
                        )
                        .await
                        {
                            Ok(vfs) => {
                                // SAFETY: connect_until returned an owned Directory client endpoint.
                                let vfs_handle = unsafe { OwnedHandle::from_raw(vfs.into_raw()) };
                                if let Err(status) = servicekit::register_service(
                                    prepared.manager_directory.get(),
                                    crate::virtio_console::CONSOLE_VFS_PRIVATE_URI,
                                    vfs_handle,
                                ) {
                                    log::warn!(
                                        "Virtio console private vfs register failed: status={status}"
                                    );
                                }
                            }
                            Err(error) => {
                                log::warn!(
                                    "Virtio console connect naos://service/fs/vfs failed: {error:?}"
                                );
                            }
                        }
                    }
                    let StartedPciDriver {
                        address,
                        pid,
                        process,
                        manager_directory,
                    } = start_pci_driver(context, prepared).await?;
                    #[cfg(feature = "pci-msi-route-smoke")]
                    let kill_tx = {
                        let (tx, rx) = tokio::sync::oneshot::channel();
                        let exit_sender = sender.clone();
                        tokio::spawn(async move {
                            let outcome = tokio::select! {
                                outcome = wait_for_pci_driver_exit(address, &process) => outcome,
                                _ = rx => {
                                    let _ = servicekit::managed_boot::terminate(
                                        &process,
                                        true,
                                        tokio::time::Instant::now() + Duration::from_secs(2),
                                    )
                                    .await;
                                    wait_for_pci_driver_exit(address, &process).await
                                }
                            };
                            let _ = exit_sender.send(PciDriverExitEvent {
                                address,
                                pid,
                                factory_id: None,
                                outcome,
                            });
                        });
                        Some(tx)
                    };
                    #[cfg(not(feature = "pci-msi-route-smoke"))]
                    spawn_pci_driver_exit_monitor(address, pid, process, None, sender.clone());
                    connect(class, &manager_directory)
                        .await
                        .map_err(|_| "private endpoint unavailable".to_string())?;
                    broker.slots.push(Some(Slot {
                        address,
                        directory: manager_directory,
                        #[cfg(feature = "pci-msi-route-smoke")]
                        kill_tx,
                    }));
                    Ok(())
                }
                .await;
                if let Err(e) = result {
                    log::warn!(
                        "optional PCI driver class={} {}: {e}",
                        class.name,
                        function.address
                    );
                }
            }
        }
        drop(sender);
        if !broker.slots.is_empty() {
            active_brokers.push((broker, exits));
        }
    }

    if active_brokers.is_empty() {
        return;
    }

    let mut futures = Vec::with_capacity(active_brokers.len());
    for (broker, exits) in active_brokers {
        futures.push(Box::pin(run_class_broker(context, broker, exits)));
    }
    while !futures.is_empty() {
        let mut done = None;
        std::future::poll_fn(|cx| {
            for (index, fut) in futures.iter_mut().enumerate() {
                if fut.as_mut().poll(cx).is_ready() {
                    done = Some(index);
                    return std::task::Poll::Ready(());
                }
            }
            std::task::Poll::Pending
        })
        .await;
        if let Some(index) = done {
            futures.swap_remove(index);
        }
    }
}
