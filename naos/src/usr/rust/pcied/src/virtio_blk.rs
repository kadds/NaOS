//! Single-queue modern Virtio block driver and its BlockDevice provider.

use crate::virtio_dma::{DmaDirection, DmaRegion, DmaRegionError};
use crate::virtio_session::DeviceQueue;
#[cfg(feature = "pci-virtio-block-fault-smoke")]
use crate::virtio_session::report_fault_smoke;
use crate::virtio_session::{CompletionWake, Session};
use crate::virtio_transport::{TransportError, VirtioPciTransport};
use naos_idl::block_device as device_idl;
use naos_idl::block_device_factory as factory_idl;
use naos_idl::transport::{RpcMethodReply, RpcOutcome};
use naos_idl::{ProtocolClientEndpoint, ResourceSlot};
use servicekit::memory::MEMORY_PAGE_SIZE;
use servicekit::server::{EndpointResource, Request, ServeHandler, Server, ServerError};
use servicekit::session_region::{RegionError, RegisteredRegionTable};
use servicekit::{Context, sys};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use std::time::Instant;
use std::vec::Vec;
use virtio_drivers::{Error as QueueError, device::blk::Operation};

const FACTORY_URI: &str = "naos://service/pci/block-device-factory";
const BLOCK_BYTES: u64 = 512;
const MAX_TRANSFER_BLOCKS: u64 = 128;
const MAX_TRANSFER_BYTES: usize = (BLOCK_BYTES * MAX_TRANSFER_BLOCKS) as usize;
const PARALLEL_READ_REQUESTS: usize = 16;
// Sixteen small directory/FAT ranges fit in this window. Eight max-sized
// transfers keep the region below the PCI DMA domain's 240-page mapping cap.
const READ_DATA_BYTES: usize = MAX_TRANSFER_BYTES * 8;
const MAX_IN_FLIGHT: u64 = 1;
const MAX_BLOCK_LEASES: usize = 256;

const ERR_ENOENT: i64 = -2;
const ERR_EIO: i64 = -5;
const ERR_ENOMEM: i64 = -12;
const ERR_EACCES: i64 = -13;
const ERR_ENODEV: i64 = -19;
const ERR_EINVAL: i64 = -22;
const ERR_EBUSY: i64 = -16;
const ERR_EOVERFLOW: i64 = -75;
const ERR_EOPNOTSUPP: i64 = -95;
const BLOCK_FEATURE_READ_ONLY: u64 = 1;
const BLOCK_FEATURE_FLUSH: u64 = 1 << 1;
const BLOCK_FEATURE_FUA: u64 = 1 << 2;
const BLOCK_RIGHT_INSPECT: u64 = 1 << 13;
const BLOCK_RIGHT_READ: u64 = 1 << 14;
const BLOCK_RIGHT_WRITE: u64 = 1 << 15;
const BLOCK_RIGHT_FLUSH: u64 = 1 << 16;
const ACQUIRE_READ_ONLY: u64 = 1;
const WRITE_FLAG_FUA: u64 = 1;

const VIRTIO_BLK_F_RO: u64 = 1 << 5;
const VIRTIO_BLK_F_FLUSH: u64 = 1 << 9;

const QUEUE_SIZE_LIMIT: u16 = 256;
const QUEUE_DESC_IOVA: u64 = 0x1000_0000;
const QUEUE_USED_IOVA: u64 = 0x1000_2000;
const REQUEST_HEADER_IOVA: u64 = 0x1000_3000;
const REQUEST_STATUS_IOVA: u64 = 0x1000_4000;
const READ_DATA_IOVA: u64 = 0x1000_5000;
const WRITE_DATA_IOVA: u64 = READ_DATA_IOVA + READ_DATA_BYTES as u64;
#[cfg(feature = "pci-virtio-block-fault-smoke")]
const FAULT_TEST_IOVA: u64 = 0x2000_0000;
#[cfg(feature = "pci-virtio-block-fault-smoke")]
const FAULT_TEST_DISK_SECTORS: u64 = 65_536;
#[cfg(feature = "pci-virtio-block-fault-smoke")]
const FAULT_TEST_WRITE_LBA: u64 = 8;
const DMA_PAGE_BYTES: usize = MEMORY_PAGE_SIZE;
const COMPLETION_TIMEOUT: Duration = Duration::from_secs(10);
struct DriverState {
    block: VirtioBlock,
    leases: Vec<BlockLease>,
    regions: HashMap<u64, RegisteredRegionTable>,
    next_device_id: u64,
}

fn map_registered_error(err: RegionError) -> i64 {
    match err {
        RegionError::InvalidArgument | RegionError::Memory(_) => ERR_EINVAL,
        RegionError::AccessDenied => ERR_EACCES,
        RegionError::NotFound => ERR_ENOENT,
        RegionError::QuotaExceeded => ERR_ENOMEM,
    }
}

#[derive(Default)]
struct BlockMetrics {
    read_ops: AtomicU64,
    read_bytes: AtomicU64,
    read_time_ns: AtomicU64,
    write_ops: AtomicU64,
    write_bytes: AtomicU64,
    write_time_ns: AtomicU64,
    discard_ops: AtomicU64,
    discard_bytes: AtomicU64,
    discard_time_ns: AtomicU64,
    flush_ops: AtomicU64,
    flush_time_ns: AtomicU64,
    errors: AtomicU64,
    inflight_requests: AtomicU64,
    busy_time_ns: AtomicU64,
}

#[derive(Clone, Copy)]
enum BlockOperation {
    Read,
    Write,
    Discard,
    Flush,
}

impl BlockMetrics {
    fn begin(&self, operation: BlockOperation) {
        match operation {
            BlockOperation::Read => &self.read_ops,
            BlockOperation::Write => &self.write_ops,
            BlockOperation::Discard => &self.discard_ops,
            BlockOperation::Flush => &self.flush_ops,
        }
        .fetch_add(1, Ordering::Relaxed);
        self.inflight_requests.fetch_add(1, Ordering::Relaxed);
    }

