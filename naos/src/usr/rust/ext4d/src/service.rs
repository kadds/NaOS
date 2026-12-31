//! Multi-disk, multi-partition ext4d service entrypoint
//! (doc/USERSPACE_EXT4_ADR.md §6).
//!
//! Supported CLI options:
//! - `--uuid <ext4-uuid>`
//! - `--label <volume-label>`
//! - `--pci <seg:bus:dev.fn>` + optional `--part <n|raw>`
//! - `--block-uri <naos://service/block/...>`
//! - `--mount <target-path>` (default: `/data`)
//! - `--ro`
//! - `--sync-mode <relaxed|strict>` (default: `relaxed`)
//! - `--service-uri <naos://service/fs/ext4/...>`

use std::sync::Arc;
use std::vec::Vec;

use ext4d::block::{BlockClient, BlockError, BlockInfo, FEATURE_FLUSH, FEATURE_READ_ONLY};
use ext4d::block_adapter::SyncMode;
use ext4d::partition::{
    Partition, is_protective_gpt_mbr, parse_gpt_linux_partitions, parse_mbr_linux_partitions,
    probe_ext4_superblock,
};
use naos_idl::block_device as block_idl;
use naos_idl::block_device_factory as factory_idl;
use naos_idl::pci_block_device_catalog as catalog_idl;
use naos_idl::{CodecError, ResourceSlot};
use servicekit::Context;
use servicekit::client::{Client, ClientError, Response};
use servicekit::memory::{MemoryDirection, MemoryObject};
use servicekit::sys;

#[cfg(target_os = "naos")]
use ext4d::mount_control::MountControlServer;
#[cfg(target_os = "naos")]
use ext4d::worker::{DEFAULT_CACHE_BLOCKS, Ext4Worker};
#[cfg(target_os = "naos")]
use naos_idl::{directory, mount_ticket, vfs};
#[cfg(target_os = "naos")]
use servicekit::{accept_listener, publish_listener};

const WIRE_BYTES: usize = 65_536;
const WIRE_SEED_BYTES: usize = 64;

#[derive(Clone, Debug)]
enum VolumeSelector {
    Uuid(String),
    Label(String),
    Pci {
        segment: u32,
        bus: u32,
        device: u32,
        function: u32,
        part: Option<u32>,
        raw: bool,
    },
    BlockUri {
        uri: String,
        part: Option<u32>,
        raw: bool,
    },
    /// Fallback: match a unique ext4 partition across all PCI block devices.
    AutoUnique,
}

#[derive(Clone, Debug)]
struct ServiceConfig {
    selector: VolumeSelector,
    mount_point: String,
    read_only: bool,
    sync_mode: SyncMode,
    service_uri: Option<String>,
}

fn parse_pci_addr(raw: &str) -> Option<(u32, u32, u32, u32)> {
    // Format: seg:bus:dev.fn (hex)
    let (seg_bus, dev_fn) = raw.rsplit_once(':')?;
    let (seg, bus) = seg_bus.split_once(':')?;
    let (dev, func) = dev_fn.split_once('.')?;
    Some((
        u32::from_str_radix(seg, 16).ok()?,
        u32::from_str_radix(bus, 16).ok()?,
        u32::from_str_radix(dev, 16).ok()?,
        u32::from_str_radix(func, 16).ok()?,
    ))
}

