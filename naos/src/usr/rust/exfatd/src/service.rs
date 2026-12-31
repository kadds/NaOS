//! Transport-neutral FAT service.
//!
//! The filesystem worker owns FAT semantics and the `BlockClient` trait owns
//! the byte-range boundary. Servicekit owns whether the endpoint is a Linux
//! UDS socket or a NaOS capability channel, so this file is deliberately
//! unaware of the target operating system.

use std::sync::Arc;
use std::vec::Vec;

use exfatd::block::{
    BlockClient, BlockError, BlockInfo, BlockReadRange, FEATURE_FLUSH, FEATURE_READ_ONLY,
    MAX_BLOCK_READ_RANGES,
};
use exfatd::core::{FatService, LockRequestOutcome, file_stat, path, stat_value};
use exfatd::errno::FsError;
use exfatd::worker::FatWorker;
use naos_idl::block_device as block_idl;
use naos_idl::block_device_factory as factory_idl;
use naos_idl::directory;
use naos_idl::file;
#[cfg(target_os = "naos")]
use naos_idl::mount_ticket;
use naos_idl::pci_block_device_catalog as catalog_idl;
use naos_idl::transport::{RpcMethodReply, RpcOutcome};
#[cfg(target_os = "naos")]
use naos_idl::vfs;
use naos_idl::{CodecError, ResourceSlot};
use servicekit::Context;
use servicekit::client::{Client, ClientError, Response};
use servicekit::memory::MemoryObject;
use servicekit::server::{EndpointResource, Request, ServeHandler, Server, ServerError};
use servicekit::sys;

#[cfg(target_os = "naos")]
use exfatd::mount_control::MountControlServer;
#[cfg(target_os = "naos")]
use servicekit::{accept_listener, publish_listener};

const WIRE_BYTES: usize = 65_536;
/// Seed for the response wire.  Every message this service encodes is a small
/// control frame (a count, a stat, an endpoint index), so the encode buffer
/// starts at one cache line and grows only if a message needs more.  A fixed
/// 64 KiB scratch per call would defeat the bulk-region data path.
const WIRE_SEED_BYTES: usize = 64;
const MAX_FILE_TRANSFER: u64 = 65_536;
const HOST_RIGHTS: u64 = u64::MAX;

fn encoded(encode: impl Fn(&mut [u8]) -> Result<usize, CodecError>) -> Vec<u8> {
    let mut wire = vec![0_u8; WIRE_SEED_BYTES];
    loop {
        match encode(&mut wire) {
            Ok(length) => {
                wire.truncate(length);
                return wire;
            }
            // The generated encoder reports a too-small buffer as Overflow;
            // grow within the protocol limit and encode again.
            Err(CodecError::Overflow) if wire.len() < WIRE_BYTES => {
                wire.resize((wire.len() * 2).min(WIRE_BYTES), 0);
            }
            Err(error) => panic!("generated message fits protocol limit: {error:?}"),
        }
    }
}

fn map_client_error(error: ClientError) -> BlockError {
    log::error!("block client transport failure: {error:?}");
    BlockError::Io
}

fn log_acquire_error(stage: &str, error: BlockError) -> BlockError {
    log::error!(
        "block medium acquisition stage failed stage={} error={error:?}",
        stage
    );
    error
}

fn check_client_response(response: &Response) -> Result<(), BlockError> {
    if response.is_success() {
        return Ok(());
    }
    match response.protocol_error {
        -13 => Err(BlockError::ReadOnly),
        -22 => Err(BlockError::OutOfRange),
        _ => Err(BlockError::Io),
    }
}

/// The FAT worker's synchronous block interface over servicekit's common
/// client. `Client::invoke_blocking` is implemented by servicekit for both
/// transports; it is only called while servicing the worker's synchronous
/// metadata/data operation.
#[derive(Clone)]
struct RemoteBlockIo {
    device: Client,
    info: BlockInfo,
    /// One region reused by every transfer.  Creating it per request would
    /// make each block I/O allocate a MemoryObject and install (then tear
    /// down) its mapping; a block service runs transfers back to back through
    /// the same window, so the region and its mapping are established once.
    /// Shared, not cloned: a clone would duplicate the capability and its
    /// mapping instead of reusing one transfer window.
    region: Arc<MemoryObject>,
    region_id: Option<u32>,
}

impl RemoteBlockIo {
    async fn acquire(directory: &servicekit::server::ServiceDirectory) -> Result<Self, BlockError> {
        const CATALOG_URI: &str = servicekit::uri::PCI_BLOCK_DEVICE_CATALOG;
        let catalog_descriptor = catalog_idl::protocol_descriptor();
        let catalog = Client::connect(directory, CATALOG_URI, &catalog_descriptor)
            .await
            .map_err(map_client_error)
            .map_err(|error| log_acquire_error("catalog connect", error))?;

        // Snapshot the authoritative PCI catalog and identify the unique
        // physical medium with a supported FAT primary partition. Selecting
        // the first factory is unsafe because discovery order is not a root
        // device identity; unrelated raw data disks are not root candidates.
        let mut firmware_version = String::new();
        let mut fabric_generation = 0;
        let mut cursor = 0;
        let mut factories = Vec::new();
        loop {
            let request = catalog_idl::list_request {
                firmware_version: firmware_version.as_str(),
                pci_fabric_generation: fabric_generation,
                cursor,
            };
            let payload = encoded(|wire| catalog_idl::encode_list_request(&request, wire));
            let response = catalog
                .invoke_blocking(catalog_idl::METHOD_LIST, &payload, &[], &[])
                .map_err(map_client_error)
                .map_err(|error| log_acquire_error("catalog list invocation", error))?;
            check_client_response(&response)
                .map_err(|error| log_acquire_error("catalog list response", error))?;
            let page = catalog_idl::decode_list_response(&response.payload)
                .map_err(|_| log_acquire_error("catalog list decode", BlockError::Io))?;
            if firmware_version.is_empty() {
                firmware_version = page.firmware_version.to_owned();
                fabric_generation = page.value.pci_fabric_generation;
            }
            if page.firmware_version != firmware_version
                || page.value.pci_fabric_generation != fabric_generation
                || page.value.count as usize > page.value.factories.len()
            {
                return Err(log_acquire_error(
                    "catalog snapshot validation",
                    BlockError::Io,
                ));
            }
            factories.extend_from_slice(&page.value.factories[..page.value.count as usize]);
            if page.value.next_cursor == 0 {
                break;
            }
            cursor = page.value.next_cursor;
        }
        if factories.is_empty() || firmware_version.is_empty() || fabric_generation == 0 {
            return Err(BlockError::OutOfRange);
        }

        let mut root = None;
        for entry in factories {
            let open = catalog_idl::open_factory_request {
                firmware_version: firmware_version.as_str(),
                pci_fabric_generation: fabric_generation,
                factory_id: entry.factory_id,
            };
            let payload = encoded(|wire| catalog_idl::encode_open_factory_request(&open, wire));
            let mut response = catalog
                .invoke_blocking(catalog_idl::METHOD_OPEN_FACTORY, &payload, &[], &[])
                .map_err(map_client_error)
                .map_err(|error| log_acquire_error("factory open invocation", error))?;
            check_client_response(&response)
                .map_err(|error| log_acquire_error("factory open response", error))?;
            let opened = catalog_idl::decode_open_factory_response(&response.payload)
                .map_err(|_| log_acquire_error("factory open decode", BlockError::Io))?;
            let factory_resource = response
                .take_resource(opened.factory)
                .ok_or_else(|| log_acquire_error("factory open resource", BlockError::Io))?;
            let factory_descriptor = factory_idl::protocol_descriptor();
            let factory = Client::from_resource(factory_resource, &factory_descriptor)
                .map_err(map_client_error)
                .map_err(|error| log_acquire_error("factory client", error))?;

            let request = factory_idl::get_info_request {};
            let payload = encoded(|wire| factory_idl::encode_get_info_request(&request, wire));
            let response = factory
                .invoke_blocking(factory_idl::METHOD_GET_INFO, &payload, &[], &[])
                .map_err(map_client_error)
                .map_err(|error| log_acquire_error("factory get_info invocation", error))?;
            check_client_response(&response)
                .map_err(|error| log_acquire_error("factory get_info response", error))?;
            let medium = factory_idl::decode_get_info_response(&response.payload)
                .map_err(|_| log_acquire_error("factory get_info decode", BlockError::Io))?
                .value;
            let mut probe_info = block_info(&medium, 1)
                .map_err(|error| log_acquire_error("medium metadata validation", error))?;
            probe_info.read_only = true;
            let probe_device = acquire_device(&factory, 0, 1, true)
                .map_err(|error| log_acquire_error("MBR probe lease", error))?;
            let probe = Self::with_device(probe_device, probe_info)
                .map_err(|error| log_acquire_error("MBR probe memory setup", error))?;
            let mut sector = [0_u8; 512];
            probe
                .read(0, &mut sector)
                .map_err(|error| log_acquire_error("MBR read", error))?;
            drop(probe);
            let partition =
                match exfatd::partition::parse_mbr_partition(&sector, medium.total_block_count) {
                    Ok(partition) => partition,
                    Err(exfatd::partition::PartitionError::MultipleSupportedPartitions) => {
                        log::error!("ambiguous root partition factory_id={}", entry.factory_id);
                        return Err(BlockError::OutOfRange);
                    }
                    Err(_) => continue,
                };

            if root.is_some() {
                log::error!("multiple block devices match the system root profile");
                return Err(BlockError::OutOfRange);
            }
            let info = block_info(&medium, partition.sector_count)?;
            root = Some((entry, factory, partition, info));
        }

        let Some((entry, factory, partition, info)) = root else {
            log::error!("no block device matches the FAT32 system root profile");
            return Err(BlockError::OutOfRange);
        };
        let device = acquire_device(
            &factory,
            partition.start_lba,
            partition.sector_count,
            info.read_only,
        )
        .map_err(|error| log_acquire_error("root partition lease", error))?;
        log::info!(
            "system partition selected pci={:04x}:{:02x}:{:02x}.{} start_lba={} sectors={} read_only={}",
            entry.segment,
            entry.bus,
            entry.device,
            entry.function,
            partition.start_lba,
            partition.sector_count,
            info.read_only,
        );
        Self::with_device(device, info)
            .map_err(|error| log_acquire_error("root partition memory setup", error))
    }