    fn finish(&self, operation: BlockOperation, bytes: u64, elapsed_ns: u64, succeeded: bool) {
        if !succeeded {
            self.errors.fetch_add(1, Ordering::Relaxed);
        } else {
            let byte_counter = match operation {
                BlockOperation::Read => Some(&self.read_bytes),
                BlockOperation::Write => Some(&self.write_bytes),
                BlockOperation::Discard => Some(&self.discard_bytes),
                BlockOperation::Flush => None,
            };
            if let Some(counter) = byte_counter {
                counter.fetch_add(bytes, Ordering::Relaxed);
            }
        }
        let time_counter = match operation {
            BlockOperation::Read => &self.read_time_ns,
            BlockOperation::Write => &self.write_time_ns,
            BlockOperation::Discard => &self.discard_time_ns,
            BlockOperation::Flush => &self.flush_time_ns,
        };
        time_counter.fetch_add(elapsed_ns, Ordering::Relaxed);
        self.busy_time_ns.fetch_add(elapsed_ns, Ordering::Relaxed);
        self.inflight_requests.fetch_sub(1, Ordering::Relaxed);
    }

    fn snapshot(&self, media_generation: u64) -> device_idl::BlockDeviceMetrics {
        let inflight = self.inflight_requests.load(Ordering::Relaxed);
        device_idl::BlockDeviceMetrics {
            media_generation,
            read_ops: self.read_ops.load(Ordering::Relaxed),
            read_bytes: self.read_bytes.load(Ordering::Relaxed),
            read_time_ns: self.read_time_ns.load(Ordering::Relaxed),
            write_ops: self.write_ops.load(Ordering::Relaxed),
            write_bytes: self.write_bytes.load(Ordering::Relaxed),
            write_time_ns: self.write_time_ns.load(Ordering::Relaxed),
            discard_ops: self.discard_ops.load(Ordering::Relaxed),
            discard_bytes: self.discard_bytes.load(Ordering::Relaxed),
            discard_time_ns: self.discard_time_ns.load(Ordering::Relaxed),
            flush_ops: self.flush_ops.load(Ordering::Relaxed),
            flush_time_ns: self.flush_time_ns.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
            inflight_requests: inflight,
            queue_depth: inflight,
            busy_time_ns: self.busy_time_ns.load(Ordering::Relaxed),
        }
    }
}

#[derive(Clone, Copy)]
struct BlockLease {
    resource_id: u64,
    device_id: u64,
    start_lba: u64,
    block_count: u64,
    read_only: bool,
}

struct VirtioBlock {
    session: Session,
    queue: DeviceQueue,
    request_header: DmaRegion,
    request_status: DmaRegion,
    read_data: DmaRegion,
    write_data: DmaRegion,
    capacity_sectors: u64,
    medium_id: u64,
    read_only: bool,
    flush_supported: bool,
    offline: bool,
    metrics: BlockMetrics,
    #[cfg(feature = "pci-virtio-block-fault-smoke")]
    fault_injection_pending: bool,
}

impl VirtioBlock {
    async fn initialize(function: ProtocolClientEndpoint) -> Result<Self, String> {
        let mut session = Session::open(
            function,
            &[0x1001, 0x1042],
            VIRTIO_BLK_F_RO | VIRTIO_BLK_F_FLUSH,
        )
        .await?;
        let accepted = session.features;
        let capacity_sectors = read_capacity(&session.transport)?;
        if capacity_sectors == 0 {
            return Err("Virtio block device reported zero capacity".into());
        }
        let read_only = accepted & VIRTIO_BLK_F_RO != 0;
        let flush_supported = accepted & VIRTIO_BLK_F_FLUSH != 0;

        let requested_queue_size = selected_queue_size(&mut session.transport)?;
        let request_header = DmaRegion::create(
            &session.dma_domain,
            REQUEST_HEADER_IOVA,
            DMA_PAGE_BYTES,
            DmaDirection::DeviceReads,
        )
        .await
        .map_err(|error| format_dma_error("map request header", error))?;
        let request_status = DmaRegion::create(
            &session.dma_domain,
            REQUEST_STATUS_IOVA,
            DMA_PAGE_BYTES,
            DmaDirection::DeviceWrites,
        )
        .await
        .map_err(|error| format_dma_error("map request status", error))?;
        let read_data = DmaRegion::create(
            &session.dma_domain,
            READ_DATA_IOVA,
            READ_DATA_BYTES,
            DmaDirection::DeviceWrites,
        )
        .await
        .map_err(|error| format_dma_error("map read data", error))?;
        let write_data = DmaRegion::create(
            &session.dma_domain,
            WRITE_DATA_IOVA,
            MAX_TRANSFER_BYTES,
            DmaDirection::DeviceReads,
        )
        .await
        .map_err(|error| format_dma_error("map write data", error))?;

        let queue = DeviceQueue::create(
            &mut session.transport,
            &session.dma_domain,
            0,
            requested_queue_size,
            QUEUE_DESC_IOVA,
            QUEUE_USED_IOVA,
        )
        .await?;
        session.enable().await?;
        let medium_id = session.source_id;
        log::info!(
            "Virtio block online capacity_sectors={} read_only={} flush={} queue_size={} max_transfer_blocks={} read_batch_max_requests={} dma=isolated interrupt=msix",
            capacity_sectors,
            read_only,
            flush_supported,
            requested_queue_size,
            MAX_TRANSFER_BLOCKS,
            core::cmp::min(
                PARALLEL_READ_REQUESTS,
                usize::from(requested_queue_size) / 3
            )
        );

        Ok(Self {
            session,
            queue,
            request_header,
            request_status,
            read_data,
            write_data,
            capacity_sectors,
            medium_id,
            read_only,
            flush_supported,
            offline: false,
            metrics: BlockMetrics::default(),
            #[cfg(feature = "pci-virtio-block-fault-smoke")]
            fault_injection_pending: capacity_sectors == FAULT_TEST_DISK_SECTORS,
        })
    }

    fn features(&self) -> u64 {
        (if self.read_only {
            BLOCK_FEATURE_READ_ONLY
        } else {
            0
        }) | if self.flush_supported {
            BLOCK_FEATURE_FLUSH | BLOCK_FEATURE_FUA
        } else {
            0
        }
    }