fn parse_config() -> Result<ServiceConfig, String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut uuid: Option<String> = None;
    let mut label: Option<String> = None;
    let mut pci: Option<(u32, u32, u32, u32)> = None;
    let mut block_uri: Option<String> = None;
    let mut part: Option<u32> = None;
    let mut raw = false;
    let mut mount_point: Option<String> = None;
    let mut read_only = false;
    let mut sync_mode = SyncMode::Relaxed;
    let mut service_uri: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--uuid" => {
                i += 1;
                uuid = Some(
                    args.get(i)
                        .ok_or("missing value for --uuid")?
                        .to_ascii_lowercase(),
                );
            }
            "--label" => {
                i += 1;
                label = Some(args.get(i).ok_or("missing value for --label")?.clone());
            }
            "--pci" => {
                i += 1;
                let s = args.get(i).ok_or("missing value for --pci")?;
                pci = Some(parse_pci_addr(s).ok_or("invalid --pci format (expected seg:bus:dev.fn)")?);
            }
            "--part" => {
                i += 1;
                let s = args.get(i).ok_or("missing value for --part")?;
                if s == "raw" {
                    raw = true;
                } else {
                    part = Some(s.parse::<u32>().map_err(|_| "invalid --part number")?);
                }
            }
            "--block-uri" => {
                i += 1;
                block_uri = Some(args.get(i).ok_or("missing value for --block-uri")?.clone());
            }
            "--mount" => {
                i += 1;
                mount_point = Some(args.get(i).ok_or("missing value for --mount")?.clone());
            }
            "--ro" => {
                read_only = true;
            }
            "--sync-mode" => {
                i += 1;
                match args.get(i).map(String::as_str) {
                    Some("relaxed") => sync_mode = SyncMode::Relaxed,
                    Some("strict") => sync_mode = SyncMode::Strict,
                    _ => return Err(String::from("invalid --sync-mode (expected relaxed|strict)")),
                }
            }
            "--service-uri" => {
                i += 1;
                service_uri = Some(args.get(i).ok_or("missing value for --service-uri")?.clone());
            }
            other => {
                return Err(format!("unknown argument: {other}"));
            }
        }
        i += 1;
    }

    let is_root_default = mount_point.is_none();
    let mount_point = mount_point.unwrap_or_else(|| String::from("/"));
    if service_uri.is_none() && (is_root_default || mount_point == "/") {
        service_uri = Some(String::from(servicekit::uri::FS_EXT4));
    }

    let selector = if let Some(u) = uuid {
        VolumeSelector::Uuid(u)
    } else if let Some(l) = label {
        VolumeSelector::Label(l)
    } else if let Some((segment, bus, device, function)) = pci {
        VolumeSelector::Pci {
            segment,
            bus,
            device,
            function,
            part,
            raw,
        }
    } else if let Some(uri) = block_uri {
        VolumeSelector::BlockUri { uri, part, raw }
    } else {
        VolumeSelector::AutoUnique
    };

    Ok(ServiceConfig {
        selector,
        mount_point,
        read_only,
        sync_mode,
        service_uri,
    })
}