    fn with_device(device: Client, info: BlockInfo) -> Result<Self, BlockError> {
        if info.sector_size != 512 || info.block_count == 0 {
            return Err(BlockError::OutOfRange);
        }
        if info.physical_sector_size < info.sector_size
            || info.max_transfer_blocks == 0
            || info.max_transfer_bytes < u64::from(info.sector_size)
            || info.max_in_flight == 0
            || info.media_generation == 0
        {
            return Err(BlockError::OutOfRange);
        }
        let window_bytes = info
            .max_transfer_bytes
            .checked_mul(MAX_BLOCK_READ_RANGES as u64)
            .ok_or(BlockError::OutOfRange)?;
        let window = usize::try_from(window_bytes).map_err(|_| BlockError::OutOfRange)?;
        let window =
            servicekit::memory::page_aligned_size(window).map_err(|_| BlockError::OutOfRange)?;
        if window == 0 {
            return Err(BlockError::OutOfRange);
        }
        let region = MemoryObject::new(window).map_err(|error| {
            log::error!("block MemoryObject allocation failed: {error:?}");
            BlockError::Io
        })?;
        region.map_persistent(window, true).map_err(|error| {
            log::error!("block MemoryObject mapping failed: {error:?}");
            BlockError::Io
        })?;
        let reg_rights = sys::MEMORY_RIGHT_READ | sys::MEMORY_RIGHT_WRITE | sys::MEMORY_RIGHT_MAP;
        let reg_req = block_idl::register_region_request {
            size: window as u64,
            rights: reg_rights,
            buffer: ResourceSlot::new(0).ok_or(BlockError::Io)?,
        };
        let reg_payload = encoded(|wire| block_idl::encode_register_region_request(&reg_req, wire));
        let region_id = device
            .invoke_memory_blocking(
                block_idl::METHOD_REGISTER_REGION,
                &reg_payload,
                &region,
                0,
                window as u64,
                servicekit::memory::MemoryDirection::Out,
                reg_rights | sys::RIGHT_TRANSFER,
            )
            .ok()
            .filter(|resp| resp.execution == 0 && resp.protocol_error == 0)
            .and_then(|resp| block_idl::decode_register_region_response(&resp.payload).ok())
            .map(|resp| resp.region_id);
        Ok(Self {
            device,
            info,
            region: Arc::new(region),
            region_id,
        })
    }

    fn validate_range(&self, offset: u64, length: usize) -> Result<(), BlockError> {
        let sector = u64::from(self.info.sector_size);
        if sector == 0 || offset % sector != 0 || length as u64 % sector != 0 {
            return Err(BlockError::OutOfRange);
        }
        let end = offset
            .checked_add(length as u64)
            .ok_or(BlockError::OutOfRange)?;
        if end > self.info.block_count.saturating_mul(sector) {
            return Err(BlockError::OutOfRange);
        }
        let block_count = length as u64 / sector;
        if block_count > self.info.max_transfer_blocks
            || length as u64 > self.info.max_transfer_bytes
        {
            return Err(BlockError::OutOfRange);
        }
        Ok(())
    }

    fn invoke_buffer(
        &self,
        method_id: u64,
        payload: &[u8],
        length: usize,
        direction: servicekit::memory::MemoryDirection,
        rights: u64,
    ) -> Result<Response, BlockError> {
        self.device
            .invoke_memory_blocking(
                method_id,
                payload,
                &self.region,
                0,
                length as u64,
                direction,
                rights,
            )
            .map_err(map_client_error)
    }
}

impl BlockClient for RemoteBlockIo {
    fn get_info(&self) -> Result<BlockInfo, BlockError> {
        Ok(self.info)
    }