    fn medium_info(&self) -> factory_idl::BlockMediumInfo {
        factory_idl::BlockMediumInfo {
            medium_id: self.medium_id,
            media_generation: 1,
            logical_block_bytes: BLOCK_BYTES,
            physical_block_bytes: BLOCK_BYTES,
            total_block_count: self.capacity_sectors,
            max_transfer_blocks: MAX_TRANSFER_BLOCKS,
            max_transfer_bytes: MAX_TRANSFER_BYTES as u64,
            max_in_flight: MAX_IN_FLIGHT,
            features: self.features(),
        }
    }

    fn block_info(&self, lease: BlockLease) -> device_idl::BlockInfo {
        let info = self.medium_info();
        device_idl::BlockInfo {
            device_id: lease.device_id,
            media_generation: info.media_generation,
            logical_block_bytes: info.logical_block_bytes,
            physical_block_bytes: info.physical_block_bytes,
            block_count: lease.block_count,
            max_transfer_blocks: info.max_transfer_blocks,
            max_transfer_bytes: info.max_transfer_bytes,
            max_in_flight: info.max_in_flight,
            features: info.features
                | if lease.read_only {
                    BLOCK_FEATURE_READ_ONLY
                } else {
                    0
                },
            medium_id: info.medium_id,
        }
    }

    async fn transfer(
        &mut self,
        request_type: Operation,
        sector: u64,
        data_bytes: usize,
    ) -> Result<(), i64> {
        if self.offline {
            return Err(ERR_ENODEV);
        }
        if data_bytes > MAX_TRANSFER_BYTES || data_bytes % BLOCK_BYTES as usize != 0 {
            return Err(ERR_EINVAL);
        }

        if request_type != Operation::Flush && data_bytes == 0 {
            return Err(ERR_EINVAL);
        }
        let device_writes = request_type == Operation::Read;
        #[cfg(feature = "pci-virtio-block-fault-smoke")]
        let data_iova = if self.fault_injection_pending
            && request_type == Operation::Write
            && sector == FAULT_TEST_WRITE_LBA
        {
            self.fault_injection_pending = false;
            report_fault_smoke(
                log::Level::Info,
                format_args!("Virtio test injected unmapped DMA IOVA={FAULT_TEST_IOVA:#x}"),
            );
            FAULT_TEST_IOVA
        } else if device_writes {
            READ_DATA_IOVA
        } else {
            WRITE_DATA_IOVA
        };
        #[cfg(not(feature = "pci-virtio-block-fault-smoke"))]
        let data_iova = if device_writes {
            READ_DATA_IOVA
        } else {
            WRITE_DATA_IOVA
        };

        self.submit_batch(request_type, data_iova, &[(sector, data_bytes, 0)])
            .await
    }

    /// Split one large read into independent VirtIO requests and publish them
    /// together. This keeps the BlockDevice protocol and MemoryObject data
    /// plane unchanged while allowing a small device queue to service reads
    /// concurrently. A queue needs three descriptors per request (header,
    /// data, status); smaller queues use the ordinary single-request path.
    async fn transfer_read_parallel(&mut self, sector: u64, data_bytes: usize) -> Result<(), i64> {
        if self.offline {
            return Err(ERR_ENODEV);
        }
        if data_bytes > MAX_TRANSFER_BYTES || data_bytes % BLOCK_BYTES as usize != 0 {
            return Err(ERR_EINVAL);
        }

        let total_blocks = data_bytes / BLOCK_BYTES as usize;
        let request_count = core::cmp::min(
            PARALLEL_READ_REQUESTS,
            core::cmp::min(total_blocks, self.queue.ring.available() / 3),
        );
        if request_count < 2 {
            return self.transfer(Operation::Read, sector, data_bytes).await;
        }

        let mut ranges = [(0_u64, 0_usize, 0_usize); PARALLEL_READ_REQUESTS];
        let blocks_per_request = total_blocks / request_count;
        let extra_blocks = total_blocks % request_count;
        let mut next_sector = sector;
        let mut data_offset = 0usize;
        for slot in 0..request_count {
            let blocks = blocks_per_request + usize::from(slot < extra_blocks);
            let bytes = blocks * BLOCK_BYTES as usize;
            ranges[slot] = (next_sector, bytes, data_offset);
            next_sector = next_sector.checked_add(blocks as u64).ok_or(ERR_EIO)?;
            data_offset = data_offset.checked_add(bytes).ok_or(ERR_EIO)?;
        }
        if data_offset != data_bytes {
            return Err(ERR_EIO);
        }
        self.transfer_read_ranges(&ranges[..request_count], data_bytes)
            .await
    }

    /// Publish independent LBA ranges in one queue notification. Each range
    /// writes into its own span of the shared DMA read buffer.
    async fn transfer_read_ranges(
        &mut self,
        ranges: &[(u64, usize, usize)],
        data_limit: usize,
    ) -> Result<(), i64> {
        if self.offline {
            return Err(ERR_ENODEV);
        }
        if ranges.is_empty()
            || ranges.len() > PARALLEL_READ_REQUESTS
            || ranges.len() * 3 > self.queue.ring.available()
        {
            return Err(ERR_EINVAL);
        }

        let mut spans = [(0_usize, 0_usize); PARALLEL_READ_REQUESTS];
        for (slot, &(_, bytes, data_offset)) in ranges.iter().enumerate() {
            let data_end = data_offset.checked_add(bytes).ok_or(ERR_EINVAL)?;
            if bytes == 0
                || bytes > MAX_TRANSFER_BYTES
                || bytes % BLOCK_BYTES as usize != 0
                || data_offset % BLOCK_BYTES as usize != 0
                || data_end > data_limit
                || data_end > READ_DATA_BYTES
            {
                return Err(ERR_EINVAL);
            }
            if spans[..slot]
                .iter()
                .any(|&(start, end)| data_offset < end && start < data_end)
            {
                return Err(ERR_EINVAL);
            }
            spans[slot] = (data_offset, data_end);
        }
        self.submit_batch(Operation::Read, READ_DATA_IOVA, ranges)
            .await
    }

