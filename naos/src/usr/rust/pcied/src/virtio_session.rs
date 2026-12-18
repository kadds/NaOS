//! One queue's ring leases, transport configuration and notification.
use crate::virtio_dma::{DmaDirection, DmaRegion};
use crate::virtio_transport::VirtioPciTransport;
use naos_idl::ProtocolClientEndpoint;
use servicekit::memory::MEMORY_PAGE_SIZE;
use virtio_drivers::queue::mapped::{MappedQueue, Queue, requirements};

pub struct DeviceQueue {
    pub ring: Box<dyn Queue>,
    _driver: DmaRegion,
    _device: DmaRegion,
    index: u16,
    notify_offset: u32,
}

impl DeviceQueue {
    pub async fn create(
        transport: &mut VirtioPciTransport,
        domain: &ProtocolClientEndpoint,
        index: u16,
        depth: u16,
        driver_iova: u64,
        device_iova: u64,
    ) -> Result<Self, String> {
        let (a, b) = requirements(depth).map_err(|e| format!("queue layout: {e:?}"))?;
        let mut driver = DmaRegion::create(
            domain,
            driver_iova,
            a.next_multiple_of(MEMORY_PAGE_SIZE),
            DmaDirection::DeviceReads,
        )
        .await
        .map_err(|e| format!("map driver ring: {e:?}"))?;
        let mut device = DmaRegion::create(
            domain,
            device_iova,
            b.next_multiple_of(MEMORY_PAGE_SIZE),
            DmaDirection::DeviceReadsAndWrites,
        )
        .await
        .map_err(|e| format!("map device ring: {e:?}"))?;
        fn construct<const N: usize>(
            index: u16,
            driver: &mut DmaRegion,
            device: &mut DmaRegion,
        ) -> Result<(Box<dyn Queue>, usize), String> {
            // SAFETY: create zeroed both mappings. They are moved into
            // private fields after the ring and outlive all ring access.
            let (ring, offset) = unsafe {
                MappedQueue::<N>::new(index, driver.as_mut_slice(), device.as_mut_slice())
            }
            .map_err(|e| format!("construct queue: {e:?}"))?;
            Ok((Box::new(ring), offset))
        }
        let build = match depth {
            4 => construct::<4>,
            8 => construct::<8>,
            16 => construct::<16>,
            32 => construct::<32>,
            64 => construct::<64>,
            128 => construct::<128>,
            256 => construct::<256>,
            _ => return Err("unsupported queue depth".into()),
        };
        let (ring, offset) = build(index, &mut driver, &mut device)?;
        transport
            .select_queue(index)
            .map_err(|e| format!("select queue: {e:?}"))?;
        let notify_offset = transport
            .configure_queue(
                depth,
                0,
                driver_iova,
                driver_iova + offset as u64,
                device_iova,
            )
            .map_err(|e| format!("configure queue: {e:?}"))?;
        Ok(Self {
            ring,
            _driver: driver,
            _device: device,
            index,
            notify_offset,
        })
    }

    pub fn kick(
        &self,
        transport: &mut VirtioPciTransport,
    ) -> Result<(), crate::virtio_transport::TransportError> {
        transport.notify_queue(self.index, self.notify_offset)
    }
}

use crate::virtio_pci;
use naos_idl::ResourceTransferBuilder;
use naos_idl::interrupt_source;
use naos_idl::pci_dma_domain;
use naos_idl::pci_dma_fault_source;
use naos_idl::pci_function;
use servicekit::sys;
const ERR_EALREADY: i64 = -114;

const VIRTIO_F_ACCESS_PLATFORM: u64 = 1 << 33;
const VIRTIO_F_ORDER_PLATFORM: u64 = 1 << 36;
const INTERRUPT_FLAG_PENDING: u32 = 1;
const INTERRUPT_FLAG_MASKED: u32 = 1 << 1;
const INTERRUPT_FLAG_UNCERTAIN: u32 = 1 << 2;