    fn read(&self, offset: u64, buffer: &mut [u8]) -> Result<(), BlockError> {
        self.validate_range(offset, buffer.len())?;
        if let Some(region_id) = self.region_id {
            let request = block_idl::read_registered_request {
                lba: offset / u64::from(self.info.sector_size),
                block_count: buffer.len() as u64 / u64::from(self.info.sector_size),
                region_id,
                region_offset: 0,
                flags: 0,
            };
            let payload = encoded(|wire| block_idl::encode_read_registered_request(&request, wire));
            let response = self
                .device
                .invoke_blocking(block_idl::METHOD_READ_REGISTERED, &payload, &[], &[])
                .map_err(map_client_error)?;
            check_client_response(&response)?;
            return self
                .region
                .read_region(0, buffer)
                .map_err(|_| BlockError::Io);
        }
        let request = block_idl::read_request {
            lba: offset / u64::from(self.info.sector_size),
            block_count: buffer.len() as u64 / u64::from(self.info.sector_size),
            buffer: ResourceSlot::new(0).ok_or(BlockError::Io)?,
            flags: 0,
        };
        let payload = encoded(|wire| block_idl::encode_read_request(&request, wire));
        let response = self
            .invoke_buffer(
                block_idl::METHOD_READ,
                &payload,
                buffer.len(),
                servicekit::memory::MemoryDirection::Out,
                sys::MEMORY_RIGHT_WRITE | sys::MEMORY_RIGHT_MAP | sys::RIGHT_TRANSFER,
            )
            .map_err(|error| {
                log::error!(
                    "BlockDevice.read invocation failed lba={} blocks={} error={error:?}",
                    request.lba,
                    request.block_count
                );
                error
            })?;
        check_client_response(&response).map_err(|error| {
            log::error!(
                "BlockDevice.read response failed lba={} blocks={} protocol_error={}",
                request.lba,
                request.block_count,
                response.protocol_error
            );
            error
        })?;
        if !response.payload.is_empty() || !response.resources.is_empty() {
            log::error!(
                "BlockDevice.read returned unexpected response data lba={} blocks={} payload_bytes={} resources={}",
                request.lba,
                request.block_count,
                response.payload.len(),
                response.resources.len()
            );
            return Err(BlockError::Io);
        }
        // The service wrote into the shared region, so this copies out of the
        // mapping the client already holds.
        self.region.read_region(0, buffer).map_err(|error| {
            log::error!("BlockDevice.read shared-memory access failed: {error:?}");
            BlockError::Io
        })?;
        Ok(())
    }

    fn read_many(&self, ranges: &[BlockReadRange], buffer: &mut [u8]) -> Result<(), BlockError> {
        if ranges.is_empty() || ranges.len() > MAX_BLOCK_READ_RANGES {
            return Err(BlockError::OutOfRange);
        }

        let max_buffer_bytes = self
            .info
            .max_transfer_bytes
            .checked_mul(MAX_BLOCK_READ_RANGES as u64)
            .ok_or(BlockError::OutOfRange)?;
        if buffer.len() as u64 > max_buffer_bytes {
            return Err(BlockError::OutOfRange);
        }

        let mut output_end = 0usize;
        let mut request_ranges = Vec::with_capacity(ranges.len());
        for (index, range) in ranges.iter().enumerate() {
            if range.length == 0 || range.buffer_offset % self.info.sector_size as usize != 0 {
                return Err(BlockError::OutOfRange);
            }
            self.validate_range(range.offset, range.length)?;
            let end = range
                .buffer_offset
                .checked_add(range.length)
                .ok_or(BlockError::OutOfRange)?;
            if end > buffer.len() {
                return Err(BlockError::OutOfRange);
            }
            for previous in &ranges[..index] {
                let previous_end = previous
                    .buffer_offset
                    .checked_add(previous.length)
                    .ok_or(BlockError::OutOfRange)?;
                if range.buffer_offset < previous_end && previous.buffer_offset < end {
                    return Err(BlockError::OutOfRange);
                }
            }
            output_end = output_end.max(end);
            request_ranges.push(block_idl::BlockDeviceReadRange {
                lba: range.offset / u64::from(self.info.sector_size),
                block_count: range.length as u64 / u64::from(self.info.sector_size),
                buffer_offset: range.buffer_offset as u64,
            });
        }

        let request = block_idl::readv_request {
            ranges: request_ranges,
            buffer: ResourceSlot::new(0).ok_or(BlockError::Io)?,
            flags: 0,
        };
        let payload = encoded(|wire| block_idl::encode_readv_request(&request, wire));
        let response = self.invoke_buffer(
            block_idl::METHOD_READV,
            &payload,
            output_end,
            servicekit::memory::MemoryDirection::Out,
            sys::MEMORY_RIGHT_WRITE | sys::MEMORY_RIGHT_MAP | sys::RIGHT_TRANSFER,
        )?;
        check_client_response(&response)?;
        if !response.payload.is_empty() || !response.resources.is_empty() {
            log::error!(
                "BlockDevice.readv returned unexpected response data payload_bytes={} resources={}",
                response.payload.len(),
                response.resources.len()
            );
            return Err(BlockError::Io);
        }
        self.region
            .read_region(0, &mut buffer[..output_end])
            .map_err(|error| {
                log::error!("BlockDevice.readv shared-memory access failed: {error:?}");
                BlockError::Io
            })?;
        Ok(())
    }

    fn write(&self, offset: u64, buffer: &[u8]) -> Result<(), BlockError> {
        self.validate_range(offset, buffer.len())?;
        if self.info.read_only {
            return Err(BlockError::ReadOnly);
        }
        self.region
            .write_region(0, buffer)
            .map_err(|_| BlockError::Io)?;
        if let Some(region_id) = self.region_id {
            let request = block_idl::write_registered_request {
                lba: offset / u64::from(self.info.sector_size),
                block_count: buffer.len() as u64 / u64::from(self.info.sector_size),
                region_id,
                region_offset: 0,
                flags: 0,
            };
            let payload =
                encoded(|wire| block_idl::encode_write_registered_request(&request, wire));
            let response = self
                .device
                .invoke_blocking(block_idl::METHOD_WRITE_REGISTERED, &payload, &[], &[])
                .map_err(map_client_error)?;
            return check_client_response(&response);
        }
        let request = block_idl::write_request {
            lba: offset / u64::from(self.info.sector_size),
            block_count: buffer.len() as u64 / u64::from(self.info.sector_size),
            buffer: ResourceSlot::new(0).ok_or(BlockError::Io)?,
            flags: 0,
        };
        let payload = encoded(|wire| block_idl::encode_write_request(&request, wire));
        let response = self.invoke_buffer(
            block_idl::METHOD_WRITE,
            &payload,
            buffer.len(),
            servicekit::memory::MemoryDirection::In,
            sys::MEMORY_RIGHT_READ | sys::MEMORY_RIGHT_MAP | sys::RIGHT_TRANSFER,
        )?;
        check_client_response(&response)
    }

    fn flush(&self, _: bool) -> Result<(), BlockError> {
        if self.info.read_only {
            return Ok(());
        }
        if self.info.features & FEATURE_FLUSH == 0 {
            return Err(BlockError::Io);
        }
        let request = block_idl::flush_request {};
        let payload = encoded(|wire| block_idl::encode_flush_request(&request, wire));
        let response = self
            .device
            .invoke_blocking(block_idl::METHOD_FLUSH, &payload, &[], &[])
            .map_err(map_client_error)?;
        check_client_response(&response)
    }
}