    async fn submit_batch(
        &mut self,
        operation: Operation,
        data_iova: u64,
        ranges: &[(u64, usize, usize)],
    ) -> Result<(), i64> {
        let request_count = ranges.len();
        let mut tokens = [0u16; PARALLEL_READ_REQUESTS];
        if self.queue.ring.available()
            < request_count * if operation == Operation::Flush { 2 } else { 3 }
        {
            return Err(ERR_EBUSY);
        }
        // Finish every CPU access to header/status pages before publishing.
        for (slot, &(sector, _, _)) in ranges.iter().enumerate() {
            operation
                .encode(
                    sector,
                    &mut self.request_header.as_mut_slice()[slot * 16..][..16],
                )
                .map_err(queue_error)?;
            self.request_status.as_mut_slice()[slot] = u8::MAX;
        }
        // The service dispatches a single RPC and drains it even if the
        // client closes. If the task itself is dropped at an await, never
        // admit another request against potentially device-owned buffers.
        self.offline = true;
        for (slot, &(_, bytes, offset)) in ranges.iter().enumerate() {
            // SAFETY: one exclusive RPC owns the batch until all tokens
            // complete or the domain is stopped. Spans were checked above.
            let result = unsafe {
                operation.submit(
                    self.queue.ring.as_mut(),
                    REQUEST_HEADER_IOVA + slot as u64 * 16,
                    data_iova + offset as u64,
                    bytes as u32,
                    REQUEST_STATUS_IOVA + slot as u64,
                )
            };
            match result {
                Ok(head) => tokens[slot] = head,
                Err(error) => {
                    self.stop_after_queue_error().await;
                    return Err(queue_error(error));
                }
            }
        }
        if self.queue.kick(&mut self.session.transport).is_err() {
            self.stop_after_queue_error().await;
            return Err(ERR_EIO);
        }

        let deadline = tokio::time::Instant::now() + COMPLETION_TIMEOUT;

        let mut failure = None;
        let mut remaining = request_count;
        // With an intentionally unmapped IOVA a used entry is not proof
        // of successful DMA. The IOMMU and device deliver separate IRQs.
        #[cfg(feature = "pci-virtio-block-fault-smoke")]
        let injected = data_iova == FAULT_TEST_IOVA;
        #[cfg(not(feature = "pci-virtio-block-fault-smoke"))]
        let injected = false;
        while remaining != 0 || injected {
            if !self.session.transport.running() {
                self.stop_after_queue_error().await;
                return Err(ERR_EIO);
            }
            let result = self.queue.ring.complete(&mut |head, written| {
                let Some(slot) = tokens[..request_count]
                    .iter()
                    .position(|&token| token == head)
                else {
                    return false;
                };
                let Ok(status) = self.request_status.read_volatile_u8(slot) else {
                    return false;
                };
                match operation.decode(ranges[slot].1 as u32, written, status) {
                    Ok(()) => true,
                    Err(QueueError::IoError) => {
                        failure = Some(ERR_EIO);
                        true
                    }
                    Err(QueueError::Unsupported) => {
                        failure = Some(ERR_EOPNOTSUPP);
                        true
                    }
                    Err(_) => false,
                }
            });
            match result {
                Ok(true) => {
                    remaining -= 1;
                    continue;
                }
                Ok(false) => {}
                Err(error) => {
                    self.stop_after_queue_error().await;
                    return Err(queue_error(error));
                }
            }
            if tokio::time::Instant::now() >= deadline {
                self.stop_after_queue_error().await;
                return Err(ERR_EIO);
            }
            let wake = tokio::time::timeout_at(deadline, self.session.wait())
                .await
                .unwrap_or(CompletionWake::Timeout);
            if let Err(error) = self.session.acknowledge(wake).await {
                log::error!("Virtio block completion failed: {error}");
                self.stop_after_queue_error().await;
                return Err(ERR_EIO);
            }
        }
        match self.session.take_dma_faults_if_ready().await {
            Ok(false) => {
                self.offline = false;
                failure.map_or(Ok(()), Err)
            }
            Ok(true) => {
                self.stop_after_queue_error().await;
                Err(ERR_EIO)
            }
            Err(error) => {
                log::error!("Virtio DMA fault-source read failed: {error}");
                self.stop_after_queue_error().await;
                Err(ERR_EIO)
            }
        }
    }

    async fn flush(&mut self) -> Result<(), i64> {
        if self.offline {
            return Err(ERR_ENODEV);
        }
        if !self.flush_supported {
            return Err(ERR_EOPNOTSUPP);
        }
        self.transfer(Operation::Flush, 0, 0).await
    }

    async fn stop_after_queue_error(&mut self) {
        self.offline = true;
        self.session.stop().await;
    }
}
pub async fn run(context: Context) -> i64 {
    let function = match servicekit::resolve_resource(
        context.service_directory_handle(),
        servicekit::PCI_FUNCTION_URI,
    ) {
        Ok(handle) => unsafe { ProtocolClientEndpoint::from_raw(handle.into_raw()) },
        Err(error) => {
            log::error!("resolve scoped PciFunction capability failed: {error:?}");
            return 1;
        }
    };
    let block = match VirtioBlock::initialize(function).await {
        Ok(block) => block,
        Err(error) => {
            log::error!("Virtio block initialization failed: {error}");
            return 1;
        }
    };

    let mut server = match Server::publish(
        &context.service_directory(),
        FACTORY_URI,
        &factory_idl::protocol_descriptor(),
        factory_idl::validate_request_transport_resources,
    )
    .await
    {
        Ok(server) => server,
        Err(error) => {
            log::error!("publish Virtio BlockDeviceFactory failed: {error:?}");
            return 1;
        }
    };
    server.set_max_in_flight(MAX_IN_FLIGHT as u32);
    let mut handler = DriverState {
        block,
        leases: Vec::new(),
        regions: HashMap::new(),
        next_device_id: 1,
    };
    log::info!("Virtio BlockDeviceFactory published at {FACTORY_URI}");
    server.serve(&mut handler).await as i64
}