#[cfg(feature = "pci-virtio-block-fault-smoke")]
pub fn report_fault_smoke(level: log::Level, arguments: core::fmt::Arguments<'_>) {
    let message = alloc::format!("{arguments}");
    servicekit::tidy_log::log_stdout(level, format_args!("{message}"));
    let mut native_message = alloc::format!("{level}: {message}\n").into_bytes();
    native_message.push(0);
    // SAFETY: the message buffer is NUL-terminated and lives through the syscall.
    unsafe { naos_sys::_s_log(native_message.as_ptr()) };
}

pub enum CompletionWake {
    DmaFault(Result<servicekit::ReadyEvent, sys::Status>),
    Interrupt(Result<servicekit::ReadyEvent, sys::Status>),
    Timeout,
}

pub struct Session {
    pub transport: VirtioPciTransport,
    pub dma_domain: ProtocolClientEndpoint,
    _fault_source: ProtocolClientEndpoint,
    fault_readiness: servicekit::ReadinessSet,
    interrupt_source: Option<ProtocolClientEndpoint>,
    interrupt_readiness: servicekit::ReadinessSet,
    interrupt_lineage: crate::topology::GenerationLineage,
    pub pci_device_id: u16,
    pub features: u64,
    pub source_id: u64,
}

impl Session {
    pub async fn open(
        function: ProtocolClientEndpoint,
        ids: &[u16],
        optional: u64,
    ) -> Result<Self, String> {
        Self::open_matching(function, |id| ids.contains(&id).then_some(optional)).await
    }

    pub async fn open_matching(
        function: ProtocolClientEndpoint,
        optional_for_id: impl FnOnce(u16) -> Option<u64>,
    ) -> Result<Self, String> {
        let capabilities = virtio_pci::discover_function_capabilities(&function)
            .await
            .map_err(|error| format!("Virtio PCI capability discovery failed: {error:?}"))?;
        let Some(optional) = optional_for_id(capabilities.pci_device_id) else {
            return Err("VirtIO identity does not match driver".into());
        };
        let pci_device_id = capabilities.pci_device_id;
        let mut transport = VirtioPciTransport::open(function, capabilities)
            .await
            .map_err(|error| format!("Virtio PCI BAR open failed: {error:?}"))?;
        transport
            .reset()
            .await
            .map_err(|error| format!("Virtio device reset failed: {error:?}"))?;
        let identity = read_function_identity(transport.function()).await?;
        let interrupt_lineage = crate::topology::GenerationLineage::from(&identity);
        if interrupt_lineage.firmware_version.is_empty()
            || interrupt_lineage.aml_namespace_generation == 0
            || interrupt_lineage.platform_topology_generation == 0
            || interrupt_lineage.pci_fabric_generation == 0
        {
            return Err("Virtio PCI function has an incomplete generation lineage".into());
        }
        let interrupt_source = route_interrupt(transport.function()).await?;
        let mut interrupt_readiness = servicekit::ReadinessSet::new();
        interrupt_readiness
            .refresh(&[interrupt_source.get()])
            .map_err(|status| format!("register Virtio interrupt source: {status}"))?;
        let offered = transport
            .begin_initialization()
            .map_err(|error| format!("Virtio feature read failed: {error:?}"))?;
        if offered & VIRTIO_F_ACCESS_PLATFORM == 0 {
            return Err("Virtio device lacks ACCESS_PLATFORM for the isolated DMA domain".into());
        }

        let accepted = crate::virtio_transport::REQUIRED_FEATURES
            | (offered & (VIRTIO_F_ORDER_PLATFORM | optional));
        transport
            .accept_features(offered, accepted)
            .map_err(|e| format!("negotiate features: {e:?}"))?;
        let source_id = naos_idl::object_id(transport.function().get())
            .map_err(|e| format!("identify function: {e:?}"))?;
        if source_id == 0 {
            return Err("zero PCI object identity".into());
        }
        let (dma_domain, fault_source) = create_dma_domain(transport.function()).await?;
        let mut fault_readiness = servicekit::ReadinessSet::new();
        fault_readiness
            .refresh(&[fault_source.get()])
            .map_err(|status| format!("register Virtio DMA fault source: {status}"))?;
        Ok(Self {
            transport,
            dma_domain,
            _fault_source: fault_source,
            fault_readiness,
            interrupt_source: Some(interrupt_source),
            interrupt_readiness,
            interrupt_lineage,
            pci_device_id,
            features: accepted,
            source_id,
        })
    }