fn block_info(
    medium: &factory_idl::BlockMediumInfo,
    block_count: u64,
) -> Result<BlockInfo, BlockError> {
    let info = BlockInfo {
        sector_size: u32::try_from(medium.logical_block_bytes).map_err(|_| BlockError::Io)?,
        physical_sector_size: u32::try_from(medium.physical_block_bytes)
            .map_err(|_| BlockError::Io)?,
        block_count,
        max_transfer_blocks: medium.max_transfer_blocks,
        max_transfer_bytes: medium.max_transfer_bytes,
        max_in_flight: medium.max_in_flight,
        features: medium.features,
        media_generation: medium.media_generation,
        medium_id: medium.medium_id,
        read_only: medium.features & FEATURE_READ_ONLY != 0,
    };
    if info.sector_size != 512
        || info.block_count == 0
        || info.physical_sector_size < info.sector_size
        || info.max_transfer_blocks == 0
        || info.max_transfer_bytes < u64::from(info.sector_size)
        || info.max_in_flight == 0
        || info.media_generation == 0
    {
        return Err(BlockError::OutOfRange);
    }
    Ok(info)
}

fn acquire_device(
    factory: &Client,
    start_lba: u64,
    block_count: u64,
    read_only: bool,
) -> Result<Client, BlockError> {
    if block_count == 0 || start_lba.checked_add(block_count).is_none() {
        return Err(BlockError::OutOfRange);
    }
    let acquire = factory_idl::acquire_request {
        start_lba,
        block_count,
        flags: u64::from(read_only),
    };
    let payload = encoded(|wire| factory_idl::encode_acquire_request(&acquire, wire));
    let mut response = factory
        .invoke_blocking(factory_idl::METHOD_ACQUIRE, &payload, &[], &[])
        .map_err(map_client_error)?;
    if let Err(error) = check_client_response(&response) {
        log::error!(
            "BlockDeviceFactory.acquire rejected start_lba={} block_count={} protocol_error={}",
            start_lba,
            block_count,
            response.protocol_error
        );
        return Err(error);
    }
    let acquired = factory_idl::decode_acquire_response(&response.payload).map_err(|error| {
        log::error!("BlockDeviceFactory.acquire response decode failed: {error:?}");
        BlockError::Io
    })?;
    let lease = response.take_resource(acquired.device).ok_or_else(|| {
        log::error!("BlockDeviceFactory.acquire response omitted device resource");
        BlockError::Io
    })?;
    Client::from_resource(lease, &block_idl::protocol_descriptor()).map_err(map_client_error)
}

struct State {
    service: FatService<RemoteBlockIo>,
}

struct FatServiceContext<'a> {
    request: &'a Request,
    server: &'a mut Server,
}

fn rpc_failure(protocol_error: i64) -> RpcOutcome {
    RpcOutcome {
        execution: 0,
        reason: 0,
        protocol_error,
    }
}

fn errno_failure(errno: i32) -> RpcOutcome {
    rpc_failure(-i64::from(errno))
}

fn filesystem_failure(error: FsError) -> RpcOutcome {
    errno_failure(error.errno.to_i32())
}

fn validate_directory_bulk(context: &FatServiceContext<'_>) -> Result<(), RpcOutcome> {
    if context.request.bulk.is_empty() {
        Ok(())
    } else {
        Err(errno_failure(22))
    }
}

macro_rules! unsupported_directory_method {
    ($name:ident, $request:ty, $response:ty, $errno:expr) => {
        async fn $name<'s>(
            &'s mut self,
            context: &mut FatServiceContext<'_>,
            _request: $request,
        ) -> Result<RpcMethodReply<$response, Self::Resource>, RpcOutcome> {
            validate_directory_bulk(context)?;
            Err(rpc_failure($errno))
        }
    };
}

macro_rules! unsupported_file_method {
    ($name:ident, $request:ty, $response:ty, $bulk:expr) => {
        async fn $name<'s>(
            &'s mut self,
            context: &mut FatServiceContext<'_>,
            _request: $request,
        ) -> Result<RpcMethodReply<$response, Self::Resource>, RpcOutcome> {
            file_resource(context.request).map_err(errno_failure)?;
            if !$bulk && !context.request.bulk.is_empty() {
                return Err(errno_failure(22));
            }
            Err(rpc_failure(-38))
        }
    };
}