fn encoded(encode: impl Fn(&mut [u8]) -> Result<usize, CodecError>) -> Vec<u8> {
    let mut wire = vec![0_u8; WIRE_SEED_BYTES];
    loop {
        match encode(&mut wire) {
            Ok(length) => {
                wire.truncate(length);
                return wire;
            }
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

fn block_info(medium: &factory_idl::BlockMediumInfo, block_count: u64) -> Result<BlockInfo, BlockError> {
    let sector_size = u32::try_from(medium.logical_block_bytes).map_err(|_| BlockError::OutOfRange)?;
    let physical_sector_size =
        u32::try_from(medium.physical_block_bytes).map_err(|_| BlockError::OutOfRange)?;
    if sector_size != 512 || block_count == 0 {
        return Err(BlockError::OutOfRange);
    }
    Ok(BlockInfo {
        sector_size,
        physical_sector_size,
        block_count,
        max_transfer_blocks: medium.max_transfer_blocks,
        max_transfer_bytes: medium.max_transfer_bytes,
        max_in_flight: medium.max_in_flight,
        features: medium.features,
        media_generation: medium.media_generation,
        medium_id: medium.medium_id,
        read_only: (medium.features & FEATURE_READ_ONLY) != 0,
    })
}

fn acquire_device(
    factory: &Client,
    start_lba: u64,
    block_count: u64,
    read_only: bool,
) -> Result<Client, BlockError> {
    let req = factory_idl::acquire_request {
        start_lba,
        block_count,
        flags: if read_only { 1 } else { 0 },
    };
    let payload = encoded(|wire| factory_idl::encode_acquire_request(&req, wire));
    let mut response = factory
        .invoke_blocking(factory_idl::METHOD_ACQUIRE, &payload, &[], &[])
        .map_err(map_client_error)?;
    check_client_response(&response)?;
    let opened =
        factory_idl::decode_acquire_response(&response.payload).map_err(|_| BlockError::Io)?;
    let resource = response
        .take_resource(opened.device)
        .ok_or(BlockError::Io)?;
    Client::from_resource(resource, &block_idl::protocol_descriptor()).map_err(map_client_error)
}

#[derive(Clone)]
struct RemoteBlockIo {
    device: Client,
    info: BlockInfo,
    region: Arc<MemoryObject>,
    region_id: Option<u32>,
}

// SAFETY: On NaOS, `servicekit::client::Client` is `!Send`/`!Sync` because its
// channel endpoint lives on the single-threaded Tokio reactor. `ext4d` runs
// `Ext4Worker` and `MountControlServer` exclusively on that single task and
// never moves or shares `RemoteBlockIo` across threads.
unsafe impl Send for RemoteBlockIo {}
unsafe impl Sync for RemoteBlockIo {}

impl RemoteBlockIo {
    fn with_device(device: Client, info: BlockInfo) -> Result<Self, BlockError> {
        let transfer_bytes = usize::try_from(info.max_transfer_bytes.min(128 * 1024))
            .map_err(|_| BlockError::OutOfRange)?;
        let window = servicekit::memory::page_aligned_size(transfer_bytes)
            .map_err(|_| BlockError::OutOfRange)?;
        let region = MemoryObject::new(window).map_err(|error| {
            log::error!("ext4d block MemoryObject allocation failed: {error:?}");
            BlockError::Io
        })?;
        region.map_persistent(window, true).map_err(|error| {
            log::error!("ext4d block MemoryObject mapping failed: {error:?}");
            BlockError::Io
        })?;
        let reg_rights = sys::MEMORY_RIGHT_READ | sys::MEMORY_RIGHT_WRITE | sys::MEMORY_RIGHT_MAP;
        let reg_req = block_idl::register_region_request {
            size: window as u64,
            rights: reg_rights,
            buffer: ResourceSlot::new(0).ok_or(BlockError::Io)?,
        };
        let reg_payload = encoded(|w| block_idl::encode_register_region_request(&reg_req, w));
        let region_id = device
            .invoke_memory_blocking(
                block_idl::METHOD_REGISTER_REGION,
                &reg_payload,
                &region,
                0,
                window as u64,
                MemoryDirection::Out,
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

    fn probe_candidates(
        factory: &Client,
        medium: &factory_idl::BlockMediumInfo,
        allow_raw: bool,
    ) -> Result<Vec<Partition>, BlockError> {
        let mut probe_info = block_info(medium, 1)?;
        probe_info.read_only = true;
        let probe_dev = acquire_device(factory, 0, 1, true)?;
        let probe = Self::with_device(probe_dev, probe_info)?;
        let mut mbr = [0u8; 512];
        probe.read(0, &mut mbr)?;
        drop(probe);

        if is_protective_gpt_mbr(&mbr) && medium.total_block_count >= 34 {
            let mut gpt_info = block_info(medium, 33)?;
            gpt_info.read_only = true;
            let gpt_dev = acquire_device(factory, 1, 33, true)?;
            let gpt_probe = Self::with_device(gpt_dev, gpt_info)?;
            let mut hdr = [0u8; 512];
            gpt_probe.read(0, &mut hdr)?;
            let mut entries = vec![0u8; 32 * 512];
            gpt_probe.read(512, &mut entries)?;
            drop(gpt_probe);
            if let Ok(parts) = parse_gpt_linux_partitions(&hdr, &entries, medium.total_block_count) {
                if !parts.is_empty() {
                    return Ok(parts);
                }
            }
        }

        if let Ok(parts) = parse_mbr_linux_partitions(&mbr, medium.total_block_count) {
            if !parts.is_empty() {
                return Ok(parts);
            }
        }

        if allow_raw && medium.total_block_count >= 8 {
            return Ok(vec![Partition {
                index: 0,
                start_lba: 0,
                sector_count: medium.total_block_count,
            }]);
        }
        Ok(Vec::new())
    }

    fn probe_ext4_at(
        factory: &Client,
        medium: &factory_idl::BlockMediumInfo,
        part: Partition,
    ) -> Option<ext4d::partition::Ext4SuperblockProbe> {
        if part.sector_count < 4 {
            return None;
        }
        let mut probe_info = block_info(medium, 4).ok()?;
        probe_info.read_only = true;
        let dev = acquire_device(factory, part.start_lba, 4, true).ok()?;
        let io = Self::with_device(dev, probe_info).ok()?;
        let mut buf = [0u8; 2048];
        io.read(0, &mut buf).ok()?;
        drop(io);
        probe_ext4_superblock(&buf[1024..2048]).ok()
    }

    async fn acquire(
        directory: &servicekit::server::ServiceDirectory,
        config: &ServiceConfig,
    ) -> Result<Self, BlockError> {
        if let VolumeSelector::BlockUri { ref uri, part, raw } = config.selector {
            let factory = Client::connect(directory, uri, &factory_idl::protocol_descriptor())
                .await
                .map_err(map_client_error)?;
            let payload = encoded(|w| factory_idl::encode_get_info_request(&factory_idl::get_info_request {}, w));
            let resp = factory
                .invoke_blocking(factory_idl::METHOD_GET_INFO, &payload, &[], &[])
                .map_err(map_client_error)?;
            check_client_response(&resp)?;
            let medium = factory_idl::decode_get_info_response(&resp.payload)
                .map_err(|_| BlockError::Io)?
                .value;
            let chosen = if raw {
                Partition {
                    index: 0,
                    start_lba: 0,
                    sector_count: medium.total_block_count,
                }
            } else {
                let parts = Self::probe_candidates(&factory, &medium, true)?;
                if let Some(idx) = part {
                    parts
                        .into_iter()
                        .find(|p| p.index == idx)
                        .ok_or(BlockError::OutOfRange)?
                } else if parts.len() == 1 {
                    parts[0]
                } else {
                    return Err(BlockError::OutOfRange);
                }
            };
            let _ = Self::probe_ext4_at(&factory, &medium, chosen).ok_or(BlockError::OutOfRange)?;
            let mut info = block_info(&medium, chosen.sector_count)?;
            info.read_only |= config.read_only;
            let device = acquire_device(&factory, chosen.start_lba, chosen.sector_count, info.read_only)?;
            return Self::with_device(device, info);
        }

        // Snapshot PCI block device catalog.
        let catalog = Client::connect(
            directory,
            servicekit::uri::PCI_BLOCK_DEVICE_CATALOG,
            &catalog_idl::protocol_descriptor(),
        )
        .await
        .map_err(map_client_error)?;

        let mut firmware_version = String::new();
        let mut fabric_generation = 0;
        let mut cursor = 0;
        let mut factories = Vec::new();
        loop {
            let req = catalog_idl::list_request {
                firmware_version: firmware_version.as_str(),
                pci_fabric_generation: fabric_generation,
                cursor,
            };
            let payload = encoded(|w| catalog_idl::encode_list_request(&req, w));
            let resp = catalog
                .invoke_blocking(catalog_idl::METHOD_LIST, &payload, &[], &[])
                .map_err(map_client_error)?;
            check_client_response(&resp)?;
            let page =
                catalog_idl::decode_list_response(&resp.payload).map_err(|_| BlockError::Io)?;
            if firmware_version.is_empty() {
                firmware_version = page.firmware_version.to_owned();
                fabric_generation = page.value.pci_fabric_generation;
            }
            factories.extend_from_slice(&page.value.factories[..page.value.count as usize]);
            if page.value.next_cursor == 0 {
                break;
            }
            cursor = page.value.next_cursor;
        }

        let mut matched: Option<(Client, factory_idl::BlockMediumInfo, Partition)> = None;
        for entry in factories {
            if let VolumeSelector::Pci {
                segment,
                bus,
                device,
                function,
                ..
            } = config.selector
            {
                if entry.segment != segment
                    || entry.bus != bus
                    || entry.device != device
                    || entry.function != function
                {
                    continue;
                }
            }
            let open_req = catalog_idl::open_factory_request {
                firmware_version: firmware_version.as_str(),
                pci_fabric_generation: fabric_generation,
                factory_id: entry.factory_id,
            };
            let payload = encoded(|w| catalog_idl::encode_open_factory_request(&open_req, w));
            let mut resp = catalog
                .invoke_blocking(catalog_idl::METHOD_OPEN_FACTORY, &payload, &[], &[])
                .map_err(map_client_error)?;
            check_client_response(&resp)?;
            let opened =
                catalog_idl::decode_open_factory_response(&resp.payload).map_err(|_| BlockError::Io)?;
            let resource = resp.take_resource(opened.factory).ok_or(BlockError::Io)?;
            let factory = Client::from_resource(resource, &factory_idl::protocol_descriptor())
                .map_err(map_client_error)?;
            let info_payload = encoded(|w| {
                factory_idl::encode_get_info_request(&factory_idl::get_info_request {}, w)
            });
            let info_resp = factory
                .invoke_blocking(factory_idl::METHOD_GET_INFO, &info_payload, &[], &[])
                .map_err(map_client_error)?;
            check_client_response(&info_resp)?;
            let medium = factory_idl::decode_get_info_response(&info_resp.payload)
                .map_err(|_| BlockError::Io)?
                .value;

            let allow_raw = matches!(
                config.selector,
                VolumeSelector::Uuid(_)
                    | VolumeSelector::Label(_)
                    | VolumeSelector::Pci { raw: true, .. }
            );
            let candidates = Self::probe_candidates(&factory, &medium, allow_raw)?;
            for cand in candidates {
                if let VolumeSelector::Pci {
                    part: Some(want_idx),
                    ..
                } = config.selector
                {
                    if cand.index != want_idx {
                        continue;
                    }
                }
                let Some(sb) = Self::probe_ext4_at(&factory, &medium, cand) else {
                    continue;
                };
                let matches = match &config.selector {
                    VolumeSelector::Uuid(u) => sb.uuid_string == *u,
                    VolumeSelector::Label(l) => sb.label == *l,
                    VolumeSelector::Pci { .. } | VolumeSelector::AutoUnique => true,
                    VolumeSelector::BlockUri { .. } => unreachable!(),
                };
                if !matches {
                    continue;
                }
                if matched.is_some() {
                    log::error!("ambiguous ext4 volume match for selector {:?}", config.selector);
                    return Err(BlockError::OutOfRange);
                }
                log::info!(
                    "ext4 volume matched pci={:04x}:{:02x}:{:02x}.{} part={} uuid={} label={:?}",
                    entry.segment,
                    entry.bus,
                    entry.device,
                    entry.function,
                    cand.index,
                    sb.uuid_string,
                    sb.label
                );
                matched = Some((factory.clone(), medium, cand));
            }
        }

        let Some((factory, medium, chosen)) = matched else {
            log::error!("no ext4 volume matched selector {:?}", config.selector);
            return Err(BlockError::OutOfRange);
        };
        let mut info = block_info(&medium, chosen.sector_count)?;
        info.read_only |= config.read_only;
        let device = acquire_device(&factory, chosen.start_lba, chosen.sector_count, info.read_only)?;
        Self::with_device(device, info)
    }
}

impl BlockClient for RemoteBlockIo {
    fn get_info(&self) -> Result<BlockInfo, BlockError> {
        Ok(self.info)
    }

    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        let sector = u64::from(self.info.sector_size);
        if offset % sector != 0 || (buf.len() as u64) % sector != 0 {
            return Err(BlockError::OutOfRange);
        }
        let lba = offset / sector;
        let block_count = (buf.len() as u64) / sector;
        if let Some(region_id) = self.region_id {
            let req = block_idl::read_registered_request {
                lba,
                block_count,
                region_id,
                region_offset: 0,
                flags: 0,
            };
            let payload = encoded(|w| block_idl::encode_read_registered_request(&req, w));
            let resp = self
                .device
                .invoke_blocking(block_idl::METHOD_READ_REGISTERED, &payload, &[], &[])
                .map_err(map_client_error)?;
            check_client_response(&resp)?;
            return self.region.read_region(0, buf).map_err(|_| BlockError::Io);
        }
        let req = block_idl::read_request {
            lba,
            block_count,
            buffer: ResourceSlot::new(0).ok_or(BlockError::Io)?,
            flags: 0,
        };
        let payload = encoded(|w| block_idl::encode_read_request(&req, w));
        let resp = self
            .device
            .invoke_memory_blocking(
                block_idl::METHOD_READ,
                &payload,
                &self.region,
                0,
                buf.len() as u64,
                MemoryDirection::Out,
                sys::MEMORY_RIGHT_WRITE | sys::MEMORY_RIGHT_MAP | sys::RIGHT_TRANSFER,
            )
            .map_err(map_client_error)?;
        check_client_response(&resp)?;
        self.region
            .read_region(0, buf)
            .map_err(|_| BlockError::Io)
    }

    fn write(&self, offset: u64, buf: &[u8]) -> Result<(), BlockError> {
        if self.info.read_only {
            return Err(BlockError::ReadOnly);
        }
        let sector = u64::from(self.info.sector_size);
        if offset % sector != 0 || (buf.len() as u64) % sector != 0 {
            return Err(BlockError::OutOfRange);
        }
        self.region
            .write_region(0, buf)
            .map_err(|_| BlockError::Io)?;
        let lba = offset / sector;
        let block_count = (buf.len() as u64) / sector;
        if let Some(region_id) = self.region_id {
            let req = block_idl::write_registered_request {
                lba,
                block_count,
                region_id,
                region_offset: 0,
                flags: 0,
            };
            let payload = encoded(|w| block_idl::encode_write_registered_request(&req, w));
            let resp = self
                .device
                .invoke_blocking(block_idl::METHOD_WRITE_REGISTERED, &payload, &[], &[])
                .map_err(map_client_error)?;
            return check_client_response(&resp);
        }
        let req = block_idl::write_request {
            lba,
            block_count,
            buffer: ResourceSlot::new(0).ok_or(BlockError::Io)?,
            flags: 0,
        };
        let payload = encoded(|w| block_idl::encode_write_request(&req, w));
        let resp = self
            .device
            .invoke_memory_blocking(
                block_idl::METHOD_WRITE,
                &payload,
                &self.region,
                0,
                buf.len() as u64,
                MemoryDirection::In,
                sys::MEMORY_RIGHT_READ | sys::MEMORY_RIGHT_MAP | sys::RIGHT_TRANSFER,
            )
            .map_err(map_client_error)?;
        check_client_response(&resp)
    }

    fn flush(&self, _fua: bool) -> Result<(), BlockError> {
        if self.info.read_only || (self.info.features & FEATURE_FLUSH) == 0 {
            return Ok(());
        }
        let payload = encoded(|w| block_idl::encode_flush_request(&block_idl::flush_request {}, w));
        let resp = self
            .device
            .invoke_blocking(block_idl::METHOD_FLUSH, &payload, &[], &[])
            .map_err(map_client_error)?;
        check_client_response(&resp)
    }
}

#[cfg(target_os = "naos")]
pub async fn run(context: Context) -> i64 {
    let config = match parse_config() {
        Ok(cfg) => cfg,
        Err(err) => {
            log::error!("ext4d config error: {err}");
            return 2;
        }
    };
    let block = match RemoteBlockIo::acquire(&context.service_directory(), &config).await {
        Ok(b) => b,
        Err(err) => {
            log::error!("ext4d failed to acquire block volume: {err}");
            return 1;
        }
    };
    let size_bytes = block.info.block_count * u64::from(block.info.sector_size);
    let worker = match Ext4Worker::mount(
        block.clone(),
        0,
        size_bytes,
        config.read_only,
        config.sync_mode,
        DEFAULT_CACHE_BLOCKS,
    ) {
        Ok(w) => w,
        Err(err) => {
            log::error!("ext4d mount failed: {err:?}");
            return 1;
        }
    };
    let root_ino = u64::from(worker.root_ino());
    let root_gen = worker.root_generation().max(1);
    let mount_flags = u64::from(worker.is_read_only());

    let admin = match Client::connect_with_rights(
        &context.service_directory(),
        servicekit::uri::FS_VFS_ADMIN,
        &vfs::protocol_descriptor(),
        sys::PROTOCOL_RIGHT_INVOKE | sys::VFS_RIGHT_MOUNT,
    )
    .await
    {
        Ok(c) => c,
        Err(err) => {
            log::error!("ext4d vfs admin unavailable: {err:?}");
            return 1;
        }
    };
    let target = config.mount_point.as_bytes();
    let req = vfs::prepare_mount_request {
        target_size: target.len() as u64,
        target,
        flags: mount_flags,
    };
    let payload = encoded(|w| vfs::encode_prepare_mount_request(&req, w));
    let mut prepared = match admin
        .invoke(vfs::METHOD_PREPARE_MOUNT, &payload, &[], &[])
        .await
    {
        Ok(r) if r.is_success() => r,
        Ok(r) => {
            log::error!("ext4d prepare_mount rejected error={}", r.protocol_error);
            return 1;
        }
        Err(err) => {
            log::error!("ext4d prepare_mount failed: {err:?}");
            return 1;
        }
    };
    let prepared_val = match vfs::decode_prepare_mount_response(&prepared.payload) {
        Ok(v) => v,
        Err(err) => {
            log::error!("ext4d prepare_mount decode failed: {err:?}");
            return 1;
        }
    };
    let control = match prepared
        .take_resource(prepared_val.control)
        .and_then(|r| r.into_owned_handle().ok())
    {
        Some(h) => h,
        None => return 1,
    };
    let ticket_res = match prepared.take_resource(prepared_val.ticket) {
        Some(r) => r,
        None => return 1,
    };
    let ticket = match Client::from_resource(ticket_res, &mount_ticket::protocol_descriptor()) {
        Ok(c) => c,
        Err(_) => return 1,
    };

    let mut mount_server = unsafe { MountControlServer::from_raw(control.into_raw()) };
    mount_server.install_worker(worker);

    let mut fs_type = [0u8; 32];
    fs_type[..4].copy_from_slice(b"ext4");
    let commit_req = mount_ticket::commit_request {
        root_node: root_ino,
        root_generation: root_gen,
        fs_type_len: 4,
        fs_type,
    };
    let commit_payload = encoded(|w| mount_ticket::encode_commit_request(&commit_req, w));
    let mut commit = Box::pin(ticket.invoke(mount_ticket::METHOD_COMMIT, &commit_payload, &[], &[]));
    let block_closed = block.device.wait_peer_closed();
    tokio::pin!(block_closed);
    let mut readiness = servicekit::ReadinessSet::new();

    let mount_info = loop {
        let handles = mount_server.wait_handles();
        if readiness.refresh(&handles).is_err() {
            return 1;
        }
        let outcome = tokio::select! {
            biased;
            _ = &mut block_closed => return 1,
            resp = &mut commit => Some(resp),
            ready = readiness.wait(None) => {
                if let Ok(ev) = ready {
                    if mount_server.serve_once().is_err() {
                        return 1;
                    }
                    readiness.clear(ev.index);
                }
                None
            }
        };
        let Some(resp) = outcome else { continue };
        let resp = match resp {
            Ok(r) if r.is_success() => r,
            _ => return 1,
        };
        break match mount_ticket::decode_commit_response(&resp.payload) {
            Ok(v) => v.value,
            Err(_) => return 1,
        };
    };
    mount_server.set_device_id(mount_info.device_id);
    log::info!(
        "ext4d mounted target={} mount_id={} device_id={}",
        config.mount_point,
        mount_info.mount_id,
        mount_info.device_id
    );

    let listener = if let Some(ref uri) = config.service_uri {
        match publish_listener(
            context.service_directory_handle(),
            uri,
            &directory::protocol_descriptor(),
        ) {
            Ok(l) => {
                log::info!("ext4d ready service={uri}");
                Some(l)
            }
            Err(status) => {
                log::error!("ext4d publish {uri} failed: {status}");
                return 1;
            }
        }
    } else {
        None
    };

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
        if mount_server.is_stopped() {
            return 0;
        }
        let mut handles = mount_server.wait_handles();
        let listener_idx = listener.as_ref().map(|l| {
            let idx = handles.len();
            handles.push(l.get());
            idx
        });
        if readiness.refresh(&handles).is_err() {
            mount_server.shutdown_worker();
            return 1;
        }
        tokio::select! {
            biased;
            _ = &mut block_closed => {
                log::error!("ext4d block lease closed");
                mount_server.shutdown_worker();
                return 1;
            }
            changed = pressure_rx.changed() => {
                if changed.is_ok() {
                    let level = *pressure_rx.borrow_and_update();
                    if level != servicekit::managed_boot::MemoryPressureLevel::Normal {
                        let critical = matches!(
                            level,
                            servicekit::managed_boot::MemoryPressureLevel::Critical
                        );
                        mount_server.trim_caches(critical);
                    }
                }
            }
            ready = readiness.wait(None) => {
                if let Ok(ev) = ready {
                    if Some(ev.index) == listener_idx {
                        if let Some(ref l) = listener {
                            while let Ok(ep) = accept_listener(l) {
                                mount_server.add_directory_endpoint(ep);
                            }
                        }
                    } else if mount_server.serve_once().is_err() {
                        mount_server.shutdown_worker();
                        return 1;
                    }
                    readiness.clear(ev.index);
                }
            }
        }
    }
}

#[cfg(not(target_os = "naos"))]
pub async fn run(_context: Context) -> i64 {
    let _ = parse_config();
    0
}