    pub async fn enable(&mut self) -> Result<(), String> {
        bind_interrupt_source(self.interrupt_source.as_ref().ok_or("IRQ already closed")?).await?;
        set_bus_master(&self.dma_domain, true).await?;
        if self.transport.finish_initialization().is_err() || !self.transport.running() {
            let _ = set_bus_master(&self.dma_domain, false).await;
            let _ = self.transport.reset().await;
            return Err("Virtio device rejected DRIVER_OK".into());
        }

        Ok(())
    }

    // Safe to race with request admission. Only the selected event is
    // consumed, and its take/ack RPC must run to completion.
    pub async fn wait(&mut self) -> CompletionWake {
        tokio::select! {
            biased;
            event=self.fault_readiness.wait(None)=>CompletionWake::DmaFault(event),
            event=self.interrupt_readiness.wait(None)=>CompletionWake::Interrupt(event),
        }
    }

    pub async fn acknowledge(&mut self, event: CompletionWake) -> Result<(), String> {
        match event {
            CompletionWake::DmaFault(Ok(event)) => {
                self.fault_readiness.clear(event.index);
                if self.consume_dma_fault_event(event).await? {
                    return Err("terminal DMA fault".into());
                }
            }
            CompletionWake::Interrupt(Ok(event)) => {
                self.interrupt_readiness.clear(event.index);
                self.consume_interrupt_event(event).await?;
            }
            CompletionWake::Interrupt(Err(status)) | CompletionWake::DmaFault(Err(status)) => {
                return Err(format!("Virtio readiness error: {status}"));
            }
            CompletionWake::Timeout => return Err("Virtio timeout".into()),
        }
        if !self.transport.running() {
            return Err("Virtio device requires reset".into());
        }
        Ok(())
    }
    async fn consume_dma_fault_event(&self, event: servicekit::ReadyEvent) -> Result<bool, String> {
        if event.error || event.read_closed || event.write_closed {
            return Err(format!(
                "fault source closed or failed (read_closed={} write_closed={} error={})",
                event.read_closed, event.write_closed, event.error
            ));
        }
        if !event.readable {
            return Ok(false);
        }

        let request = pci_dma_fault_source::take_request { limit: 16 };
        let mut request_wire = [0_u8; pci_dma_fault_source::TAKE_REQUEST_HEADER_BYTES];
        let mut invocation = pci_dma_fault_source::submit_take(
            &self._fault_source,
            &request,
            ResourceTransferBuilder::new(),
            &mut request_wire,
            0,
        )
        .map_err(|error| format!("submit PciDmaFaultSource.take: {error:?}"))?;
        wait_for_call(invocation.get(), "PciDmaFaultSource.take").await?;
        let mut response_wire = [0_u8; pci_dma_fault_source::TAKE_RESPONSE_HEADER_BYTES + 16 * 12];
        let batch = pci_dma_fault_source::take_take(&mut invocation, &mut response_wire)
            .map_err(|error| format!("take PciDmaFaultSource response: {error:?}"))?;
        if !crate::topology::dma_fault_batch_matches_lineage(&batch, &self.interrupt_lineage) {
            return Err("PciDmaFaultSource returned a stale or foreign generation batch".into());
        }
        if batch.count as usize != batch.records.len() || batch.unit_overflow > 1 {
            return Err("PciDmaFaultSource returned an inconsistent batch".into());
        }
        let faulted = batch.count != 0 || batch.dropped_records != 0 || batch.unit_overflow != 0;
        if faulted {
            for record in &batch.records {
                #[cfg(feature = "pci-virtio-block-fault-smoke")]
                report_fault_smoke(
                    log::Level::Error,
                    format_args!(
                        "Virtio DMA fault iova={:#x} requester={:#x} reason={} direction={}",
                        record.iova, record.requester_id, record.reason, record.direction
                    ),
                );
                #[cfg(not(feature = "pci-virtio-block-fault-smoke"))]
                log::error!(
                    "Virtio DMA fault iova={:#x} requester={:#x} reason={} direction={}",
                    record.iova,
                    record.requester_id,
                    record.reason,
                    record.direction
                );
            }
            #[cfg(feature = "pci-virtio-block-fault-smoke")]
            report_fault_smoke(
                log::Level::Error,
                format_args!(
                    "Virtio DMA fault batch sequence={} count={} dropped={} unit_overflow={}",
                    batch.sequence, batch.count, batch.dropped_records, batch.unit_overflow
                ),
            );
            #[cfg(not(feature = "pci-virtio-block-fault-smoke"))]
            log::error!(
                "Virtio DMA fault batch sequence={} count={} dropped={} unit_overflow={}",
                batch.sequence,
                batch.count,
                batch.dropped_records,
                batch.unit_overflow
            );
        }
        Ok(faulted)
    }

