//! Live NaOS telemetry collector talking to kernel and userspace protocols via `naos-idl`.

use std::collections::HashMap;
use std::mem::ManuallyDrop;

use naos_idl::{
    Decoder, OwnedHandle, ProtocolClientEndpoint, ResourceTransferBuilder, block_device_factory,
    network_device, pci_block_device_catalog, process, process_observation, profile_session,
    service_directory, system_status, vfs,
};
use naos_memory::MemoryObject;
use naos_sys as sys;

use crate::model::{
    BlockDeviceSample, BuddyOrderStats, CpuSample, HotspotSample, MemorySummary, MountSample,
    NetDeviceSample, ProcessSample, ProcessState, ServiceEntry, SlabCacheSample, SystemSample,
    TelemetrySnapshot, ThreadSample, WaitReason, resolve_protocol_name,
};
use crate::profile::{ParsedPerfSample, aggregate_hotspots, parse_perf_batch};
use crate::source::{ObsError, ProcessControl, TelemetrySource};

const RPC_TIMEOUT_US: u64 = 1_500_000;
const SYSTEM_STATUS_FLAG_HAS_LOAD_AVERAGE: u64 = 4096;
const SYSTEM_STATUS_URI: &str = "naos://service/system/status";
const VFS_ADMIN_URI: &str = "naos://service/fs/vfs/admin";
const BLOCK_CATALOG_URI: &str = "naos://system/pci/block-device-catalog";
const NET_PUBLIC_URI: &str = "naos://system/pci/net";
const OBSERVATION_URI: &str = "naos://service/system/observation";

fn endpoint_of(raw: sys::Handle) -> ManuallyDrop<ProtocolClientEndpoint> {
    ManuallyDrop::new(unsafe { ProtocolClientEndpoint::from_raw(raw) })
}

fn connect_service_sync(
    sd_raw: sys::Handle,
    uri: &str,
    expected_uuid: [u8; 16],
    requested_rights: u64,
    requested_revision: u64,
    requested_features: u64,
    timeout_us: u64,
) -> Option<OwnedHandle> {
    let ep = endpoint_of(sd_raw);
    let mut req_wire = [0u8; 512];
    let mut inv = service_directory::submit_connect(
        &ep,
        &service_directory::connect_request {
            expected_uuid,
            requested_rights,
            requested_revision,
            requested_features,
            uri,
        },
        ResourceTransferBuilder::new(),
        &mut req_wire,
        0,
    )
    .ok()?;
    if !servicekit::wait_for_completion(inv.get(), timeout_us) {
        return None;
    }
    let mut resp_wire = [0u8; 128];
    let (resp, mut res) = service_directory::take_connect(&mut inv, &mut resp_wire).ok()?;
    res.take(resp.client)
}