impl<'context, 'state> directory::DirectoryServiceKitHandler<FatServiceContext<'context>>
    for FatHandler<'state>
{
    type Resource = EndpointResource;

    async fn open<'s>(
        &'s mut self,
        context: &mut FatServiceContext<'context>,
        value: directory::open_request<'_>,
    ) -> Result<RpcMethodReply<directory::open_response, Self::Resource>, RpcOutcome> {
        validate_directory_bulk(context)?;
        let name = path(value.path).map_err(errno_failure)?;
        let lookup_result = self.state.service.lookup(&name);
        lookup_result.map_err(filesystem_failure)?;
        let endpoint = context
            .server
            .create_endpoint(
                &file::protocol_descriptor(),
                0,
                file::PROTOCOL_SCOPE,
                HOST_RIGHTS,
                file::validate_request_transport_resources,
            )
            .map_err(|_| errno_failure(12))?;
        self.state.service.open_description_with_id(
            endpoint.descriptor().resource_id,
            name,
            value.mode,
        );
        let mut reply = RpcMethodReply::new(directory::open_response {
            object: ResourceSlot::new(0).expect("resource slot zero is valid"),
        });
        reply.resources.push(endpoint);
        Ok(reply)
    }

    async fn list<'s>(
        &'s mut self,
        _context: &mut FatServiceContext<'context>,
        _request: directory::list_request,
    ) -> Result<RpcMethodReply<directory::list_response, Self::Resource>, RpcOutcome> {
        Err(rpc_failure(-38))
    }

    async fn stat<'s>(
        &'s mut self,
        _context: &mut FatServiceContext<'context>,
        _request: directory::stat_request,
    ) -> Result<RpcMethodReply<directory::stat_response, Self::Resource>, RpcOutcome> {
        validate_directory_bulk(_context)?;
        let stat = self.state.service.lookup("/").map_err(filesystem_failure)?;
        Ok(RpcMethodReply::new(directory::stat_response {
            value: stat_value(stat, self.state.service.device_id()),
        }))
    }

    async fn create<'s>(
        &'s mut self,
        _context: &mut FatServiceContext<'context>,
        value: directory::create_request<'_>,
    ) -> Result<RpcMethodReply<directory::create_response, Self::Resource>, RpcOutcome> {
        validate_directory_bulk(_context)?;
        let name = path(value.path).map_err(errno_failure)?;
        if value.flags & 1 != 0 {
            self.state
                .service
                .mkdir(&name)
                .map_err(filesystem_failure)?;
        } else {
            self.state
                .service
                .create_file(&name)
                .map_err(filesystem_failure)?;
        }
        Ok(RpcMethodReply::new(directory::create_response {}))
    }

    async fn remove<'s>(
        &'s mut self,
        _context: &mut FatServiceContext<'context>,
        value: directory::remove_request<'_>,
    ) -> Result<RpcMethodReply<directory::remove_response, Self::Resource>, RpcOutcome> {
        validate_directory_bulk(_context)?;
        let name = path(value.path).map_err(errno_failure)?;
        if value.mode & 1 != 0 {
            self.state
                .service
                .rmdir(&name)
                .map_err(filesystem_failure)?;
        } else {
            if self.state.service.has_open_path(&name) {
                return Err(errno_failure(16));
            }
            self.state
                .service
                .unlink(&name)
                .map_err(filesystem_failure)?;
        }
        Ok(RpcMethodReply::new(directory::remove_response {}))
    }

    unsupported_directory_method!(
        path,
        directory::path_request,
        directory::path_response<'s>,
        -38
    );

    async fn access<'s>(
        &'s mut self,
        _context: &mut FatServiceContext<'context>,
        value: directory::access_request<'_>,
    ) -> Result<RpcMethodReply<directory::access_response, Self::Resource>, RpcOutcome> {
        validate_directory_bulk(_context)?;
        let name = path(value.path).map_err(errno_failure)?;
        self.state
            .service
            .access(&name, value.mode as u32)
            .map_err(filesystem_failure)?;
        Ok(RpcMethodReply::new(directory::access_response {}))
    }

    async fn rename<'s>(
        &'s mut self,
        _context: &mut FatServiceContext<'context>,
        value: directory::rename_request<'_>,
    ) -> Result<RpcMethodReply<directory::rename_response, Self::Resource>, RpcOutcome> {
        validate_directory_bulk(_context)?;
        let first = path(value.first).map_err(errno_failure)?;
        let second = path(value.second).map_err(errno_failure)?;
        self.state
            .service
            .rename(&first, &second)
            .map_err(filesystem_failure)?;
        self.state.service.rewrite_open_paths(&first, &second);
        Ok(RpcMethodReply::new(directory::rename_response {}))
    }

    unsupported_directory_method!(
        link,
        directory::link_request<'_>,
        directory::link_response,
        -95
    );
    unsupported_directory_method!(
        symlink,
        directory::symlink_request<'_>,
        directory::symlink_response,
        -95
    );
    unsupported_directory_method!(
        readlink,
        directory::readlink_request<'_>,
        directory::readlink_response<'s>,
        -95
    );
    unsupported_directory_method!(
        set_current,
        directory::set_current_request,
        directory::set_current_response,
        -38
    );
    unsupported_directory_method!(
        set_root,
        directory::set_root_request,
        directory::set_root_response,
        -38
    );

    async fn clone_binding<'s>(
        &'s mut self,
        context: &mut FatServiceContext<'context>,
        _request: directory::clone_binding_request,
    ) -> Result<RpcMethodReply<directory::clone_binding_response, Self::Resource>, RpcOutcome> {
        validate_directory_bulk(context)?;
        let endpoint = context
            .server
            .create_endpoint(
                &directory::protocol_descriptor(),
                0,
                directory::PROTOCOL_SCOPE,
                HOST_RIGHTS,
                directory::validate_request_transport_resources,
            )
            .map_err(|_| errno_failure(12))?;
        self.state.service.open_description_with_id(
            endpoint.descriptor().resource_id,
            "/".to_owned(),
            0,
        );
        let mut reply = RpcMethodReply::new(directory::clone_binding_response {
            directory: ResourceSlot::new(0).expect("resource slot zero is valid"),
        });
        reply.resources.push(endpoint);
        Ok(reply)
    }

    async fn clone_scoped<'s>(
        &'s mut self,
        context: &mut FatServiceContext<'context>,
        request: directory::clone_scoped_request,
    ) -> Result<RpcMethodReply<directory::clone_scoped_response, Self::Resource>, RpcOutcome> {
        if request.scope_flags & !7 != 0 {
            return Err(errno_failure(22));
        }
        let cloned = self
            .clone_binding(context, directory::clone_binding_request {})
            .await?;
        let mut reply = RpcMethodReply::new(directory::clone_scoped_response {
            directory: cloned.response.directory,
        });
        reply.resources = cloned.resources;
        Ok(reply)
    }

    async fn set_metadata<'s>(
        &'s mut self,
        context: &mut FatServiceContext<'context>,
        request: directory::set_metadata_request<'_>,
    ) -> Result<RpcMethodReply<directory::set_metadata_response, Self::Resource>, RpcOutcome> {
        validate_directory_bulk(context)?;
        if request.flags & !1 != 0 {
            return Err(errno_failure(22));
        }
        let name = path(request.path).map_err(errno_failure)?;
        let u = request.update;
        self.state
            .service
            .set_metadata(
                &name,
                u.mask,
                u.mode,
                (u.access_seconds, u.access_nanoseconds),
                (u.modify_seconds, u.modify_nanoseconds),
            )
            .map_err(filesystem_failure)?;
        Ok(RpcMethodReply::new(directory::set_metadata_response {}))
    }

    async fn stat_node<'s>(
        &'s mut self,
        _context: &mut FatServiceContext<'context>,
        value: directory::stat_node_request<'_>,
    ) -> Result<RpcMethodReply<directory::stat_node_response, Self::Resource>, RpcOutcome> {
        validate_directory_bulk(_context)?;
        let name = path(value.path).map_err(errno_failure)?;
        let stat = self
            .state
            .service
            .lookup(&name)
            .map_err(filesystem_failure)?;
        Ok(RpcMethodReply::new(directory::stat_node_response {
            value: stat_value(stat, self.state.service.device_id()),
        }))
    }

    async fn sync<'s>(
        &'s mut self,
        _context: &mut FatServiceContext<'context>,
        _request: directory::sync_request,
    ) -> Result<RpcMethodReply<directory::sync_response, Self::Resource>, RpcOutcome> {
        validate_directory_bulk(_context)?;
        self.state.service.sync(true).map_err(filesystem_failure)?;
        Ok(RpcMethodReply::new(directory::sync_response {}))
    }

    unsupported_directory_method!(
        rename_at,
        directory::rename_at_request<'_>,
        directory::rename_at_response,
        -38
    );
    unsupported_directory_method!(
        link_at,
        directory::link_at_request<'_>,
        directory::link_at_response,
        -38
    );
}