    async fn consume_interrupt_event(
        &self,
        readiness: servicekit::ReadyEvent,
    ) -> Result<(), String> {
        let interrupt_source = self
            .interrupt_source
            .as_ref()
            .ok_or_else(|| "Virtio interrupt route is already closed".to_string())?;
        if readiness.error || readiness.read_closed || readiness.write_closed {
            return Err(format!(
                "interrupt source closed or failed (read_closed={} write_closed={} error={})",
                readiness.read_closed, readiness.write_closed, readiness.error
            ));
        }
        if !readiness.readable {
            return Ok(());
        }

        loop {
            let mut request_wire = [];
            let mut invocation = interrupt_source::submit_wait(
                interrupt_source,
                &interrupt_source::wait_request {},
                ResourceTransferBuilder::new(),
                &mut request_wire,
                0,
            )
            .map_err(|error| format!("submit InterruptSource.wait: {error:?}"))?;
            wait_for_call(invocation.get(), "InterruptSource.wait").await?;
            let mut response_wire = [0_u8; interrupt_source::WAIT_RESPONSE_HEADER_BYTES + 32];
            let response = interrupt_source::take_wait(&mut invocation, &mut response_wire)
                .map_err(|error| format!("take InterruptSource.wait: {error:?}"))?;
            if !crate::topology::interrupt_event_matches_lineage(
                &response.event,
                response.firmware_version,
                &self.interrupt_lineage,
            ) {
                return Err("InterruptSource.wait returned a stale event lineage".into());
            }
            if response.event.flags & (INTERRUPT_FLAG_MASKED | INTERRUPT_FLAG_UNCERTAIN) != 0 {
                return Err(format!(
                    "Virtio interrupt route is masked or uncertain: flags={:#x}",
                    response.event.flags
                ));
            }
            if response.event.flags & INTERRUPT_FLAG_PENDING == 0 {
                return Ok(());
            }

            let request = interrupt_source::ack_request {
                sequence: response.event.sequence,
            };
            let mut request_wire = [0_u8; interrupt_source::ACK_REQUEST_HEADER_BYTES];
            let mut invocation = interrupt_source::submit_ack(
                interrupt_source,
                &request,
                ResourceTransferBuilder::new(),
                &mut request_wire,
                0,
            )
            .map_err(|error| format!("submit InterruptSource.ack: {error:?}"))?;
            wait_for_call(invocation.get(), "InterruptSource.ack").await?;
            let mut response_wire = [0_u8; interrupt_source::ACK_RESPONSE_HEADER_BYTES + 32];
            let ack = match interrupt_source::take_ack(&mut invocation, &mut response_wire) {
                Ok(ack) => ack,
                Err(naos_idl::CallError::Outcome {
                    execution: 0,
                    reason: 0,
                    protocol_error: ERR_EALREADY,
                }) => {
                    // A second MSI can advance the coalesced event sequence
                    // between wait and ack. The kernel keeps that newer event
                    // pending, so fetch its sequence and acknowledge it rather
                    // than taking the device offline for this normal race.
                    continue;
                }
                Err(error) => return Err(format!("take InterruptSource.ack: {error:?}")),
            };
            if !crate::topology::interrupt_event_matches_lineage(
                &ack.event,
                ack.firmware_version,
                &self.interrupt_lineage,
            ) || ack.event.sequence < response.event.sequence
                || ack.event.flags & (INTERRUPT_FLAG_MASKED | INTERRUPT_FLAG_UNCERTAIN) != 0
            {
                return Err(format!(
                    "InterruptSource.ack returned an invalid event: sequence={} flags={:#x}",
                    ack.event.sequence, ack.event.flags
                ));
            }
            return Ok(());
        }
    }