impl ServeHandler for DriverState {
    async fn handle(&mut self, server: &mut Server, request: Request) {
        self.reclaim_closed(server);
        let result = if request.protocol_uuid == factory_idl::PROTOCOL_UUID {
            let dispatched = {
                let rpc_request = request.rpc_request();
                factory_idl::dispatch_servicekit(&rpc_request, server, self).await
            };
            server.respond_dispatch(request, dispatched).await
        } else if request.protocol_uuid == device_idl::PROTOCOL_UUID {
            let dispatched = {
                let rpc_request = request.rpc_request();
                let mut context = &request;
                device_idl::dispatch_servicekit(&rpc_request, &mut context, self).await
            };
            server.respond_dispatch(request, dispatched).await
        } else {
            let response = servicekit::server::Response::error(&request, ERR_EACCES);
            server.respond(request, response).await
        };
        if let Err(error) = result {
            log::debug!("Virtio block RPC response failed: {error:?}");
        }
        self.reclaim_closed(server);
        if self.block.offline {
            servicekit::tidy_log::fatal(
                "Virtio Block transport entered a terminal offline state; exiting for supervisor cleanup",
            );
        }
    }
}

impl factory_idl::BlockDeviceFactoryServiceKitHandler<Server> for DriverState {
    type Resource = EndpointResource;

    async fn get_info<'s>(
        &'s mut self,
        _server: &mut Server,
        _request: factory_idl::get_info_request,
    ) -> Result<RpcMethodReply<factory_idl::get_info_response, Self::Resource>, RpcOutcome> {
        if self.block.offline {
            return Err(service_outcome(ERR_ENODEV));
        }
        Ok(RpcMethodReply::new(factory_idl::get_info_response {
            value: self.block.medium_info(),
        }))
    }

    async fn get_metrics<'s>(
        &'s mut self,
        _server: &mut Server,
        _request: factory_idl::get_metrics_request,
    ) -> Result<RpcMethodReply<factory_idl::get_metrics_response, Self::Resource>, RpcOutcome> {
        if self.block.offline {
            return Err(service_outcome(ERR_ENODEV));
        }
        let m = self
            .block
            .metrics
            .snapshot(self.block.medium_info().media_generation);
        Ok(RpcMethodReply::new(factory_idl::get_metrics_response {
            value: factory_idl::BlockMediumMetrics {
                media_generation: m.media_generation,
                read_ops: m.read_ops,
                read_bytes: m.read_bytes,
                read_time_ns: m.read_time_ns,
                write_ops: m.write_ops,
                write_bytes: m.write_bytes,
                write_time_ns: m.write_time_ns,
                discard_ops: m.discard_ops,
                discard_bytes: m.discard_bytes,
                discard_time_ns: m.discard_time_ns,
                flush_ops: m.flush_ops,
                flush_time_ns: m.flush_time_ns,
                errors: m.errors,
                inflight_requests: m.inflight_requests,
                queue_depth: m.queue_depth,
                busy_time_ns: m.busy_time_ns,
            },
        }))
    }

    async fn acquire<'s>(
        &'s mut self,
        server: &mut Server,
        value: factory_idl::acquire_request,
    ) -> Result<RpcMethodReply<factory_idl::acquire_response, Self::Resource>, RpcOutcome> {
        if self.block.offline {
            return Err(service_outcome(ERR_ENODEV));
        }
        if value.flags & !ACQUIRE_READ_ONLY != 0 || value.block_count == 0 {
            return Err(service_outcome(ERR_EINVAL));
        }
        let Some(end) = value.start_lba.checked_add(value.block_count) else {
            return Err(service_outcome(ERR_EINVAL));
        };
        if end > self.block.capacity_sectors {
            return Err(service_outcome(ERR_EINVAL));
        }
        if self.leases.len() >= MAX_BLOCK_LEASES || self.leases.try_reserve(1).is_err() {
            return Err(service_outcome(ERR_EBUSY));
        }
        if self.leases.iter().any(|lease| {
            value.start_lba < lease.start_lba.saturating_add(lease.block_count)
                && lease.start_lba < end
        }) {
            return Err(service_outcome(ERR_EBUSY));
        }
        let device_id = self.next_device_id;
        let Some(next_device_id) = device_id.checked_add(1) else {
            return Err(service_outcome(ERR_EOVERFLOW));
        };
        let read_only = self.block.read_only || value.flags & ACQUIRE_READ_ONLY != 0;
        let rights = BLOCK_RIGHT_INSPECT
            | BLOCK_RIGHT_READ
            | if read_only {
                0
            } else {
                BLOCK_RIGHT_WRITE
                    | if self.block.flush_supported {
                        BLOCK_RIGHT_FLUSH
                    } else {
                        0
                    }
            };
        let endpoint = server
            .create_endpoint(
                &device_idl::protocol_descriptor(),
                sys::BINDING_CLIENT_END,
                device_idl::PROTOCOL_SCOPE,
                rights,
                device_idl::validate_request_transport_resources,
            )
            .map_err(|_| service_outcome(ERR_EIO))?;
        let resource_id = endpoint.descriptor().resource_id;
        self.leases.push(BlockLease {
            resource_id,
            device_id,
            start_lba: value.start_lba,
            block_count: value.block_count,
            read_only,
        });
        self.next_device_id = next_device_id;
        let Some(device_slot) = ResourceSlot::new(0) else {
            return Err(service_outcome(ERR_EIO));
        };
        let mut reply = RpcMethodReply::new(factory_idl::acquire_response {
            device: device_slot,
        });
        reply.resources.push(endpoint);
        Ok(reply)
    }
}

impl device_idl::BlockDeviceServiceKitHandler<&Request> for DriverState {
    type Resource = EndpointResource;