impl<'context, 'state> file::FileServiceKitHandler<FatServiceContext<'context>>
    for FatHandler<'state>
{
    type Resource = EndpointResource;

    async fn set_metadata<'s>(
        &'s mut self,
        context: &mut FatServiceContext<'context>,
        request: file::set_metadata_request,
    ) -> Result<RpcMethodReply<file::set_metadata_response, Self::Resource>, RpcOutcome> {
        let resource = file_resource(context.request).map_err(errno_failure)?;
        let name = &self
            .state
            .service
            .description(resource)
            .ok_or_else(|| errno_failure(9))?
            .path;
        let u = request.update;
        self.state
            .service
            .set_metadata(
                name,
                u.mask,
                u.mode,
                (u.access_seconds, u.access_nanoseconds),
                (u.modify_seconds, u.modify_nanoseconds),
            )
            .map_err(filesystem_failure)?;
        Ok(RpcMethodReply::new(file::set_metadata_response {}))
    }

    async fn flock<'s>(
        &'s mut self,
        context: &mut FatServiceContext<'context>,
        request: file::flock_request,
    ) -> Result<RpcMethodReply<file::flock_response, Self::Resource>, RpcOutcome> {
        let resource = file_resource(context.request).map_err(errno_failure)?;
        let outcome = self
            .state
            .service
            .flock(resource, request.operation, request.flags, 0)
            .map_err(filesystem_failure)?;
        match outcome {
            LockRequestOutcome::Granted => {
                let _ = self.state.service.flush_lock_grants();
                Ok(RpcMethodReply::new(file::flock_response {}))
            }
            LockRequestOutcome::WouldBlock => Err(rpc_failure(-11)),
            LockRequestOutcome::Queued { request_id } => {
                let _ = self.state.service.cancel_flock(resource, request_id);
                Err(rpc_failure(-11))
            }
        }
    }

    async fn pread<'s>(
        &'s mut self,
        context: &mut FatServiceContext<'context>,
        value: file::pread_request,
    ) -> Result<RpcMethodReply<file::pread_response, Self::Resource>, RpcOutcome> {
        let request = context.request;
        let resource = file_resource(request).map_err(errno_failure)?;
        let (name, _) = self
            .state
            .service
            .description(resource)
            .map(|description| (description.path.clone(), description.offset))
            .ok_or_else(|| errno_failure(9))?;
        let size = checked_size(value.size).map_err(errno_failure)?;
        let count = if size == 0 {
            0
        } else {
            if !request.validate_memory(value.buffer, false) {
                return Err(errno_failure(13));
            }
            region_outcome(request.with_write_memory(value.buffer, 0, size, |data| {
                self.state
                    .service
                    .read_at(&name, value.offset.max(0) as u64, data)
                    .map_err(domain_error)
            }))
            .map_err(errno_failure)?
        };
        Ok(RpcMethodReply::new(file::pread_response {
            count: count as u64,
        }))
    }

    async fn pwrite<'s>(
        &'s mut self,
        context: &mut FatServiceContext<'context>,
        value: file::pwrite_request,
    ) -> Result<RpcMethodReply<file::pwrite_response, Self::Resource>, RpcOutcome> {
        let request = context.request;
        let resource = file_resource(request).map_err(errno_failure)?;
        let (name, _) = self
            .state
            .service
            .description(resource)
            .map(|description| (description.path.clone(), description.offset))
            .ok_or_else(|| errno_failure(9))?;
        let size = checked_size(value.size).map_err(errno_failure)?;
        let count = if size == 0 {
            0
        } else {
            if !request.validate_memory(value.buffer, true) {
                return Err(errno_failure(13));
            }
            region_outcome(request.with_read_memory(value.buffer, 0, size, |data| {
                self.state
                    .service
                    .write_at(&name, value.offset.max(0) as u64, data)
                    .map_err(domain_error)
            }))
            .map_err(errno_failure)?
        };
        Ok(RpcMethodReply::new(file::pwrite_response {
            count: count as u64,
        }))
    }

    unsupported_file_method!(seek, file::seek_request, file::seek_response, false);
    unsupported_file_method!(
        register_region,
        file::register_region_request,
        file::register_region_response,
        false
    );
    unsupported_file_method!(
        unregister_region,
        file::unregister_region_request,
        file::unregister_region_response,
        false
    );
    unsupported_file_method!(
        pread_registered,
        file::pread_registered_request,
        file::pread_registered_response,
        false
    );
    unsupported_file_method!(
        pwrite_registered,
        file::pwrite_registered_request,
        file::pwrite_registered_response,
        false
    );

    async fn stat<'s>(
        &'s mut self,
        context: &mut FatServiceContext<'context>,
        _request: file::stat_request,
    ) -> Result<RpcMethodReply<file::stat_response, Self::Resource>, RpcOutcome> {
        if !context.request.bulk.is_empty() {
            return Err(errno_failure(22));
        }
        let resource = file_resource(context.request).map_err(errno_failure)?;
        let (name, _) = self
            .state
            .service
            .description(resource)
            .map(|description| (description.path.clone(), description.offset))
            .ok_or_else(|| errno_failure(9))?;
        let stat = self
            .state
            .service
            .lookup(&name)
            .map_err(filesystem_failure)?;
        Ok(RpcMethodReply::new(file::stat_response {
            value: file_stat(stat, self.state.service.device_id()),
        }))
    }

    async fn sync<'s>(
        &'s mut self,
        context: &mut FatServiceContext<'context>,
        _request: file::sync_request,
    ) -> Result<RpcMethodReply<file::sync_response, Self::Resource>, RpcOutcome> {
        file_resource(context.request).map_err(errno_failure)?;
        if !context.request.bulk.is_empty() {
            return Err(errno_failure(22));
        }
        self.state.service.sync(true).map_err(filesystem_failure)?;
        Ok(RpcMethodReply::new(file::sync_response {}))
    }

    async fn truncate<'s>(
        &'s mut self,
        context: &mut FatServiceContext<'context>,
        value: file::truncate_request,
    ) -> Result<RpcMethodReply<file::truncate_response, Self::Resource>, RpcOutcome> {
        if !context.request.bulk.is_empty() {
            return Err(errno_failure(22));
        }
        let resource = file_resource(context.request).map_err(errno_failure)?;
        let name = self
            .state
            .service
            .description(resource)
            .map(|description| description.path.clone())
            .ok_or_else(|| errno_failure(9))?;
        self.state
            .service
            .truncate_to(&name, value.length)
            .map_err(filesystem_failure)?;
        Ok(RpcMethodReply::new(file::truncate_response {}))
    }

    unsupported_file_method!(
        allocate,
        file::allocate_request,
        file::allocate_response,
        false
    );
    unsupported_file_method!(
        get_flags,
        file::get_flags_request,
        file::get_flags_response,
        false
    );
    unsupported_file_method!(
        set_flags,
        file::set_flags_request,
        file::set_flags_response,
        false
    );
    unsupported_file_method!(
        device_control,
        file::device_control_request,
        file::device_control_response,
        true
    );

    async fn read<'s>(
        &'s mut self,
        context: &mut FatServiceContext<'context>,
        value: file::read_request,
    ) -> Result<RpcMethodReply<file::read_response, Self::Resource>, RpcOutcome> {
        let request = context.request;
        let resource = file_resource(request).map_err(errno_failure)?;
        let (name, offset) = self
            .state
            .service
            .description(resource)
            .map(|description| (description.path.clone(), description.offset))
            .ok_or_else(|| errno_failure(9))?;
        let size = checked_size(value.size).map_err(errno_failure)?;
        let count = if size == 0 {
            0
        } else {
            if !request.validate_memory(value.buffer, false) {
                return Err(errno_failure(13));
            }
            region_outcome(request.with_write_memory(value.buffer, 0, size, |data| {
                self.state
                    .service
                    .read_at(&name, offset.max(0) as u64, data)
                    .map_err(domain_error)
            }))
            .map_err(errno_failure)?
        };
        self.state
            .service
            .set_offset(resource, offset.saturating_add(count as i64));
        Ok(RpcMethodReply::new(file::read_response {
            count: count as u64,
        }))
    }

    async fn write<'s>(
        &'s mut self,
        context: &mut FatServiceContext<'context>,
        value: file::write_request,
    ) -> Result<RpcMethodReply<file::write_response, Self::Resource>, RpcOutcome> {
        let request = context.request;
        let resource = file_resource(request).map_err(errno_failure)?;
        let (name, offset) = self
            .state
            .service
            .description(resource)
            .map(|description| (description.path.clone(), description.offset))
            .ok_or_else(|| errno_failure(9))?;
        let size = checked_size(value.size).map_err(errno_failure)?;
        let count = if size == 0 {
            0
        } else {
            if !request.validate_memory(value.buffer, true) {
                return Err(errno_failure(13));
            }
            region_outcome(request.with_read_memory(value.buffer, 0, size, |data| {
                self.state
                    .service
                    .write_at(&name, offset.max(0) as u64, data)
                    .map_err(domain_error)
            }))
            .map_err(errno_failure)?
        };
        self.state
            .service
            .set_offset(resource, offset.saturating_add(count as i64));
        Ok(RpcMethodReply::new(file::write_response {
            count: count as u64,
        }))
    }

    unsupported_file_method!(preadv, file::preadv_request, file::preadv_response, true);
    unsupported_file_method!(pwritev, file::pwritev_request, file::pwritev_response, true);
    unsupported_file_method!(readv, file::readv_request, file::readv_response, true);
    unsupported_file_method!(writev, file::writev_request, file::writev_response, true);
    unsupported_file_method!(
        materialize,
        file::materialize_request,
        file::materialize_response,
        false
    );
}