    pub async fn take_dma_faults_if_ready(&mut self) -> Result<bool, String> {
        // Only race the readiness wait. Once the event is consumed the take
        // RPC must run to completion, even if it yields to the reactor.
        let event = tokio::select! {
            biased;
            event=self.fault_readiness.wait(None)=>event,
            _ = tokio::task::yield_now() => return Ok(false),
        }
        .map_err(|status| format!("fault readiness returned status {status}"))?;
        self.fault_readiness.clear(event.index);
        self.consume_dma_fault_event(event).await
    }

    pub async fn stop(&mut self) {
        self.transport.set_failed();
        if let Err(error) = set_bus_master(&self.dma_domain, false).await {
            log::error!("Virtio failure path could not disable bus mastering: {error}");
        }
        if let Err(error) = self.transport.reset().await {
            log::error!("Virtio failure path could not reset the device: {error:?}");
        }
        self.transport.set_failed();
        if let Err(status) = self.interrupt_readiness.refresh(&[]) {
            log::error!("Virtio failure path could not deregister MSI-X readiness: {status}");
        }
        drop(self.interrupt_source.take());
        #[cfg(feature = "pci-virtio-block-fault-smoke")]
        report_fault_smoke(
            log::Level::Info,
            format_args!("Virtio failure path dropped its MSI-X route capability"),
        );
        #[cfg(not(feature = "pci-virtio-block-fault-smoke"))]
        log::info!("Virtio failure path dropped its MSI-X route capability");
    }
}