fn cstr_from_bytes(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn map_thread_state(raw: u64) -> ProcessState {
    match raw {
        0 | 1 => ProcessState::Running,
        2 => ProcessState::Sleeping,
        3 => ProcessState::Zombie,
        _ => ProcessState::Unknown,
    }
}

struct ActiveProfile {
    pid: u64,
    session: OwnedHandle,
    samples: Vec<ParsedPerfSample>,
}

pub struct NaosTelemetrySource {
    sd_raw: sys::Handle,
    system_status: OwnedHandle,
    vfs_admin: Option<OwnedHandle>,
    block_catalog: Option<OwnedHandle>,
    net_device: Option<OwnedHandle>,
    observation: Option<OwnedHandle>,
    cmdline_cache: HashMap<(u64, u64), String>,
    active_profile: Option<ActiveProfile>,
}

impl NaosTelemetrySource {
    pub fn connect(sd_raw: sys::Handle) -> Result<Self, ObsError> {
        let system_status = servicekit::resolve_resource(sd_raw, SYSTEM_STATUS_URI)
            .map_err(|e| ObsError(format!("resolve {SYSTEM_STATUS_URI}: {e:?}")))?;

        let vfs_admin = connect_service_sync(
            sd_raw,
            VFS_ADMIN_URI,
            vfs::PROTOCOL_UUID,
            sys::PROTOCOL_RIGHT_INVOKE | sys::VFS_RIGHT_INSPECT,
            vfs::PROTOCOL_REVISION,
            vfs::PROTOCOL_FEATURES,
            250_000,
        );

        let block_catalog = connect_service_sync(
            sd_raw,
            BLOCK_CATALOG_URI,
            pci_block_device_catalog::PROTOCOL_UUID,
            sys::PROTOCOL_RIGHT_INVOKE
                | sys::PCI_BLOCK_CATALOG_RIGHT_LIST
                | sys::PCI_BLOCK_CATALOG_RIGHT_OPEN,
            pci_block_device_catalog::PROTOCOL_REVISION,
            pci_block_device_catalog::PROTOCOL_FEATURES,
            100_000,
        );

        let net_device = connect_service_sync(
            sd_raw,
            NET_PUBLIC_URI,
            network_device::PROTOCOL_UUID,
            sys::PROTOCOL_RIGHT_INVOKE,
            network_device::PROTOCOL_REVISION,
            network_device::PROTOCOL_FEATURES,
            50_000,
        );

        let observation = servicekit::resolve_resource(sd_raw, OBSERVATION_URI).ok();

        Ok(Self {
            sd_raw,
            system_status,
            vfs_admin,
            block_catalog,
            net_device,
            observation,
            cmdline_cache: HashMap::new(),
            active_profile: None,
        })
    }

    fn read_system_status(&self) -> Result<system_status::SystemStatus, ObsError> {
        let ep = endpoint_of(self.system_status.get());
        let mut req_wire = [0u8; 64];
        let mut inv = system_status::submit_get(
            &ep,
            &system_status::get_request {},
            ResourceTransferBuilder::new(),
            &mut req_wire,
            0,
        )
        .map_err(|e| ObsError(format!("SystemStatus.get submit: {e:?}")))?;
        if !servicekit::wait_for_completion(inv.get(), RPC_TIMEOUT_US) {
            return Err(ObsError("SystemStatus.get timeout".into()));
        }
        let mut resp_wire = vec![0u8; 8192];
        let resp = system_status::take_get(&mut inv, &mut resp_wire)
            .map_err(|e| ObsError(format!("SystemStatus.get take: {e:?}")))?;
        Ok(resp.value)
    }

    fn read_cpus(&self, cpu_count: u64) -> Vec<CpuSample> {
        let ep = endpoint_of(self.system_status.get());
        let est_size = ((cpu_count.max(1) as usize) * 320).max(4096);
        let Ok(mem) = MemoryObject::new(est_size) else {
            return Vec::new();
        };
        let mut req_wire = [0u8; 64];
        let mut resources = ResourceTransferBuilder::new();
        let Ok(slot) = resources.push_duplicate(mem.as_handle()) else {
            return Vec::new();
        };
        let Ok(mut inv) = system_status::submit_read_cpus(
            &ep,
            &system_status::read_cpus_request {
                size: est_size as u64,
                buffer: slot,
            },
            resources,
            &mut req_wire,
            0,
        ) else {
            return Vec::new();
        };
        if !servicekit::wait_for_completion(inv.get(), RPC_TIMEOUT_US) {
            return Vec::new();
        }
        let mut resp_wire = [0u8; 256];
        let Ok(resp) = system_status::take_read_cpus(&mut inv, &mut resp_wire) else {
            return Vec::new();
        };
        if resp.count == 0 || resp.required_bytes == 0 || resp.required_bytes > est_size as u64 {
            return Vec::new();
        }
        let Ok(mapped) = naos_memory::map_read(mem.as_handle(), resp.required_bytes as usize) else {
            return Vec::new();
        };
        let mut decoder = Decoder::new(mapped.as_slice());
        let mut out = Vec::with_capacity(resp.count as usize);
        for _ in 0..resp.count {
            let Ok(c) = system_status::CpuStatus::decode(&mut decoder) else {
                break;
            };
            out.push(CpuSample {
                cpu_id: c.cpu_id,
                sample_time_ns: c.sample_time_ns,
                user_time_ns: c.user_time_ns,
                kernel_time_ns: c.kernel_time_ns,
                irq_time_ns: c.irq_time_ns,
                idle_time_ns: c.idle_time_ns,
                scheduler_time_ns: c.scheduler_time_ns,
                context_switches: c.context_switches,
                preemptions: c.preemptions,
                migrations_in: c.migrations_in,
                migrations_out: c.migrations_out,
                interrupts: c.interrupts,
                ipis: c.ipis,
                syscalls: c.syscalls,
                page_faults: c.page_faults,
                runqueue_length: c.runqueue_length,
                runqueue_wait_time_ns: c.runqueue_wait_time_ns,
                load_balance_count: c.load_balance_count,
                ipc_calls: c.ipc_calls,
                ipc_failures: c.ipc_failures,
                ipc_timeouts: c.ipc_timeouts,
            });
        }
        out
    }

    fn read_process_snapshot(
        &mut self,
        proc_io: &HashMap<u64, (u64, u64)>,
    ) -> Result<Vec<ProcessSample>, ObsError> {
        let ep = endpoint_of(self.system_status.get());
        let mut buf_size = 64 * 1024usize;
        for _attempt in 0..2 {
            let mem = MemoryObject::new(buf_size)
                .map_err(|e| ObsError(format!("alloc process snapshot buffer: {e:?}")))?;
            let mut req_wire = [0u8; 64];
            let mut resources = ResourceTransferBuilder::new();
            let slot = resources
                .push_duplicate(mem.as_handle())
                .map_err(|e| ObsError(format!("dup process snapshot buffer: {e:?}")))?;
            let mut inv = system_status::submit_read_process_snapshot(
                &ep,
                &system_status::read_process_snapshot_request {
                    size: buf_size as u64,
                    buffer: slot,
                },
                resources,
                &mut req_wire,
                0,
            )
            .map_err(|e| ObsError(format!("read_process_snapshot submit: {e:?}")))?;
            if !servicekit::wait_for_completion(inv.get(), RPC_TIMEOUT_US) {
                return Err(ObsError("read_process_snapshot timeout".into()));
            }
            let mut resp_wire = [0u8; 256];
            let resp = system_status::take_read_process_snapshot(&mut inv, &mut resp_wire)
                .map_err(|e| ObsError(format!("read_process_snapshot take: {e:?}")))?;
            if resp.required_bytes > buf_size as u64 {
                buf_size = (resp.required_bytes as usize).next_multiple_of(4096);
                continue;
            }
            if resp.count == 0 || resp.required_bytes == 0 {
                return Ok(Vec::new());
            }
            let mapped = naos_memory::map_read(mem.as_handle(), resp.required_bytes as usize)
                .map_err(|e| ObsError(format!("map process snapshot: {e:?}")))?;
            let mut decoder = Decoder::new(mapped.as_slice());
            let mut out = Vec::with_capacity(resp.count as usize);
            for _ in 0..resp.count {
                let Ok(rec) = system_status::SystemProcessSnapshotRecord::decode(&mut decoder)
                else {
                    break;
                };
                let st = rec.status;
                let page_size = st.page_size.max(4096);
                let name = cstr_from_bytes(&rec.name);
                let state = if st.running_threads > 0 {
                    ProcessState::Running
                } else if st.live_thread_count > 0 || st.sleeping_threads > 0 {
                    ProcessState::Sleeping
                } else if st.zombie_threads > 0 || st.thread_count == 0 {
                    ProcessState::Zombie
                } else {
                    ProcessState::Unknown
                };
                let (io_read_bytes, io_write_bytes) =
                    proc_io.get(&st.pid).copied().unwrap_or((0, 0));
                let cmdline = self
                    .cmdline_cache
                    .get(&(st.pid, st.instance_id))
                    .cloned()
                    .unwrap_or_else(|| name.clone());
                out.push(ProcessSample {
                    pid: st.pid,
                    instance_id: st.instance_id,
                    ppid: st.parent_pid,
                    name,
                    cmdline,
                    thread_count: st.thread_count,
                    live_thread_count: st.live_thread_count,
                    running_threads: st.running_threads,
                    sleeping_threads: st.sleeping_threads,
                    zombie_threads: st.zombie_threads,
                    cpu_id: rec.last_cpu_id,
                    static_priority: rec.static_priority,
                    nice: rec.nice,
                    cpu_affinity_mask: rec.cpu_affinity_mask,
                    user_time_us: st.user_time_us,
                    system_time_us: st.system_time_us,
                    virt_bytes: st.virtual_pages.saturating_mul(page_size),
                    rss_bytes: st.rss_pages.saturating_mul(page_size),
                    shr_bytes: st.shared_pages.saturating_mul(page_size),
                    page_faults: st.page_faults,
                    context_switches: st.context_switches,
                    ipc_calls: st.ipc_calls,
                    io_read_bytes,
                    io_write_bytes,
                    wait_reason: WaitReason::from_raw(rec.primary_wait_reason),
                    state,
                });
            }
            return Ok(out);
        }
        Ok(Vec::new())
    }

    fn read_threads_and_cmdlines(
        &mut self,
        processes: &mut [ProcessSample],
        include_threads: bool,
    ) -> Vec<ThreadSample> {
        let need_cmdlines = processes
            .iter()
            .any(|p| !self.cmdline_cache.contains_key(&(p.pid, p.instance_id)));
        if !include_threads && !need_cmdlines {
            return Vec::new();
        }
        let ep = endpoint_of(self.system_status.get());
        let mut threads_out = Vec::new();
        let mut after_pid = 0u64;
        let Ok(scratch_mem) = MemoryObject::new(8192) else {
            return threads_out;
        };

        loop {
            let mut req_wire = [0u8; 64];
            let Ok(mut inv) = system_status::submit_list_processes(
                &ep,
                &system_status::list_processes_request { after_pid },
                ResourceTransferBuilder::new(),
                &mut req_wire,
                0,
            ) else {
                break;
            };
            if !servicekit::wait_for_completion(inv.get(), RPC_TIMEOUT_US) {
                break;
            }
            let mut resp_wire = vec![0u8; 4096];
            let Ok((resp, mut resp_res)) =
                system_status::take_list_processes(&mut inv, &mut resp_wire)
            else {
                break;
            };
            for item in &resp.processes {
                let Some(proc_handle) = resp_res.take(item.process) else {
                    continue;
                };
                let proc_ep = endpoint_of(proc_handle.get());
                if let Some(proc_entry) = processes.iter_mut().find(|p| p.pid == item.pid) {
                    let key = (proc_entry.pid, proc_entry.instance_id);
                    if !self.cmdline_cache.contains_key(&key) {
                        if let Some(cmd) = read_cmdline(&proc_ep, &scratch_mem) {
                            if !cmd.is_empty() {
                                self.cmdline_cache.insert(key, cmd.clone());
                                proc_entry.cmdline = cmd;
                            } else {
                                self.cmdline_cache.insert(key, proc_entry.name.clone());
                            }
                        }
                    }
                }
                if include_threads {
                    collect_process_threads(&proc_ep, item.pid, &scratch_mem, &mut threads_out);
                }
            }
            if resp.next_after_pid == 0 {
                break;
            }
            after_pid = resp.next_after_pid;
        }
        threads_out
    }

    fn read_services(&self) -> Vec<ServiceEntry> {
        let ep = endpoint_of(self.sd_raw);
        let Ok(mem) = MemoryObject::new(16 * 1024) else {
            return Vec::new();
        };
        let mut uris = Vec::new();
        let mut offset = 0u64;
        loop {
            let mut req_wire = [0u8; 512];
            let mut resources = ResourceTransferBuilder::new();
            let Ok(slot) = resources.push_duplicate(mem.as_handle()) else {
                break;
            };
            let Ok(mut inv) = service_directory::submit_list(
                &ep,
                &service_directory::list_request {
                    offset,
                    requested_bytes: 16 * 1024,
                    buffer: slot,
                },
                resources,
                &mut req_wire,
                0,
            ) else {
                break;
            };
            if !servicekit::wait_for_completion(inv.get(), RPC_TIMEOUT_US) {
                break;
            }
            let mut resp_wire = [0u8; 256];
            let Ok(resp) = service_directory::take_list(&mut inv, &mut resp_wire) else {
                break;
            };
            if resp.bytes > 0 {
                if let Ok(mapped) = naos_memory::map_read(mem.as_handle(), resp.bytes as usize) {
                    for part in mapped.as_slice().split(|&b| b == 0) {
                        if !part.is_empty() {
                            uris.push(String::from_utf8_lossy(part).into_owned());
                        }
                    }
                }
            }
            if resp.next == 0 || resp.count == 0 {
                break;
            }
            offset = resp.next;
        }

        let mut services = Vec::with_capacity(uris.len());
        for uri in uris {
            let mut req_wire = [0u8; 512];
            let inspected = service_directory::submit_inspect_publication(
                &ep,
                &service_directory::inspect_publication_request { uri: &uri },
                ResourceTransferBuilder::new(),
                &mut req_wire,
                0,
            )
            .ok()
            .and_then(|mut inv| {
                if !servicekit::wait_for_completion(inv.get(), 200_000) {
                    return None;
                }
                let mut resp_wire = [0u8; 256];
                service_directory::take_inspect_publication(&mut inv, &mut resp_wire)
                    .ok()
                    .map(|r| r.value)
            });

            if let Some(snap) = inspected {
                services.push(ServiceEntry {
                    uri,
                    publication_id: snap.publication_id,
                    kind: snap.kind,
                    binding: snap.binding,
                    protocol_uuid: snap.protocol_uuid,
                    protocol_name: resolve_protocol_name(&snap.protocol_uuid),
                    revision: snap.revision,
                    features: snap.features,
                    owner_pid: snap.owner_pid,
                    owner_instance: snap.owner_instance,
                    owner_name: if snap.owner_pid == 0 {
                        "kernel".into()
                    } else {
                        String::new()
                    },
                    owner_cpu_pct: 0.0,
                    owner_rss_bytes: 0,
                });
            } else {
                services.push(ServiceEntry {
                    uri,
                    publication_id: 0,
                    kind: 0,
                    binding: 0,
                    protocol_uuid: [0u8; 16],
                    protocol_name: "-".into(),
                    revision: 0,
                    features: 0,
                    owner_pid: 0,
                    owner_instance: 0,
                    owner_name: "-".into(),
                    owner_cpu_pct: 0.0,
                    owner_rss_bytes: 0,
                });
            }
        }
        services
    }

    fn read_vfs_process_io(&self) -> HashMap<u64, (u64, u64)> {
        let mut out = HashMap::new();
        let Some(vfs_handle) = self.vfs_admin.as_ref() else {
            return out;
        };
        let ep = endpoint_of(vfs_handle.get());
        let buf_size = 16 * 1024usize;
        let Ok(mem) = MemoryObject::new(buf_size) else {
            return out;
        };
        let mut req_wire = [0u8; 64];
        let mut resources = ResourceTransferBuilder::new();
        let Ok(slot) = resources.push_duplicate(mem.as_handle()) else {
            return out;
        };
        let Ok(mut inv) = vfs::submit_read_process_io_snapshot(
            &ep,
            &vfs::read_process_io_snapshot_request {
                size: buf_size as u64,
                buffer: slot,
            },
            resources,
            &mut req_wire,
            0,
        ) else {
            return out;
        };
        if !servicekit::wait_for_completion(inv.get(), 300_000) {
            return out;
        }
        let mut resp_wire = [0u8; 128];
        let Ok(resp) = vfs::take_read_process_io_snapshot(&mut inv, &mut resp_wire) else {
            return out;
        };
        if resp.count == 0 || resp.required_bytes == 0 || resp.required_bytes > buf_size as u64 {
            return out;
        }
        let Ok(mapped) = naos_memory::map_read(mem.as_handle(), resp.required_bytes as usize) else {
            return out;
        };
        let mut decoder = Decoder::new(mapped.as_slice());
        for _ in 0..resp.count {
            let Ok(entry) = vfs::ProcessIoSnapshotEntry::decode(&mut decoder) else {
                break;
            };
            out.insert(entry.pid, (entry.read_bytes, entry.write_bytes));
        }
        out
    }

    fn read_mounts(&self) -> Vec<MountSample> {
        let Some(vfs_handle) = self.vfs_admin.as_ref() else {
            return Vec::new();
        };
        let ep = endpoint_of(vfs_handle.get());
        let buf_size = 16 * 1024usize;
        let Ok(mem) = MemoryObject::new(buf_size) else {
            return Vec::new();
        };
        let mut req_wire = [0u8; 64];
        let mut resources = ResourceTransferBuilder::new();
        let Ok(slot) = resources.push_duplicate(mem.as_handle()) else {
            return Vec::new();
        };
        let Ok(mut inv) = vfs::submit_list_mounts(
            &ep,
            &vfs::list_mounts_request {
                size: buf_size as u64,
                buffer: slot,
            },
            resources,
            &mut req_wire,
            0,
        ) else {
            return Vec::new();
        };
        if !servicekit::wait_for_completion(inv.get(), 300_000) {
            return Vec::new();
        }
        let mut resp_wire = [0u8; 128];
        let Ok(resp) = vfs::take_list_mounts(&mut inv, &mut resp_wire) else {
            return Vec::new();
        };
        if resp.count == 0 || resp.required_bytes == 0 || resp.required_bytes > buf_size as u64 {
            return Vec::new();
        }
        let Ok(mapped) = naos_memory::map_read(mem.as_handle(), resp.required_bytes as usize) else {
            return Vec::new();
        };
        let mut decoder = Decoder::new(mapped.as_slice());
        let mut out = Vec::with_capacity(resp.count as usize);
        for _ in 0..resp.count {
            let Ok(s) = vfs::MountSummary::decode(&mut decoder) else {
                break;
            };
            let path_len = (s.path_len as usize).min(s.path.len());
            let fs_len = (s.fs_type_len as usize).min(s.fs_type.len());
            let mut sample = MountSample {
                mount_id: s.mount_id,
                path: String::from_utf8_lossy(&s.path[..path_len]).into_owned(),
                fs_type: String::from_utf8_lossy(&s.fs_type[..fs_len]).into_owned(),
                flags: s.flags,
                device_id: s.device_id,
                backend_generation: s.backend_generation,
                ..Default::default()
            };
            let mut m_req = [0u8; 64];
            if let Ok(mut m_inv) = vfs::submit_get_mount_metrics(
                &ep,
                &vfs::get_mount_metrics_request {
                    mount_id: s.mount_id,
                },
                ResourceTransferBuilder::new(),
                &mut m_req,
                0,
            ) {
                if servicekit::wait_for_completion(m_inv.get(), 200_000) {
                    let mut m_resp = [0u8; 512];
                    if let Ok(m) = vfs::take_get_mount_metrics(&mut m_inv, &mut m_resp) {
                        let v = m.value;
                        sample.open_ops = v.open_ops;
                        sample.read_ops = v.read_ops;
                        sample.read_bytes = v.read_bytes;
                        sample.write_ops = v.write_ops;
                        sample.write_bytes = v.write_bytes;
                        sample.stat_ops = v.stat_ops;
                        sample.getdents_ops = v.getdents_ops;
                        sample.cache_hits = v.cache_hits;
                        sample.cache_misses = v.cache_misses;
                        sample.backend_read_ops = v.backend_read_ops;
                        sample.backend_read_bytes = v.backend_read_bytes;
                        sample.backend_write_ops = v.backend_write_ops;
                        sample.backend_write_bytes = v.backend_write_bytes;
                        sample.errors = v.errors;
                    }
                }
            }
            out.push(sample);
        }
        out
    }

    fn read_block_devices(&self) -> Vec<BlockDeviceSample> {
        let Some(cat_handle) = self.block_catalog.as_ref() else {
            return Vec::new();
        };
        let ep = endpoint_of(cat_handle.get());
        let mut req_wire = [0u8; 64];
        let Ok(mut inv) = pci_block_device_catalog::submit_list(
            &ep,
            &pci_block_device_catalog::list_request {
                firmware_version: "",
                pci_fabric_generation: 0,
                cursor: 0,
            },
            ResourceTransferBuilder::new(),
            &mut req_wire,
            0,
        ) else {
            return Vec::new();
        };
        if !servicekit::wait_for_completion(inv.get(), 300_000) {
            return Vec::new();
        }
        let mut resp_wire = vec![0u8; 4096];
        let Ok(page) = pci_block_device_catalog::take_list(&mut inv, &mut resp_wire) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let count = (page.value.count as usize).min(page.value.factories.len());
        for entry in &page.value.factories[..count] {
            let mut open_wire = [0u8; 256];
            let Ok(mut o_inv) = pci_block_device_catalog::submit_open_factory(
                &ep,
                &pci_block_device_catalog::open_factory_request {
                    firmware_version: page.firmware_version,
                    pci_fabric_generation: page.value.pci_fabric_generation,
                    factory_id: entry.factory_id,
                },
                ResourceTransferBuilder::new(),
                &mut open_wire,
                0,
            ) else {
                continue;
            };
            if !servicekit::wait_for_completion(o_inv.get(), 200_000) {
                continue;
            }
            let mut o_resp_wire = [0u8; 128];
            let Ok((o_resp, mut o_res)) =
                pci_block_device_catalog::take_open_factory(&mut o_inv, &mut o_resp_wire)
            else {
                continue;
            };
            let Some(factory) = o_res.take(o_resp.factory) else {
                continue;
            };
            let f_ep = endpoint_of(factory.get());
            let mut info_req = [0u8; 32];
            let info = block_device_factory::submit_get_info(
                &f_ep,
                &block_device_factory::get_info_request {},
                ResourceTransferBuilder::new(),
                &mut info_req,
                0,
            )
            .ok()
            .and_then(|mut i_inv| {
                if !servicekit::wait_for_completion(i_inv.get(), 200_000) {
                    return None;
                }
                let mut i_resp = [0u8; 256];
                block_device_factory::take_get_info(&mut i_inv, &mut i_resp)
                    .ok()
                    .map(|r| r.value)
            });
            let mut met_req = [0u8; 32];
            let metrics = block_device_factory::submit_get_metrics(
                &f_ep,
                &block_device_factory::get_metrics_request {},
                ResourceTransferBuilder::new(),
                &mut met_req,
                0,
            )
            .ok()
            .and_then(|mut m_inv| {
                if !servicekit::wait_for_completion(m_inv.get(), 200_000) {
                    return None;
                }
                let mut m_resp = [0u8; 256];
                block_device_factory::take_get_metrics(&mut m_inv, &mut m_resp)
                    .ok()
                    .map(|r| r.value)
            });
            if let (Some(i), Some(m)) = (info, metrics) {
                out.push(BlockDeviceSample {
                    name: format!("blk{}", entry.factory_id),
                    device_id: entry.factory_id,
                    medium_id: i.medium_id,
                    media_generation: m.media_generation,
                    logical_block_bytes: i.logical_block_bytes,
                    total_blocks: i.total_block_count,
                    read_ops: m.read_ops,
                    read_bytes: m.read_bytes,
                    read_time_ns: m.read_time_ns,
                    write_ops: m.write_ops,
                    write_bytes: m.write_bytes,
                    write_time_ns: m.write_time_ns,
                    flush_ops: m.flush_ops,
                    errors: m.errors,
                    inflight_requests: m.inflight_requests,
                    queue_depth: m.queue_depth,
                    busy_time_ns: m.busy_time_ns,
                });
            }
        }
        out
    }

    fn read_net_devices(&self) -> Vec<NetDeviceSample> {
        let Some(net_handle) = self.net_device.as_ref() else {
            return Vec::new();
        };
        let ep = endpoint_of(net_handle.get());
        let mut req_wire = [0u8; 32];
        let info = network_device::submit_get_info(
            &ep,
            &network_device::get_info_request {},
            ResourceTransferBuilder::new(),
            &mut req_wire,
            0,
        )
        .ok()
        .and_then(|mut inv| {
            if !servicekit::wait_for_completion(inv.get(), 200_000) {
                return None;
            }
            let mut resp = [0u8; 128];
            network_device::take_get_info(&mut inv, &mut resp).ok()
        });
        let mut m_wire = [0u8; 32];
        let metrics = network_device::submit_get_metrics(
            &ep,
            &network_device::get_metrics_request {},
            ResourceTransferBuilder::new(),
            &mut m_wire,
            0,
        )
        .ok()
        .and_then(|mut inv| {
            if !servicekit::wait_for_completion(inv.get(), 200_000) {
                return None;
            }
            let mut resp = [0u8; 256];
            network_device::take_get_metrics(&mut inv, &mut resp)
                .ok()
                .map(|r| r.value)
        });
        if let (Some(i), Some(m)) = (info, metrics) {
            vec![NetDeviceSample {
                name: "net0".into(),
                mac: i.mac,
                mtu: i.mtu,
                link_up: i.link_up != 0,
                rx_packets: m.rx_packets,
                rx_bytes: m.rx_bytes,
                rx_drops: m.rx_drops,
                rx_errors: m.rx_errors,
                tx_packets: m.tx_packets,
                tx_bytes: m.tx_bytes,
                tx_drops: m.tx_drops,
                tx_errors: m.tx_errors,
                queue_depth: m.queue_depth,
            }]
        } else {
            Vec::new()
        }
    }

    fn poll_profile_hotspots(&mut self) -> Vec<HotspotSample> {
        let Some(active) = self.active_profile.as_mut() else {
            return Vec::new();
        };
        let ep = endpoint_of(active.session.get());
        if let Ok(mem) = MemoryObject::new(64 * 1024) {
            let mut req_wire = [0u8; 64];
            let mut resources = ResourceTransferBuilder::new();
            if let Ok(slot) = resources.push_duplicate(mem.as_handle()) {
                if let Ok(mut inv) = profile_session::submit_read_batch(
                    &ep,
                    &profile_session::read_batch_request {
                        buffer: slot,
                        offset: 0,
                        capacity_bytes: 64 * 1024,
                    },
                    resources,
                    &mut req_wire,
                    0,
                ) {
                    if servicekit::wait_for_completion(inv.get(), 100_000) {
                        let mut resp_wire = [0u8; 128];
                        if let Ok(resp) =
                            profile_session::take_read_batch(&mut inv, &mut resp_wire)
                        {
                            if resp.written_bytes > 0 {
                                if let Ok(mapped) = naos_memory::map_read(
                                    mem.as_handle(),
                                    resp.written_bytes as usize,
                                ) {
                                    let batch = parse_perf_batch(mapped.as_slice());
                                    active.samples.extend(batch);
                                    if active.samples.len() > 8192 {
                                        let drain = active.samples.len() - 8192;
                                        active.samples.drain(..drain);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        let pid = active.pid;
        aggregate_hotspots(
            &active.samples,
            |pc, is_kernel| {
                if is_kernel {
                    (format!("0x{pc:016x}"), "[kernel]".into())
                } else {
                    (format!("0x{pc:016x}"), format!("pid:{pid}"))
                }
            },
            32,
        )
    }

    fn open_control_handle(&self, pid: u64) -> Result<OwnedHandle, ObsError> {
        let ep = endpoint_of(self.system_status.get());
        let mut req_wire = [0u8; 64];
        let mut inv = system_status::submit_open_process_control(
            &ep,
            &system_status::open_process_control_request { pid },
            ResourceTransferBuilder::new(),
            &mut req_wire,
            0,
        )
        .map_err(|e| ObsError(format!("open_process_control submit: {e:?}")))?;
        if !servicekit::wait_for_completion(inv.get(), RPC_TIMEOUT_US) {
            return Err(ObsError("open_process_control timeout".into()));
        }
        let mut resp_wire = [0u8; 128];
        let (resp, mut res) = system_status::take_open_process_control(&mut inv, &mut resp_wire)
            .map_err(|e| ObsError(format!("open_process_control denied/failed: {e:?}")))?;
        res.take(resp.process)
            .ok_or_else(|| ObsError("open_process_control missing handle".into()))
    }
}

impl TelemetrySource for NaosTelemetrySource {
    fn sample(&mut self, include_threads: bool) -> Result<TelemetrySnapshot, ObsError> {
        let raw_sys = self.read_system_status()?;
        let page_size = raw_sys.page_size.max(4096);
        let usable_bytes = raw_sys.usable_pages.saturating_mul(page_size);
        let free_bytes = raw_sys.free_pages.saturating_mul(page_size);
        let memory = MemorySummary {
            page_size,
            total_bytes: usable_bytes,
            used_bytes: usable_bytes.saturating_sub(free_bytes),
            free_bytes,
            available_bytes: raw_sys.available_pages.saturating_mul(page_size),
            shared_bytes: raw_sys.shared_pages.saturating_mul(page_size),
            anonymous_bytes: raw_sys.anonymous_pages.saturating_mul(page_size),
            file_cache_bytes: raw_sys.file_cache_pages.saturating_mul(page_size),
            kernel_bytes: raw_sys.kernel_pages.saturating_mul(page_size),
            kernel_heap_bytes: raw_sys.kernel_heap_pages.saturating_mul(page_size),
            kernel_stack_bytes: raw_sys.kernel_stack_owned_pages.saturating_mul(page_size),
            page_table_bytes: raw_sys.page_table_pages.saturating_mul(page_size),
            dma_pinned_bytes: raw_sys.dma_unique_pinned_pages.saturating_mul(page_size),
        };

        let mut buddy = [BuddyOrderStats::default(); 12];
        for i in 0..12 {
            buddy[i] = BuddyOrderStats {
                order: i as u32,
                free_blocks: raw_sys.buddy_free_blocks[i],
                allocations: raw_sys.buddy_allocations[i],
                frees: raw_sys.buddy_frees[i],
                failures: raw_sys.allocation_failures_by_order[i],
            };
        }

        let slab_count = (raw_sys.slab_cache_count as usize).min(raw_sys.slab_caches.len());
        let mut slab_caches = Vec::with_capacity(slab_count);
        for cache in &raw_sys.slab_caches[..slab_count] {
            slab_caches.push(SlabCacheSample {
                name: cstr_from_bytes(&cache.name),
                object_size: cache.object_size,
                active_objects: cache.active_objects,
                total_objects: cache.total_objects,
                empty_slabs: cache.empty_slabs,
                allocations: cache.allocations,
                frees: cache.frees,
                allocation_failures: cache.allocation_failures,
                per_cpu_cache_objects: cache.per_cpu_cache_objects,
            });
        }

        let cpus = self.read_cpus(raw_sys.cpu_count);
        let proc_io = self.read_vfs_process_io();
        let mut processes = self.read_process_snapshot(&proc_io)?;
        let threads = self.read_threads_and_cmdlines(&mut processes, include_threads);
        let services = self.read_services();
        let mounts = self.read_mounts();
        let block_devices = self.read_block_devices();
        let net_devices = self.read_net_devices();
        let hotspots = self.poll_profile_hotspots();

        let has_load = (raw_sys.flags & SYSTEM_STATUS_FLAG_HAS_LOAD_AVERAGE) != 0;
        let system = SystemSample {
            sample_time_ns: raw_sys.sample_time_ns,
            uptime_ns: raw_sys.sample_time_ns,
            cpu_count: raw_sys.cpu_count,
            process_count: raw_sys.process_count,
            thread_count: raw_sys.thread_count,
            load_avg: [
                raw_sys.load_avg_1m as f64 / 1000.0,
                raw_sys.load_avg_5m as f64 / 1000.0,
                raw_sys.load_avg_15m as f64 / 1000.0,
            ],
            has_load_average: has_load,
            memory,
            page_faults: raw_sys.page_faults,
            cow_faults: raw_sys.cow_faults,
            tlb_shootdowns: raw_sys.tlb_shootdowns,
            allocation_requests: raw_sys.allocation_requests,
            allocation_failures: raw_sys.allocation_failures,
            ipc_calls: raw_sys.ipc_calls,
            ipc_replies: raw_sys.ipc_replies,
            ipc_failures: raw_sys.ipc_failures,
            ipc_timeouts: raw_sys.ipc_timeouts,
            ipc_bytes_copied: raw_sys.ipc_bytes_copied,
            buddy,
            slab_caches,
            cpus,
        };

        Ok(TelemetrySnapshot {
            system,
            processes,
            threads,
            services,
            mounts,
            block_devices,
            net_devices,
            hotspots,
        })
    }
}

impl ProcessControl for NaosTelemetrySource {
    fn terminate_process(&mut self, pid: u64, force_kill: bool) -> Result<(), ObsError> {
        let proc_handle = self.open_control_handle(pid)?;
        let ep = endpoint_of(proc_handle.get());
        let mut req_wire = [0u8; 64];
        let mut inv = process::submit_terminate(
            &ep,
            &process::terminate_request {
                mode: if force_kill { 2 } else { 1 },
            },
            ResourceTransferBuilder::new(),
            &mut req_wire,
            0,
        )
        .map_err(|e| ObsError(format!("Process.terminate submit: {e:?}")))?;
        if !servicekit::wait_for_completion(inv.get(), RPC_TIMEOUT_US) {
            return Err(ObsError("Process.terminate timeout".into()));
        }
        let mut resp_wire = [0u8; 64];
        process::take_terminate(&mut inv, &mut resp_wire)
            .map_err(|e| ObsError(format!("Process.terminate failed: {e:?}")))?;
        Ok(())
    }

    fn set_process_nice(&mut self, pid: u64, nice: i32) -> Result<i32, ObsError> {
        let proc_handle = self.open_control_handle(pid)?;
        let ep = endpoint_of(proc_handle.get());
        let mut req_wire = [0u8; 64];
        let mut inv = process::submit_set_nice(
            &ep,
            &process::set_nice_request { tid: 0, nice },
            ResourceTransferBuilder::new(),
            &mut req_wire,
            0,
        )
        .map_err(|e| ObsError(format!("Process.set_nice submit: {e:?}")))?;
        if !servicekit::wait_for_completion(inv.get(), RPC_TIMEOUT_US) {
            return Err(ObsError("Process.set_nice timeout".into()));
        }
        let mut resp_wire = [0u8; 64];
        let resp = process::take_set_nice(&mut inv, &mut resp_wire)
            .map_err(|e| ObsError(format!("Process.set_nice failed: {e:?}")))?;
        Ok(resp.effective_nice)
    }

    fn set_process_affinity(&mut self, pid: u64, cpu_mask: u64) -> Result<u64, ObsError> {
        let proc_handle = self.open_control_handle(pid)?;
        let ep = endpoint_of(proc_handle.get());
        let mut req_wire = [0u8; 64];
        let mut inv = process::submit_set_cpu_affinity(
            &ep,
            &process::set_cpu_affinity_request { tid: 0, cpu_mask },
            ResourceTransferBuilder::new(),
            &mut req_wire,
            0,
        )
        .map_err(|e| ObsError(format!("Process.set_cpu_affinity submit: {e:?}")))?;
        if !servicekit::wait_for_completion(inv.get(), RPC_TIMEOUT_US) {
            return Err(ObsError("Process.set_cpu_affinity timeout".into()));
        }
        let mut resp_wire = [0u8; 64];
        let resp = process::take_set_cpu_affinity(&mut inv, &mut resp_wire)
            .map_err(|e| ObsError(format!("Process.set_cpu_affinity failed: {e:?}")))?;
        Ok(resp.effective_mask)
    }

    fn start_profile(&mut self, pid: u64) -> Result<(), ObsError> {
        self.stop_profile();
        let obs = self
            .observation
            .as_ref()
            .ok_or_else(|| ObsError("ProcessObservation unavailable".into()))?;
        let obs_ep = endpoint_of(obs.get());
        let mut req_wire = [0u8; 64];
        let mut inv = process_observation::submit_claim_profile(
            &obs_ep,
            &process_observation::claim_profile_request {
                target_instance: pid,
            },
            ResourceTransferBuilder::new(),
            &mut req_wire,
            0,
        )
        .map_err(|e| ObsError(format!("ProcessObservation.claim_profile submit: {e:?}")))?;
        if !servicekit::wait_for_completion(inv.get(), RPC_TIMEOUT_US) {
            return Err(ObsError("ProcessObservation.claim_profile timeout".into()));
        }
        let mut resp_wire = [0u8; 128];
        let (resp, mut res) =
            process_observation::take_claim_profile(&mut inv, &mut resp_wire)
                .map_err(|e| ObsError(format!("ProcessObservation.claim_profile failed: {e:?}")))?;
        let proc_view = res
            .take(resp.view)
            .ok_or_else(|| ObsError("ProcessObservation missing view handle".into()))?;
        let proc_ep = endpoint_of(proc_view.get());
        let mut snap_req_wire = [0u8; 32];
        let mut snap_inv = process::submit_snapshot_images(
            &proc_ep,
            &process::snapshot_images_request {},
            ResourceTransferBuilder::new(),
            &mut snap_req_wire,
            0,
        )
        .map_err(|e| ObsError(format!("Process.snapshot_images submit: {e:?}")))?;
        if !servicekit::wait_for_completion(snap_inv.get(), RPC_TIMEOUT_US) {
            return Err(ObsError("Process.snapshot_images timeout".into()));
        }
        let mut snap_resp_wire = [0u8; 128];
        let (snap_resp, _snap_res) = process::take_snapshot_images(&mut snap_inv, &mut snap_resp_wire)
            .map_err(|e| ObsError(format!("Process.snapshot_images failed: {e:?}")))?;
        let mut p_wire = [0u8; 512];
        let mut p_inv = process::submit_open_profile(
            &proc_ep,
            &process::open_profile_request {
                exec_generation: snap_resp.exec_generation,
                mapping_generation: snap_resp.mapping_generation,
                sample_hz: 99,
                duration_ns: 60_000_000_000,
                tids: Vec::new(),
                cpus: Vec::new(),
                mode_mask: 1,
                user_stack_bytes: 0,
                kernel_max_frames: 0,
            },
            ResourceTransferBuilder::new(),
            &mut p_wire,
            0,
        )
        .map_err(|e| ObsError(format!("Process.open_profile submit: {e:?}")))?;
        if !servicekit::wait_for_completion(p_inv.get(), RPC_TIMEOUT_US) {
            return Err(ObsError("Process.open_profile timeout".into()));
        }
        let mut p_resp_wire = [0u8; 128];
        let (p_resp, mut p_res) = process::take_open_profile(&mut p_inv, &mut p_resp_wire)
            .map_err(|e| ObsError(format!("Process.open_profile failed: {e:?}")))?;
        let session = p_res
            .take(p_resp.session)
            .ok_or_else(|| ObsError("Process.open_profile missing session".into()))?;
        self.active_profile = Some(ActiveProfile {
            pid,
            session,
            samples: Vec::new(),
        });
        Ok(())
    }

    fn stop_profile(&mut self) {
        if let Some(active) = self.active_profile.take() {
            let ep = endpoint_of(active.session.get());
            let mut req_wire = [0u8; 32];
            if let Ok(mut inv) = profile_session::submit_stop(
                &ep,
                &profile_session::stop_request {},
                ResourceTransferBuilder::new(),
                &mut req_wire,
                0,
            ) {
                if servicekit::wait_for_completion(inv.get(), 100_000) {
                    let mut resp = [0u8; 64];
                    let _ = profile_session::take_stop(&mut inv, &mut resp);
                }
            }
        }
    }
}

fn read_cmdline(proc_ep: &ProtocolClientEndpoint, scratch: &MemoryObject) -> Option<String> {
    let mut req_wire = [0u8; 64];
    let mut resources = ResourceTransferBuilder::new();
    let slot = resources.push_duplicate(scratch.as_handle()).ok()?;
    let mut inv = process::submit_get_command_line(
        proc_ep,
        &process::get_command_line_request {
            size: 8192,
            buffer: slot,
        },
        resources,
        &mut req_wire,
        0,
    )
    .ok()?;
    if !servicekit::wait_for_completion(inv.get(), 200_000) {
        return None;
    }
    let mut resp_wire = [0u8; 128];
    let resp = process::take_get_command_line(&mut inv, &mut resp_wire).ok()?;
    if resp.actual_bytes == 0 {
        return None;
    }
    let mapped = naos_memory::map_read(scratch.as_handle(), resp.actual_bytes as usize).ok()?;
    Some(cstr_from_bytes(mapped.as_slice()))
}

fn collect_process_threads(
    proc_ep: &ProtocolClientEndpoint,
    pid: u64,
    scratch: &MemoryObject,
    out: &mut Vec<ThreadSample>,
) {
    let mut after_tid = 0u64;
    loop {
        let mut req_wire = [0u8; 64];
        let mut resources = ResourceTransferBuilder::new();
        let Ok(slot) = resources.push_duplicate(scratch.as_handle()) else {
            break;
        };
        let Ok(mut inv) = process::submit_list_threads(
            proc_ep,
            &process::list_threads_request {
                after_tid,
                size: 8192,
                buffer: slot,
            },
            resources,
            &mut req_wire,
            0,
        ) else {
            break;
        };
        if !servicekit::wait_for_completion(inv.get(), 200_000) {
            break;
        }
        let mut resp_wire = vec![0u8; 8192];
        let Ok(resp) = process::take_list_threads(&mut inv, &mut resp_wire) else {
            break;
        };
        let names = if resp.name_bytes > 0 {
            naos_memory::map_read(scratch.as_handle(), resp.name_bytes as usize).ok()
        } else {
            None
        };
        for thd in &resp.threads {
            let name = names
                .as_ref()
                .and_then(|m| {
                    let start = thd.name_offset as usize;
                    let len = thd.name_bytes as usize;
                    m.as_slice().get(start..start + len)
                })
                .map(cstr_from_bytes)
                .unwrap_or_else(|| format!("tid-{}", thd.tid));
            out.push(ThreadSample {
                pid,
                tid: thd.tid,
                name,
                state: map_thread_state(thd.state),
                cpu_id: thd.cpu_id,
                static_priority: thd.static_priority,
                nice: thd.dynamic_priority,
                cpu_affinity_mask: thd.cpu_affinity_mask,
                user_time_us: thd.user_time_us,
                system_time_us: thd.system_time_us,
                runnable_time_ns: thd.runnable_time_ns,
                blocked_time_ns: thd.blocked_time_ns,
                context_switches: thd.context_switches,
                preemptions: thd.preemptions,
                migrations_in: thd.migrations_in,
                migrations_out: thd.migrations_out,
                ipc_calls: thd.ipc_calls,
                wait_reason: WaitReason::from_raw(thd.wait_reason),
            });
        }
        if resp.next_after_tid == 0 {
            break;
        }
        after_tid = resp.next_after_tid;
    }
}