fn checked_size(size: u64) -> Result<usize, i32> {
    if size > MAX_FILE_TRANSFER {
        return Err(22);
    }
    usize::try_from(size).map_err(|_| 22)
}

/// Errno for a region-mapping failure.  A caller that did not grant the
/// direction this operation needs is reported as EACCES; anything else is an
/// unmappable or out-of-range window, which is EIO.
fn region_failure(error: ServerError) -> i32 {
    match error {
        ServerError::Status(sys::STATUS_ACCESS_DENIED) => 13,
        _ => 5,
    }
}

/// Unwrap the region-mapping outcome and the filesystem outcome the callback
/// returned.  Both nested error carriers are flattened into one errno so the
/// dispatch arms stay uniform.
fn region_outcome<T>(result: Result<Result<T, i64>, ServerError>) -> Result<T, i32> {
    match result {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(domain)) => Err((-domain) as i32),
        Err(error) => Err(region_failure(error)),
    }
}

/// Domain error for a filesystem failure reported through a region callback.
fn domain_error(error: FsError) -> i64 {
    -i64::from(error.errno.to_i32())
}

fn file_resource(request: &Request) -> Result<u64, i32> {
    let resource = if let Some(target) = request.target {
        // A migrated bulk method names its region in slot 0; more than one
        // resource on an endpoint request is malformed.
        if request.resources.len() > 1 {
            return Err(22);
        }
        target
    } else {
        if request.resources.len() != 1 {
            return Err(22);
        }
        request.resources[0]
    };
    if resource.resource_id == 0
        || (resource.scope != file::PROTOCOL_SCOPE && resource.scope != directory::PROTOCOL_SCOPE)
        || !request.validate_resource(resource)
    {
        return Err(13);
    }
    Ok(resource.resource_id)
}

async fn service(context: Context) -> i64 {
    let directory = context.service_directory();
    let block = match RemoteBlockIo::acquire(&directory).await {
        Ok(block) => block,
        Err(error) => {
            log::error!("block service acquire failed: {error:?}");
            return 1;
        }
    };
    let format_requested = context.has_flag("--format");
    let worker = match if format_requested {
        FatWorker::format(block)
    } else {
        FatWorker::mount(block)
    } {
        Ok(worker) => worker,
        Err(error) => {
            if format_requested {
                log::error!("FAT volume format failed: {error:?}");
            } else {
                log::error!(
                    "FAT volume mount failed (format is an explicit offline operation): {error:?}"
                );
            }
            return 1;
        }
    };
    if !worker.is_fat32() {
        log::error!("system root must be FAT32; refusing non-FAT32 media");
        return 1;
    }
    if format_requested {
        log::info!("FAT volume formatted and mounted device={}", worker.dev());
    } else {
        log::info!(
            "existing FAT volume mounted device={} read_only={}",
            worker.dev(),
            worker.is_read_only()
        );
    }

    let mut server = match Server::publish(
        &directory,
        servicekit::uri::FS_EXFAT,
        &directory::protocol_descriptor(),
        directory::validate_request_transport_resources,
    )
    .await
    {
        Ok(server) => server,
        Err(error) => {
            log::error!("publish exfat service failed: {error:?}");
            return 1;
        }
    };
    let mut state = State {
        service: FatService::new(worker),
    };
    log::info!("ready service={}", servicekit::uri::FS_EXFAT);

    let mut handler = FatHandler { state: &mut state };
    // The loop, admission and peer-fault policy come from servicekit; the
    // handler adds only the FAT service's own dispatch.
    let status = server.serve(&mut handler).await;
    status as i64
}

/// exfatd's per-request work.
struct FatHandler<'a> {
    state: &'a mut State,
}

impl ServeHandler for FatHandler<'_> {
    async fn handle(&mut self, server: &mut Server, request: Request) {
        // fatfs and the synchronous BlockClient contract may perform real I/O.
        // Keep that work off the Tokio worker that drives servicekit; otherwise
        // one slow medium operation can starve service discovery and the
        // reactor itself.
        let protocol_uuid = request.protocol_uuid;
        let dispatched = {
            let rpc_request = request.rpc_request();
            let mut context = FatServiceContext {
                request: &request,
                server,
            };
            tokio::task::block_in_place(|| {
                let runtime = tokio::runtime::Handle::current();
                runtime.block_on(async {
                    if protocol_uuid == directory::PROTOCOL_UUID {
                        directory::dispatch_servicekit(&rpc_request, &mut context, self).await
                    } else if protocol_uuid == file::PROTOCOL_UUID {
                        file::dispatch_servicekit(&rpc_request, &mut context, self).await
                    } else {
                        naos_idl::transport::RpcDispatchResult::failure(rpc_request.method_id, -71)
                    }
                })
            })
        };
        if let Err(error) = server.respond_dispatch(request, dispatched).await {
            log::debug!("exfat service response failed: {error:?}");
        }
        tokio::task::yield_now().await;
    }
}