    async fn get_info<'s>(
        &'s mut self,
        request: &mut &Request,
        _value: device_idl::get_info_request,
    ) -> Result<RpcMethodReply<device_idl::get_info_response, Self::Resource>, RpcOutcome> {
        if self.block.offline {
            return Err(service_outcome(ERR_ENODEV));
        }
        let Some(lease) = self.target_lease(request, BLOCK_RIGHT_INSPECT) else {
            return Err(service_outcome(ERR_EACCES));
        };
        Ok(RpcMethodReply::new(device_idl::get_info_response {
            value: self.block.block_info(lease),
        }))
    }

    async fn get_metrics<'s>(
        &'s mut self,
        request: &mut &Request,
        _value: device_idl::get_metrics_request,
    ) -> Result<RpcMethodReply<device_idl::get_metrics_response, Self::Resource>, RpcOutcome> {
        if self.block.offline {
            return Err(service_outcome(ERR_ENODEV));
        }
        if self.target_lease(request, BLOCK_RIGHT_INSPECT).is_none() {
            return Err(service_outcome(ERR_EACCES));
        }
        Ok(RpcMethodReply::new(device_idl::get_metrics_response {
            value: self
                .block
                .metrics
                .snapshot(self.block.medium_info().media_generation),
        }))
    }

    async fn read<'s>(
        &'s mut self,
        request: &mut &Request,
        value: device_idl::read_request,
    ) -> Result<RpcMethodReply<device_idl::read_response, Self::Resource>, RpcOutcome> {
        let bytes = value.block_count.saturating_mul(BLOCK_BYTES);
        self.block.metrics.begin(BlockOperation::Read);
        let started = Instant::now();
        let result = self.read_request(request, value).await;
        self.block.metrics.finish(
            BlockOperation::Read,
            bytes,
            started.elapsed().as_nanos().min(u64::MAX as u128) as u64,
            result.is_ok(),
        );
        result.map_err(service_outcome)?;
        Ok(RpcMethodReply::new(device_idl::read_response {}))
    }

    async fn readv<'s>(
        &'s mut self,
        request: &mut &Request,
        value: device_idl::readv_request,
    ) -> Result<RpcMethodReply<device_idl::readv_response, Self::Resource>, RpcOutcome> {
        let bytes = value.ranges.iter().fold(0_u64, |total, range| {
            total.saturating_add(range.block_count.saturating_mul(BLOCK_BYTES))
        });
        self.block.metrics.begin(BlockOperation::Read);
        let started = Instant::now();
        let result = self.readv_request(request, value).await;
        self.block.metrics.finish(
            BlockOperation::Read,
            bytes,
            started.elapsed().as_nanos().min(u64::MAX as u128) as u64,
            result.is_ok(),
        );
        result.map_err(service_outcome)?;
        Ok(RpcMethodReply::new(device_idl::readv_response {}))
    }

    async fn write<'s>(
        &'s mut self,
        request: &mut &Request,
        value: device_idl::write_request,
    ) -> Result<RpcMethodReply<device_idl::write_response, Self::Resource>, RpcOutcome> {
        let bytes = value.block_count.saturating_mul(BLOCK_BYTES);
        self.block.metrics.begin(BlockOperation::Write);
        let started = Instant::now();
        let result = self.write_request(request, value).await;
        self.block.metrics.finish(
            BlockOperation::Write,
            bytes,
            started.elapsed().as_nanos().min(u64::MAX as u128) as u64,
            result.is_ok(),
        );
        result.map_err(service_outcome)?;
        Ok(RpcMethodReply::new(device_idl::write_response {}))
    }

    async fn flush<'s>(
        &'s mut self,
        request: &mut &Request,
        _value: device_idl::flush_request,
    ) -> Result<RpcMethodReply<device_idl::flush_response, Self::Resource>, RpcOutcome> {
        self.block.metrics.begin(BlockOperation::Flush);
        let started = Instant::now();
        let result = async {
            if self.block.offline {
                return Err(ERR_ENODEV);
            }
            if self.target_lease(request, BLOCK_RIGHT_FLUSH).is_none() {
                return Err(ERR_EACCES);
            }
            self.block.flush().await
        }
        .await;
        self.block.metrics.finish(
            BlockOperation::Flush,
            0,
            started.elapsed().as_nanos().min(u64::MAX as u128) as u64,
            result.is_ok(),
        );
        result.map_err(service_outcome)?;
        Ok(RpcMethodReply::new(device_idl::flush_response {}))
    }

    async fn discard<'s>(
        &'s mut self,
        request: &mut &Request,
        _value: device_idl::discard_request,
    ) -> Result<RpcMethodReply<device_idl::discard_response, Self::Resource>, RpcOutcome> {
        self.block.metrics.begin(BlockOperation::Discard);
        self.block
            .metrics
            .finish(BlockOperation::Discard, 0, 0, false);
        let _ = request;
        Err(service_outcome(ERR_EOPNOTSUPP))
    }

    async fn register_region<'s>(
        &'s mut self,
        request: &mut &Request,
        value: device_idl::register_region_request,
    ) -> Result<RpcMethodReply<device_idl::register_region_response, Self::Resource>, RpcOutcome> {
        if self.block.offline {
            return Err(service_outcome(ERR_ENODEV));
        }
        let Some(lease) = self.target_lease(request, BLOCK_RIGHT_INSPECT) else {
            return Err(service_outcome(ERR_EACCES));
        };
        let size = usize::try_from(value.size).map_err(|_| service_outcome(ERR_EINVAL))?;
        let (memory, actual_rights) = request
            .clone_memory(value.buffer)
            .map_err(|_| service_outcome(ERR_EACCES))?;
        let effective_rights = value.rights & actual_rights;
        let table = self.regions.entry(lease.resource_id).or_default();
        let region_id = table
            .register(memory, size, effective_rights)
            .map_err(|err| service_outcome(map_registered_error(err)))?;
        Ok(RpcMethodReply::new(device_idl::register_region_response {
            region_id,
        }))
    }

    async fn unregister_region<'s>(
        &'s mut self,
        request: &mut &Request,
        value: device_idl::unregister_region_request,
    ) -> Result<RpcMethodReply<device_idl::unregister_region_response, Self::Resource>, RpcOutcome>
    {
        if self.block.offline {
            return Err(service_outcome(ERR_ENODEV));
        }
        let Some(lease) = self.target_lease(request, BLOCK_RIGHT_INSPECT) else {
            return Err(service_outcome(ERR_EACCES));
        };
        let Some(table) = self.regions.get_mut(&lease.resource_id) else {
            return Err(service_outcome(ERR_ENOENT));
        };
        table
            .unregister(value.region_id)
            .map_err(|err| service_outcome(map_registered_error(err)))?;
        Ok(RpcMethodReply::new(device_idl::unregister_region_response {}))
    }

    async fn read_registered<'s>(
        &'s mut self,
        request: &mut &Request,
        value: device_idl::read_registered_request,
    ) -> Result<RpcMethodReply<device_idl::read_registered_response, Self::Resource>, RpcOutcome> {
        let bytes = value.block_count.saturating_mul(BLOCK_BYTES);
        self.block.metrics.begin(BlockOperation::Read);
        let started = Instant::now();
        let result = self.read_registered_request(request, value).await;
        self.block.metrics.finish(
            BlockOperation::Read,
            bytes,
            started.elapsed().as_nanos().min(u64::MAX as u128) as u64,
            result.is_ok(),
        );
        result.map_err(service_outcome)?;
        Ok(RpcMethodReply::new(device_idl::read_registered_response {}))
    }

    async fn write_registered<'s>(
        &'s mut self,
        request: &mut &Request,
        value: device_idl::write_registered_request,
    ) -> Result<RpcMethodReply<device_idl::write_registered_response, Self::Resource>, RpcOutcome> {
        let bytes = value.block_count.saturating_mul(BLOCK_BYTES);
        self.block.metrics.begin(BlockOperation::Write);
        let started = Instant::now();
        let result = self.write_registered_request(request, value).await;
        self.block.metrics.finish(
            BlockOperation::Write,
            bytes,
            started.elapsed().as_nanos().min(u64::MAX as u128) as u64,
            result.is_ok(),
        );
        result.map_err(service_outcome)?;
        Ok(RpcMethodReply::new(device_idl::write_registered_response {}))
    }
}