async fn read_function_identity(
    endpoint: &ProtocolClientEndpoint,
) -> Result<crate::topology::PciFunctionIdentitySnapshot, String> {
    let mut request_wire = [];
    let mut invocation = pci_function::submit_get_identity(
        endpoint,
        &pci_function::get_identity_request {},
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(|error| format!("submit PciFunction.get_identity: {error:?}"))?;
    wait_for_call(invocation.get(), "PciFunction.get_identity").await?;
    let mut response_wire = [0_u8; pci_function::GET_IDENTITY_RESPONSE_HEADER_BYTES + 32];
    pci_function::take_get_identity(&mut invocation, &mut response_wire)
        .map(|response| crate::topology::PciFunctionIdentitySnapshot {
            firmware_version: response.firmware_version.to_owned(),
            value: response.value,
        })
        .map_err(|error| format!("take PciFunction.get_identity: {error:?}"))
}

async fn route_interrupt(
    endpoint: &ProtocolClientEndpoint,
) -> Result<ProtocolClientEndpoint, String> {
    let mut request_wire = [];
    let mut invocation = pci_function::submit_route_interrupt(
        endpoint,
        &pci_function::route_interrupt_request {},
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(|error| format!("submit PciFunction.route_interrupt: {error:?}"))?;
    wait_for_call(invocation.get(), "PciFunction.route_interrupt").await?;
    let mut response_wire = [0_u8; pci_function::ROUTE_INTERRUPT_RESPONSE_HEADER_BYTES];
    let (response, mut resources) =
        pci_function::take_route_interrupt(&mut invocation, &mut response_wire)
            .map_err(|error| format!("take PciFunction.route_interrupt: {error:?}"))?;
    let source = resources
        .take(response.source)
        .ok_or_else(|| "PciFunction.route_interrupt omitted InterruptSource".to_string())?;
    // SAFETY: NaoIDL validated the kernel-transferred resource's protocol
    // scope and move disposition before returning the owned handle.
    Ok(unsafe { ProtocolClientEndpoint::from_raw(source.into_raw()) })
}

async fn bind_interrupt_source(endpoint: &ProtocolClientEndpoint) -> Result<(), String> {
    let mut request_wire = [];
    let mut invocation = interrupt_source::submit_bind(
        endpoint,
        &interrupt_source::bind_request {},
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(|error| format!("submit InterruptSource.bind: {error:?}"))?;
    wait_for_call(invocation.get(), "InterruptSource.bind").await?;
    let mut response_wire = [];
    interrupt_source::take_bind(&mut invocation, &mut response_wire)
        .map_err(|error| format!("take InterruptSource.bind: {error:?}"))?;
    Ok(())
}

async fn create_dma_domain(
    function: &ProtocolClientEndpoint,
) -> Result<(ProtocolClientEndpoint, ProtocolClientEndpoint), String> {
    let request = pci_function::create_dma_domain_request {};
    let mut request_wire = [];
    let mut invocation = pci_function::submit_create_dma_domain(
        function,
        &request,
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(|error| format!("create Virtio PciDmaDomain request: {error:?}"))?;
    wait_for_call(invocation.get(), "create Virtio PciDmaDomain").await?;
    let mut response_wire = [0_u8; pci_function::CREATE_DMA_DOMAIN_RESPONSE_HEADER_BYTES];
    let (response, mut resources) =
        pci_function::take_create_dma_domain(&mut invocation, &mut response_wire)
            .map_err(|error| format!("take Virtio PciDmaDomain response: {error:?}"))?;
    let domain = resources
        .take(response.domain)
        .ok_or_else(|| "PciFunction omitted the DMA domain".to_string())?;
    let faults = resources
        .take(response.faults)
        .ok_or_else(|| "PciFunction omitted the DMA fault source".to_string())?;
    // SAFETY: NaoIDL validated both kernel-transferred handles against their
    // declared protocol scopes before returning the owned resources.
    Ok((
        unsafe { ProtocolClientEndpoint::from_raw(domain.into_raw()) },
        unsafe { ProtocolClientEndpoint::from_raw(faults.into_raw()) },
    ))
}

async fn set_bus_master(domain: &ProtocolClientEndpoint, enabled: bool) -> Result<(), String> {
    let request = pci_dma_domain::set_bus_master_request {
        enabled: u8::from(enabled),
    };
    let mut request_wire = [0_u8; pci_dma_domain::SET_BUS_MASTER_REQUEST_HEADER_BYTES];
    let mut invocation = pci_dma_domain::submit_set_bus_master(
        domain,
        &request,
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(|error| format!("set Virtio bus-master request: {error:?}"))?;
    wait_for_call(invocation.get(), "set Virtio bus master").await?;
    let mut response_wire = [0_u8; pci_dma_domain::SET_BUS_MASTER_RESPONSE_HEADER_BYTES];
    pci_dma_domain::take_set_bus_master(&mut invocation, &mut response_wire)
        .map_err(|error| format!("take Virtio bus-master response: {error:?}"))?;
    Ok(())
}

async fn wait_for_call(handle: sys::Handle, operation: &str) -> Result<(), String> {
    let ready = servicekit::wait_ready_async(&[handle], None)
        .await
        .map_err(|status| format!("{operation} readiness failed: {status}"))?;
    if !ready.readable {
        return Err(format!("{operation} completed without a readable result"));
    }
    Ok(())
}