#[cfg(target_os = "naos")]
async fn native_service(context: Context) -> i64 {
    let directory = context.service_directory();
    let block = match RemoteBlockIo::acquire(&directory).await {
        Ok(block) => block,
        Err(error) => {
            log::error!("block service acquire failed: {error:?}");
            return 1;
        }
    };
    let worker = match FatWorker::mount(block.clone()) {
        Ok(worker) => worker,
        Err(error) => {
            log::error!(
                "FAT volume mount failed (format is an explicit offline operation): {error:?}"
            );
            return 1;
        }
    };
    if !worker.is_fat32() {
        log::error!("system root must be FAT32; refusing non-FAT32 media");
        return 1;
    }

    // The worker itself is the mount manager client. It acquires an
    // authorized PCI block lease, reserves the namespace root through vfsd,
    // and only then asks the ticket to publish the worker root. No root route
    // is advertised before this transaction reaches its commit point.
    let admin = match Client::connect_with_rights(
        &directory,
        servicekit::uri::FS_VFS_ADMIN,
        &vfs::protocol_descriptor(),
        sys::PROTOCOL_RIGHT_INVOKE | sys::VFS_RIGHT_MOUNT,
    )
    .await
    {
        Ok(client) => client,
        Err(error) => {
            log::error!("vfs mount authority unavailable: {error:?}");
            return 1;
        }
    };
    let request = vfs::prepare_mount_request {
        target_size: 1,
        target: b"/",
        flags: u64::from(worker.is_read_only()),
    };
    let mut request_wire = vec![0_u8; 256];
    let request_bytes = match vfs::encode_prepare_mount_request(&request, &mut request_wire) {
        Ok(bytes) => bytes,
        Err(error) => {
            log::error!("prepare_mount encoding failed: {error:?}");
            return 1;
        }
    };
    let mut prepared = match admin
        .invoke(
            vfs::METHOD_PREPARE_MOUNT,
            &request_wire[..request_bytes],
            &[],
            &[],
        )
        .await
    {
        Ok(response) => response,
        Err(error) => {
            log::error!("prepare_mount request failed: {error:?}");
            return 1;
        }
    };
    if !prepared.is_success() {
        log::error!(
            "prepare_mount rejected protocol_error={}",
            prepared.protocol_error
        );
        return 1;
    }
    let prepared_value = match vfs::decode_prepare_mount_response(&prepared.payload) {
        Ok(value) => value,
        Err(error) => {
            log::error!("prepare_mount response malformed: {error:?}");
            return 1;
        }
    };
    let control = match prepared.take_resource(prepared_value.control) {
        Some(resource) => resource,
        None => {
            log::error!("prepare_mount response omitted MountControl");
            return 1;
        }
    };
    let ticket = match prepared.take_resource(prepared_value.ticket) {
        Some(resource) => resource,
        None => {
            log::error!("prepare_mount response omitted MountTicket");
            return 1;
        }
    };
    let control_descriptor = control.descriptor();
    if control_descriptor.binding != sys::BINDING_SERVER_END
        || control_descriptor.scope != 21
        || control_descriptor.rights & sys::RIGHT_TRANSFER == 0
    {
        log::error!("prepare_mount returned invalid MountControl descriptor");
        return 1;
    }
    let ticket_descriptor = ticket.descriptor();
    if ticket_descriptor.binding != sys::BINDING_CLIENT_END
        || ticket_descriptor.scope != mount_ticket::PROTOCOL_SCOPE
        || ticket_descriptor.rights & sys::RIGHT_TRANSFER == 0
    {
        log::error!("prepare_mount returned invalid MountTicket descriptor");
        return 1;
    }
    let control = match control.into_owned_handle() {
        Ok(handle) => handle,
        Err(error) => {
            log::error!("MountControl ownership transfer failed: {error:?}");
            return 1;
        }
    };
    let ticket = match Client::from_resource(ticket, &mount_ticket::protocol_descriptor()) {
        Ok(client) => client,
        Err(error) => {
            log::error!("MountTicket adoption failed: {error:?}");
            return 1;
        }
    };
    let mut mount_server = unsafe { MountControlServer::from_raw(control.into_raw()) };
    mount_server.install_worker(worker);

    let mut fs_type = [0_u8; 32];
    fs_type[..5].copy_from_slice(b"exfat");
    let commit_request = mount_ticket::commit_request {
        root_node: 1,
        root_generation: 1,
        fs_type_len: 5,
        fs_type,
    };
    let mut commit_wire = [0_u8; 128];
    let commit_bytes = match mount_ticket::encode_commit_request(&commit_request, &mut commit_wire)
    {
        Ok(bytes) => bytes,
        Err(error) => {
            log::error!("MountTicket commit encoding failed: {error:?}");
            return 1;
        }
    };
    let mut commit = Box::pin(ticket.invoke(
        mount_ticket::METHOD_COMMIT,
        &commit_wire[..commit_bytes],
        &[],
        &[],
    ));
    let block_closed = block.device.wait_peer_closed();
    tokio::pin!(block_closed);
    let mut readiness = servicekit::ReadinessSet::new();
    let mount_info = loop {
        let handles = mount_server.wait_handles();
        if let Err(status) = readiness.refresh(&handles) {
            log::error!("MountControl readiness registration failed: {status}");
            return 1;
        }
        let outcome = tokio::select! {
            biased;
            closed = &mut block_closed => {
                log::error!("system block lease lost before mount commit: {closed:?}");
                return 1;
            }
            response = &mut commit => Some(response),
            ready = readiness.wait(None) => {
                match ready {
                    Ok(event) => {
                        if let Err(status) = mount_server.serve_once() {
                            log::error!("MountControl service failed: {status}");
                            return 1;
                        }
                        readiness.clear(event.index);
                    }
                    Err(status) => {
                        log::error!("MountControl readiness failed: {status}");
                        return 1;
                    }
                }
                None
            }
        };
        let Some(response) = outcome else {
            continue;
        };
        let mut response = match response {
            Ok(response) => response,
            Err(error) => {
                log::error!("MountTicket commit request failed: {error:?}");
                return 1;
            }
        };
        if !response.is_success() {
            log::error!(
                "MountTicket commit rejected protocol_error={}",
                response.protocol_error
            );
            return 1;
        }
        break match mount_ticket::decode_commit_response(&response.payload) {
            Ok(value) => value.value,
            Err(error) => {
                log::error!("MountTicket commit response malformed: {error:?}");
                return 1;
            }
        };
    };
    log::info!(
        "mount committed mount={} generation={} device={}",
        mount_info.mount_id,
        mount_info.backend_generation,
        mount_info.device_id
    );

    let listener = match publish_listener(
        context.service_directory_handle(),
        servicekit::uri::FS_EXFAT,
        &directory::protocol_descriptor(),
    ) {
        Ok(listener) => listener,
        Err(status) => {
            log::error!("publish exfat service failed: {status}");
            return 1;
        }
    };
    log::info!("ready service={}", servicekit::uri::FS_EXFAT);
    let (pressure_tx, mut pressure_rx) =
        tokio::sync::watch::channel(servicekit::managed_boot::MemoryPressureLevel::Normal);
    if let Ok(dir_dup) = servicekit::managed_boot::duplicate(context.service_directory_handle()) {
        let dir_ep = std::sync::Arc::new(servicekit::managed_boot::endpoint(dir_dup));
        tokio::spawn(servicekit::managed_boot::watch_memory_pressure(
            dir_ep,
            move |level| {
                let _ = pressure_tx.send(level);
            },
        ));
    }
    loop {
        let mut handles = mount_server.wait_handles();
        handles.push(listener.get());
        if let Err(status) = readiness.refresh(&handles) {
            log::error!("exfat service readiness registration failed: {status}");
            return 1;
        }
        let ready = tokio::select! {
            biased;
            closed = &mut block_closed => {
                log::error!("system block lease lost with an active mount: {closed:?}");
                return 1;
            }
            changed = pressure_rx.changed() => {
                if changed.is_ok() {
                    let level = *pressure_rx.borrow_and_update();
                    if level != servicekit::managed_boot::MemoryPressureLevel::Normal {
                        let critical = level == servicekit::managed_boot::MemoryPressureLevel::Critical;
                        let (freed_bytes, evicted_dirs) = mount_server.trim_caches(critical);
                        log::info!(
                            "exfatd: memory pressure={level:?}; trimmed read_cache_bytes={freed_bytes} dir_entries={evicted_dirs}"
                        );
                    }
                }
                continue;
            }
            event = readiness.wait(None) => event,
        };
        let event = match ready {
            Ok(event) => event,
            Err(status) => {
                log::error!("exfat service readiness failed: {status}");
                return 1;
            }
        };
        if event.index + 1 == handles.len() {
            loop {
                match accept_listener(&listener) {
                    Ok(endpoint) => mount_server.add_directory_endpoint(endpoint),
                    Err(naos_idl::CallError::Status(status))
                        if status == sys::STATUS_WOULD_BLOCK =>
                    {
                        break;
                    }
                    Err(error) => {
                        log::error!("exfat listener accept failed: {error:?}");
                        return 1;
                    }
                }
            }
        }
        if let Err(status) = mount_server.serve_once() {
            log::error!("exfat worker service failed: {status}");
            return 1;
        }
        readiness.clear(event.index);
    }
}

#[cfg(target_os = "linux")]
pub async fn run(context: Context) -> i64 {
    service(context).await
}

#[cfg(target_os = "naos")]
pub async fn run(context: Context) -> i64 {
    native_service(context).await
}