impl DriverState {
    fn reclaim_closed(&mut self, server: &mut Server) {
        for closed in server.take_closed_resources() {
            self.leases
                .retain(|lease| lease.resource_id != closed.resource_id);
            self.regions.remove(&closed.resource_id);
        }
    }

    fn target_lease(&self, request: &Request, required_rights: u64) -> Option<BlockLease> {
        let target = request.target?;
        if !request.validate_resource(target) || target.rights & required_rights != required_rights
        {
            return None;
        }
        self.leases
            .iter()
            .find(|lease| lease.resource_id == target.resource_id)
            .copied()
    }

    async fn read_request(
        &mut self,
        request: &Request,
        value: device_idl::read_request,
    ) -> Result<(), i64> {
        if self.block.offline {
            return Err(ERR_ENODEV);
        }
        let lease = self
            .target_lease(request, BLOCK_RIGHT_READ)
            .ok_or(ERR_EACCES)?;
        let (bytes, sector) = self.validate_range(lease, value.lba, value.block_count)?;
        if value.flags != 0 {
            return Err(ERR_EINVAL);
        }
        if !request.validate_memory(value.buffer, false) {
            return Err(ERR_EACCES);
        }
        self.block.transfer_read_parallel(sector, bytes).await?;
        let source = &self.block.read_data;
        request
            .with_write_memory(value.buffer, 0, bytes, |destination| {
                source
                    .read_volatile_into(0, destination)
                    .map_err(|_| ERR_EIO)
            })
            .map_err(map_region_error)??;
        Ok(())
    }

    async fn readv_request(
        &mut self,
        request: &Request,
        value: device_idl::readv_request,
    ) -> Result<(), i64> {
        if self.block.offline {
            return Err(ERR_ENODEV);
        }
        let lease = self
            .target_lease(request, BLOCK_RIGHT_READ)
            .ok_or(ERR_EACCES)?;
        if value.flags != 0 {
            return Err(ERR_EINVAL);
        }
        if value.ranges.is_empty() || value.ranges.len() > PARALLEL_READ_REQUESTS {
            return Err(ERR_EINVAL);
        }
        if !request.validate_memory(value.buffer, false) {
            return Err(ERR_EACCES);
        }

        let mut ranges = [(0_u64, 0_usize, 0_usize); PARALLEL_READ_REQUESTS];
        let mut spans = [(0_usize, 0_usize); PARALLEL_READ_REQUESTS];
        let mut buffer_bytes = 0usize;
        for (index, range) in value.ranges.iter().enumerate() {
            let (bytes, sector) = self.validate_range(lease, range.lba, range.block_count)?;
            let buffer_offset = usize::try_from(range.buffer_offset).map_err(|_| ERR_EINVAL)?;
            let buffer_end = buffer_offset.checked_add(bytes).ok_or(ERR_EINVAL)?;
            if buffer_offset % BLOCK_BYTES as usize != 0 || buffer_end > READ_DATA_BYTES {
                return Err(ERR_EINVAL);
            }
            if spans[..index]
                .iter()
                .any(|&(start, end)| buffer_offset < end && start < buffer_end)
            {
                return Err(ERR_EINVAL);
            }
            spans[index] = (buffer_offset, buffer_end);
            ranges[index] = (sector, bytes, buffer_offset);
            buffer_bytes = buffer_bytes.max(buffer_end);
        }

        self.block
            .transfer_read_ranges(&ranges[..value.ranges.len()], READ_DATA_BYTES)
            .await?;

        let source = &self.block.read_data;
        request
            .with_write_memory(value.buffer, 0, buffer_bytes, |destination| {
                for &(start, end) in &spans[..value.ranges.len()] {
                    let output = destination.get_mut(start..end).ok_or(ERR_EINVAL)?;
                    source
                        .read_volatile_into(start, output)
                        .map_err(|_| ERR_EIO)?;
                }
                Ok(())
            })
            .map_err(map_region_error)??;
        Ok(())
    }

    async fn write_request(
        &mut self,
        request: &Request,
        value: device_idl::write_request,
    ) -> Result<(), i64> {
        if self.block.offline {
            return Err(ERR_ENODEV);
        }
        let lease = self
            .target_lease(request, BLOCK_RIGHT_WRITE)
            .ok_or(ERR_EACCES)?;
        if lease.read_only {
            return Err(ERR_EACCES);
        }
        let (bytes, sector) = self.validate_range(lease, value.lba, value.block_count)?;
        if value.flags & !WRITE_FLAG_FUA != 0 {
            return Err(ERR_EINVAL);
        }
        if value.flags & WRITE_FLAG_FUA != 0 && !self.block.flush_supported {
            return Err(ERR_EOPNOTSUPP);
        }
        if !request.validate_memory(value.buffer, true) {
            return Err(ERR_EACCES);
        }
        let destination = &mut self.block.write_data.as_mut_slice()[..bytes];
        request
            .with_read_memory(value.buffer, 0, bytes, |source| {
                destination.copy_from_slice(source);
            })
            .map_err(map_region_error)?;
        self.block.transfer(Operation::Write, sector, bytes).await?;
        if value.flags & WRITE_FLAG_FUA != 0 {
            self.block.flush().await?;
        }
        Ok(())
    }

    async fn read_registered_request(
        &mut self,
        request: &Request,
        value: device_idl::read_registered_request,
    ) -> Result<(), i64> {
        if self.block.offline {
            return Err(ERR_ENODEV);
        }
        let lease = self
            .target_lease(request, BLOCK_RIGHT_READ)
            .ok_or(ERR_EACCES)?;
        let (bytes, sector) = self.validate_range(lease, value.lba, value.block_count)?;
        if value.flags != 0 {
            return Err(ERR_EINVAL);
        }
        let region = self
            .regions
            .get(&lease.resource_id)
            .ok_or(ERR_ENOENT)?
            .get(value.region_id)
            .map_err(map_registered_error)?;
        self.block.transfer_read_parallel(sector, bytes).await?;
        let source = &self.block.read_data;
        region
            .with_write_slice(value.region_offset, bytes, |destination| {
                source
                    .read_volatile_into(0, destination)
                    .map_err(|_| ERR_EIO)
            })
            .map_err(map_registered_error)??;
        Ok(())
    }

    async fn write_registered_request(
        &mut self,
        request: &Request,
        value: device_idl::write_registered_request,
    ) -> Result<(), i64> {
        if self.block.offline {
            return Err(ERR_ENODEV);
        }
        let lease = self
            .target_lease(request, BLOCK_RIGHT_WRITE)
            .ok_or(ERR_EACCES)?;
        if lease.read_only {
            return Err(ERR_EACCES);
        }
        let (bytes, sector) = self.validate_range(lease, value.lba, value.block_count)?;
        if value.flags & !WRITE_FLAG_FUA != 0 {
            return Err(ERR_EINVAL);
        }
        if value.flags & WRITE_FLAG_FUA != 0 && !self.block.flush_supported {
            return Err(ERR_EOPNOTSUPP);
        }
        let region = self
            .regions
            .get(&lease.resource_id)
            .ok_or(ERR_ENOENT)?
            .get(value.region_id)
            .map_err(map_registered_error)?;
        let destination = &mut self.block.write_data.as_mut_slice()[..bytes];
        region
            .with_read_slice(value.region_offset, bytes, |source| {
                destination.copy_from_slice(source);
            })
            .map_err(map_registered_error)?;
        self.block.transfer(Operation::Write, sector, bytes).await?;
        if value.flags & WRITE_FLAG_FUA != 0 {
            self.block.flush().await?;
        }
        Ok(())
    }

    fn validate_range(&self, lease: BlockLease, lba: u64, count: u64) -> Result<(usize, u64), i64> {
        if count == 0 || count > MAX_TRANSFER_BLOCKS {
            return Err(ERR_EINVAL);
        }
        let end = lba.checked_add(count).ok_or(ERR_EINVAL)?;
        if end > lease.block_count {
            return Err(ERR_EINVAL);
        }
        let sector = lease.start_lba.checked_add(lba).ok_or(ERR_EINVAL)?;
        let bytes = count.checked_mul(BLOCK_BYTES).ok_or(ERR_EINVAL)?;
        Ok((usize::try_from(bytes).map_err(|_| ERR_EINVAL)?, sector))
    }
}

fn selected_queue_size(transport: &mut VirtioPciTransport) -> Result<u16, String> {
    let num_queues = transport.num_queues().map_err(transport_error)?;
    if num_queues == 0 {
        return Err("Virtio block device has no request queue".into());
    }
    transport.select_queue(0).map_err(transport_error)?;
    let maximum = transport.queue_size().map_err(transport_error)?;
    let limit = maximum.min(QUEUE_SIZE_LIMIT);
    let mut selected = 1_u16;
    while selected <= limit / 2 {
        selected *= 2;
    }
    if selected < 4 {
        return Err(format!(
            "Virtio request queue is too small: maximum={maximum}"
        ));
    }
    log::debug!(
        "Virtio block queue selected queues={} queue=0 device_max_size={} driver_size={}",
        num_queues,
        maximum,
        selected
    );
    Ok(selected)
}

fn read_capacity(transport: &VirtioPciTransport) -> Result<u64, String> {
    for _ in 0..8 {
        let before = transport.config_generation().map_err(transport_error)?;
        let capacity = transport
            .read_device_config_u64(0)
            .map_err(transport_error)?;
        let after = transport.config_generation().map_err(transport_error)?;
        if before == after {
            return Ok(capacity);
        }
    }
    Err("Virtio block capacity changed during every config snapshot".into())
}

fn map_region_error(error: ServerError) -> i64 {
    match error {
        ServerError::Status(sys::STATUS_INVALID_ARGUMENT) => ERR_EINVAL,
        ServerError::Status(sys::STATUS_ACCESS_DENIED) => ERR_EACCES,
        _ => ERR_EIO,
    }
}

fn service_outcome(protocol_error: i64) -> RpcOutcome {
    RpcOutcome {
        execution: 0,
        reason: 0,
        protocol_error,
    }
}

fn format_dma_error(operation: &str, error: DmaRegionError) -> String {
    format!("{operation} failed: {error:?}")
}

fn transport_error(error: TransportError) -> String {
    format!("{error:?}")
}

fn queue_error(error: QueueError) -> i64 {
    log::error!("Virtio split-queue access failed: {error:?}");
    ERR_EIO
}
