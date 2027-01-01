//! Worker-side `MountControl`, `Directory`, and `File` protocol server for
//! `ext4d` (doc/USERSPACE_EXT4_ADR.md §4–§5).
//!
//! Open directory and file bindings hold native ext4 inode numbers (`ino`),
//! so cross-directory renames never break open handles and `st_ino` stays
//! stable across renames.

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use naos_idl::directory::{self, DirectoryHandler};
use naos_idl::file::{self, FileHandler};
use naos_idl::mount_control as control;
use naos_idl::{
    CallError, DispatchOutcome, FailInvocation, MethodReply, OwnedHandle, ProtocolClientEndpoint,
    ProtocolServerEndpoint, ReceivedResources, ResourceSlot, ResourceTransferBuilder,
    ResponderHandle, receive_request,
};
use naos_sys as sys;

use crate::block::BlockClient;
use crate::core::{
    CREATE_DIRECTORY, Ext4Service, LockRequestOutcome, OPEN_APPEND, OPEN_CREATE, OPEN_DIRECTORY,
    OPEN_EXCL, OPEN_READ, OPEN_TRUNC, OPEN_WRITE, file_stat, stat_value,
};
use crate::errno::{Errno, FsError};
use crate::worker::{Ext4Worker, MetadataUpdateSpec, NodeKind, ROOT_INO};

pub use control::{PROTOCOL_RIGHTS, PROTOCOL_SCOPE, PROTOCOL_UUID};

const MAX_WIRE_BYTES: usize = 65_536;
const LOOKUP_NOFOLLOW: u64 = 1;
const OPEN_CHROOT: u64 = 1 << 63;

const MOUNT_METRICS_VALID_OPERATIONS: u64 = 1 << 0;
const MOUNT_METRICS_VALID_BYTES: u64 = 1 << 1;
const MOUNT_METRICS_VALID_CACHE: u64 = 1 << 2;
const MOUNT_METRICS_VALID_BLOCK_READ: u64 = 1 << 3;
const MOUNT_METRICS_VALID_BLOCK_WRITE: u64 = 1 << 4;
const MOUNT_METRICS_VALID_BLOCK_FLUSH: u64 = 1 << 5;
const MOUNT_METRICS_VALID_ERRORS: u64 = 1 << 6;
const MOUNT_METRICS_VALID_SAMPLE_TIME: u64 = 1 << 7;
const MOUNT_METRICS_VALID_CAPACITY: u64 = 1 << 8;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NodeKey {
    pub node_id: u64,
    pub generation: u64,
}

impl NodeKey {
    pub const ZERO: Self = Self {
        node_id: 0,
        generation: 0,
    };

    pub fn from_ino(ino: u32, generation: u64) -> Self {
        Self {
            node_id: u64::from(ino),
            generation: generation.max(1),
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct ProcessIoBytes {
    read_bytes: u64,
    write_bytes: u64,
}

#[derive(Default)]
struct ProcessIoTable {
    by_pid: BTreeMap<u64, ProcessIoBytes>,
    staged_by_pid: BTreeMap<u64, ProcessIoBytes>,
}

impl ProcessIoTable {
    fn record_read(&mut self, pid: u64, bytes: u64) {
        if pid == 0 || bytes == 0 {
            return;
        }
        let entry = self.by_pid.entry(pid).or_default();
        entry.read_bytes = entry.read_bytes.saturating_add(bytes);
    }

    fn record_write(&mut self, pid: u64, bytes: u64) {
        if pid == 0 || bytes == 0 {
            return;
        }
        let entry = self.by_pid.entry(pid).or_default();
        entry.write_bytes = entry.write_bytes.saturating_add(bytes);
    }

    fn get(&self, pid: u64) -> ProcessIoBytes {
        let mut value = self.by_pid.get(&pid).copied().unwrap_or_default();
        if let Some(staged) = self.staged_by_pid.get(&pid) {
            value.read_bytes = value.read_bytes.saturating_add(staged.read_bytes);
            value.write_bytes = value.write_bytes.saturating_add(staged.write_bytes);
        }
        value
    }

    fn take(&mut self, pid: u64) -> ProcessIoBytes {
        let newly_recorded = self.by_pid.remove(&pid).unwrap_or_default();
        let staged = self.staged_by_pid.entry(pid).or_default();
        staged.read_bytes = staged.read_bytes.saturating_add(newly_recorded.read_bytes);
        staged.write_bytes = staged
            .write_bytes
            .saturating_add(newly_recorded.write_bytes);
        *staged
    }

    fn finish(&mut self, pid: u64) {
        self.staged_by_pid.remove(&pid);
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct FsOperationMetrics {
    open_ops: u64,
    read_ops: u64,
    read_bytes: u64,
    write_ops: u64,
    write_bytes: u64,
    stat_ops: u64,
    getdents_ops: u64,
    errors: u64,
}

#[derive(Clone, Copy)]
enum FsOperation {
    Open,
    Read,
    Write,
    Stat,
    Getdents,
}

struct FsOperationGuard {
    metrics: Rc<Cell<FsOperationMetrics>>,
    operation: FsOperation,
    completed: bool,
}

impl FsOperationGuard {
    fn new(metrics: Rc<Cell<FsOperationMetrics>>, operation: FsOperation) -> Self {
        let mut current = metrics.get();
        match operation {
            FsOperation::Open => current.open_ops = current.open_ops.saturating_add(1),
            FsOperation::Read => current.read_ops = current.read_ops.saturating_add(1),
            FsOperation::Write => current.write_ops = current.write_ops.saturating_add(1),
            FsOperation::Stat => current.stat_ops = current.stat_ops.saturating_add(1),
            FsOperation::Getdents => current.getdents_ops = current.getdents_ops.saturating_add(1),
        }
        metrics.set(current);
        Self {
            metrics,
            operation,
            completed: false,
        }
    }

    fn complete(mut self, bytes: u64) {
        self.completed = true;
        if bytes == 0 {
            return;
        }
        let mut current = self.metrics.get();
        match self.operation {
            FsOperation::Read => current.read_bytes = current.read_bytes.saturating_add(bytes),
            FsOperation::Write => current.write_bytes = current.write_bytes.saturating_add(bytes),
            FsOperation::Open | FsOperation::Stat | FsOperation::Getdents => {}
        }
        self.metrics.set(current);
    }
}

impl Drop for FsOperationGuard {
    fn drop(&mut self) {
        if !self.completed {
            let mut current = self.metrics.get();
            current.errors = current.errors.saturating_add(1);
            self.metrics.set(current);
        }
    }
}

fn fail(error: FsError) -> FailInvocation {
    FailInvocation::domain(-(error.errno.to_i32() as i64))
}

fn request_region(incoming: &naos_idl::IncomingRequest<'_>) -> Option<sys::Handle> {
    ResourceSlot::new(0)
        .and_then(|slot| incoming.resources.get(slot))
        .map(OwnedHandle::get)
}

fn strip_nul(raw: &[u8]) -> &[u8] {
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    &raw[..end]
}

fn region_handle(region: Option<sys::Handle>) -> Result<sys::Handle, FailInvocation> {
    region.ok_or_else(|| fail(FsError::new(Errno::EInval)))
}

struct DirectoryBinding {
    endpoint: ProtocolServerEndpoint,
    ino: u32,
    path: String,
    anchor: bool,
    read_only: bool,
    scratch: Vec<u8>,
}

struct FileBinding {
    endpoint: ProtocolServerEndpoint,
    description_id: u64,
    read_only: bool,
    regions: servicekit::session_region::RegisteredRegionTable,
}

struct PendingLockReply {
    session: u64,
    responder: ResponderHandle,
}

/// NaOS `MountControl` + `Directory` + `File` server backed by `Ext4Service`.
pub struct MountControlServer<D: BlockClient + 'static> {
    control: ProtocolServerEndpoint,
    service: Option<Ext4Service<D>>,
    directories: Vec<DirectoryBinding>,
    files: Vec<FileBinding>,
    pending_directories: Vec<DirectoryBinding>,
    pending_files: Vec<FileBinding>,
    pending_locks: BTreeMap<u64, PendingLockReply>,
    mutation_namespace: Option<Rc<ProtocolClientEndpoint>>,
    backend_generation: u64,
    request_wire: Vec<u8>,
    reply_wire: Vec<u8>,
    metrics: Rc<Cell<FsOperationMetrics>>,
    metrics_sequence: u64,
    process_io: Rc<RefCell<ProcessIoTable>>,
    lookup_name: Vec<u8>,
    shutdown_pending: bool,
    stopped: bool,
}

impl<D: BlockClient + 'static> MountControlServer<D> {
    /// # Safety
    /// `raw` must be a valid `MountControl` server endpoint handle.
    pub unsafe fn from_raw(raw: sys::Handle) -> Self {
        Self {
            control: unsafe { ProtocolServerEndpoint::from_raw(raw) },
            service: None,
            directories: Vec::new(),
            files: Vec::new(),
            pending_directories: Vec::new(),
            pending_files: Vec::new(),
            pending_locks: BTreeMap::new(),
            mutation_namespace: None,
            backend_generation: 1,
            request_wire: vec![0u8; MAX_WIRE_BYTES],
            reply_wire: vec![0u8; MAX_WIRE_BYTES],
            metrics: Rc::new(Cell::new(FsOperationMetrics::default())),
            metrics_sequence: 0,
            process_io: Rc::new(RefCell::new(ProcessIoTable::default())),
            lookup_name: Vec::new(),
            shutdown_pending: false,
            stopped: false,
        }
    }

    pub fn install_worker(&mut self, worker: Ext4Worker<D>) {
        self.service = Some(Ext4Service::new(worker));
    }

    pub fn set_device_id(&mut self, device_id: u64) {
        if let Some(service) = self.service.as_mut() {
            service.worker_mut().set_device_id(device_id);
        }
    }

    pub fn add_directory_endpoint(&mut self, endpoint: ProtocolServerEndpoint) {
        self.directories.push(DirectoryBinding {
            endpoint,
            ino: ROOT_INO,
            path: String::from("/"),
            anchor: true,
            read_only: false,
            scratch: Vec::new(),
        });
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    pub fn shutdown_worker(&mut self) {
        if let Some(service) = self.service.as_ref() {
            let _ = service.worker().shutdown();
        }
    }

    pub fn trim_caches(&self, critical: bool) -> (usize, usize) {
        self.service
            .as_ref()
            .map(|service| service.trim_caches(critical))
            .unwrap_or((0, 0))
    }

    pub fn wait_handles(&self) -> Vec<sys::Handle> {
        let mut handles = Vec::with_capacity(1 + self.directories.len() + self.files.len());
        handles.push(self.control.get());
        for dir in &self.directories {
            handles.push(dir.endpoint.get());
        }
        for file in &self.files {
            handles.push(file.endpoint.get());
        }
        handles
    }

    fn add_directory_binding(
        &mut self,
        ino: u32,
        path: String,
        anchor: bool,
        read_only: bool,
    ) -> Result<(ResourceSlot, ResourceTransferBuilder<'static>), FailInvocation> {
        let (client, server) =
            directory::create_endpoints(None).map_err(|_| fail(FsError::new(Errno::EIo)))?;
        let client = unsafe { OwnedHandle::from_raw(client.into_raw()) };
        let mut transfer = ResourceTransferBuilder::new();
        let slot = transfer
            .push_move(client)
            .map_err(|_| fail(FsError::new(Errno::EIo)))?;
        self.pending_directories.push(DirectoryBinding {
            endpoint: server,
            ino,
            path,
            anchor,
            read_only,
            scratch: Vec::new(),
        });
        Ok((slot, transfer))
    }

    fn flush_pending(&mut self) {
        self.directories.append(&mut self.pending_directories);
        self.files.append(&mut self.pending_files);
        if let Some(service) = self.service.as_mut() {
            for grant in service.take_pending_grants() {
                if let Some(mut reply) = self.pending_locks.remove(&grant.responder) {
                    let _ = reply.responder.reply(&[], &[]);
                }
            }
        }
    }

    fn serve_control(&mut self, incoming: naos_idl::IncomingRequest<'_>) -> Result<(), sys::Status> {
        let mut reply_wire = core::mem::take(&mut self.reply_wire);
        let result = control::dispatch(self, incoming, &mut reply_wire);
        self.reply_wire = reply_wire;
        if self.shutdown_pending {
            self.stopped = matches!(&result, Ok(DispatchOutcome::Completed));
            self.shutdown_pending = false;
            if self.stopped {
                self.shutdown_worker();
            }
        }
        match result {
            Ok(_) => Ok(()),
            Err(CallError::Status(status)) => Err(status),
            Err(_) => Err(sys::STATUS_INVALID_ARGUMENT),
        }
    }

    pub fn serve_once(&mut self) -> Result<bool, sys::Status> {
        if self.stopped {
            return Ok(false);
        }
        let mut worked = false;

        // 1. Poll MountControl channel.
        let mut wire = core::mem::take(&mut self.request_wire);
        match receive_request(&self.control, &mut wire) {
            Ok(incoming) => {
                worked = true;
                self.serve_control(incoming)?;
                self.flush_pending();
                if self.stopped {
                    self.request_wire = wire;
                    return Ok(true);
                }
            }
            Err(CallError::Status(sys::STATUS_WOULD_BLOCK)) => {}
            Err(CallError::Status(sys::STATUS_PEER_CLOSED)) => {
                self.shutdown_worker();
                self.stopped = true;
                self.request_wire = wire;
                return Ok(true);
            }
            Err(_) => {}
        }
        self.request_wire = wire;

        // 2. Poll File channels first so closed descriptors reclaim orphans
        //    before any Directory unlink/rmdir runs.
        let mut f = 0;
        while f < self.files.len() {
            let mut w = core::mem::take(&mut self.request_wire);
            match receive_request(&self.files[f].endpoint, &mut w) {
                Ok(mut incoming) => {
                    worked = true;
                    if incoming.method_id == file::METHOD_FLOCK {
                        let session = self.files[f].description_id;
                        self.handle_file_flock(session, &mut incoming);
                    } else if let Some(service) = self.service.as_mut() {
                        let region = request_region(&incoming);
                        let caller_pid = incoming.caller_pid;
                        let description_id = self.files[f].description_id;
                        let read_only = self.files[f].read_only;
                        let mut ctx = FileContext {
                            service,
                            description_id,
                            read_only,
                            regions: &mut self.files[f].regions,
                            region,
                            caller_pid,
                            metrics: Rc::clone(&self.metrics),
                            process_io: Rc::clone(&self.process_io),
                        };
                        let _ = file::dispatch(&mut ctx, incoming, &mut self.reply_wire);
                    }
                    self.flush_pending();
                    f += 1;
                }
                Err(CallError::Status(sys::STATUS_WOULD_BLOCK)) => {
                    f += 1;
                }
                Err(_) => {
                    let removed = self.files.swap_remove(f);
                    self.pending_locks
                        .retain(|_, pending| pending.session != removed.description_id);
                    if let Some(service) = self.service.as_mut() {
                        service.remove_description(removed.description_id);
                    }
                    self.flush_pending();
                }
            }
            self.request_wire = w;
        }

        // 3. Poll Directory channels.
        let mut i = 0;
        while i < self.directories.len() {
            let mut w = core::mem::take(&mut self.request_wire);
            match receive_request(&self.directories[i].endpoint, &mut w) {
                Ok(incoming) => {
                    worked = true;
                    let region = request_region(&incoming);
                    let caller_uid = incoming.caller_euid;
                    let caller_gid = incoming.caller_egid;
                    if let Some(service) = self.service.as_mut() {
                        let mut ctx = DirectoryContext {
                            service,
                            state: &mut self.directories[i],
                            pending_dirs: &mut self.pending_directories,
                            pending_files: &mut self.pending_files,
                            mutation_namespace: self.mutation_namespace.clone(),
                            backend_generation: self.backend_generation,
                            region,
                            caller_uid,
                            caller_gid,
                            metrics: Rc::clone(&self.metrics),
                        };
                        let _ = directory::dispatch(&mut ctx, incoming, &mut self.reply_wire);
                    }
                    self.flush_pending();
                    i += 1;
                }
                Err(CallError::Status(sys::STATUS_WOULD_BLOCK)) => {
                    i += 1;
                }
                Err(_) => {
                    self.directories.swap_remove(i);
                }
            }
            self.request_wire = w;
        }

        Ok(worked)
    }

    fn handle_file_flock(&mut self, session: u64, incoming: &mut naos_idl::IncomingRequest<'_>) {
        let Some(mut responder) = incoming.responder.take() else {
            return;
        };
        let Ok(req) = file::decode_flock_request(incoming.wire) else {
            let _ = responder.fail(FailInvocation::protocol_violation());
            return;
        };
        if file::validate_flock_request_received_resources(&req, &incoming.resources).is_err() {
            let _ = responder.fail(FailInvocation::protocol_violation());
            return;
        }
        let responder_id = responder.get();
        let Some(service) = self.service.as_mut() else {
            let _ = responder.fail(fail(FsError::new(Errno::EIo)));
            return;
        };
        match service.flock(session, req.operation, req.flags, responder_id) {
            Ok(LockRequestOutcome::Granted) => {
                self.flush_pending();
                let _ = responder.reply(&[], &[]);
            }
            Ok(LockRequestOutcome::WouldBlock) => {
                let _ = responder.fail(fail(FsError::new(Errno::EWouldBlock)));
            }
            Ok(LockRequestOutcome::Queued { .. }) => {
                self.pending_locks
                    .insert(responder_id, PendingLockReply { session, responder });
            }
            Err(err) => {
                let _ = responder.fail(fail(err));
            }
        }
    }
}

impl<D: BlockClient + 'static> control::MountControlHandler for MountControlServer<D> {
    fn bind_root<'s>(
        &'s mut self,
        _request: control::bind_root_request,
    ) -> Result<MethodReply<'s, control::bind_root_response>, FailInvocation> {
        let ro = self
            .service
            .as_ref()
            .is_some_and(|s| s.worker().is_read_only());
        let (directory, resources) = self.add_directory_binding(ROOT_INO, "/".into(), true, ro)?;
        Ok(MethodReply::with_resources(
            control::bind_root_response { directory },
            resources,
        ))
    }

    fn bind_node<'s>(
        &'s mut self,
        request: control::bind_node_request,
        request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, control::bind_node_response>, FailInvocation> {
        if request.flags != 0 || request.node.node_id == 0 || request.node.generation == 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        let binding = request_resources
            .take(request.binding)
            .ok_or_else(|| fail(FsError::new(Errno::EInval)))?;
        self.mutation_namespace = Some(Rc::new(unsafe {
            ProtocolClientEndpoint::from_raw(binding.into_raw())
        }));
        self.backend_generation = request.node.generation;

        let ro = self
            .service
            .as_ref()
            .is_some_and(|s| s.worker().is_read_only());
        let (directory, resources) = self.add_directory_binding(ROOT_INO, "/".into(), true, ro)?;
        Ok(MethodReply::with_resources(
            control::bind_node_response { directory },
            resources,
        ))
    }

    fn sync<'s>(
        &'s mut self,
        _request: control::sync_request,
    ) -> Result<MethodReply<'s, control::sync_response>, FailInvocation> {
        let service = self
            .service
            .as_ref()
            .ok_or_else(|| fail(FsError::new(Errno::EIo)))?;
        service.worker().sync().map_err(fail)?;
        Ok(MethodReply::new(control::sync_response {}))
    }

    fn get_metrics<'s>(
        &'s mut self,
        _request: control::get_metrics_request,
    ) -> Result<MethodReply<'s, control::get_metrics_response>, FailInvocation> {
        let service = self
            .service
            .as_ref()
            .ok_or_else(|| fail(FsError::new(Errno::EIo)))?;
        let operations = self.metrics.get();
        let backend = service.backend_stats();
        let cap = service.worker().statfs().ok();
        self.metrics_sequence = self.metrics_sequence.saturating_add(1);
        let sample_time_ns = servicekit::monotonic_ticks().saturating_mul(1_000);
        let clock_domain = if sample_time_ns == 0 { 0 } else { 1 };
        let (block_size, total_blocks, free_blocks, total_inodes, free_inodes) =
            cap.unwrap_or((0, 0, 0, 0, 0));
        Ok(MethodReply::new(control::get_metrics_response {
            value: control::MountMetrics {
                backend_generation: self.backend_generation,
                validity: MOUNT_METRICS_VALID_OPERATIONS
                    | MOUNT_METRICS_VALID_BYTES
                    | MOUNT_METRICS_VALID_CACHE
                    | MOUNT_METRICS_VALID_BLOCK_READ
                    | MOUNT_METRICS_VALID_BLOCK_WRITE
                    | MOUNT_METRICS_VALID_BLOCK_FLUSH
                    | MOUNT_METRICS_VALID_ERRORS
                    | if clock_domain == 0 {
                        0
                    } else {
                        MOUNT_METRICS_VALID_SAMPLE_TIME
                    }
                    | if cap.is_some() {
                        MOUNT_METRICS_VALID_CAPACITY
                    } else {
                        0
                    },
                open_ops: operations.open_ops,
                read_ops: operations.read_ops,
                read_bytes: operations.read_bytes,
                write_ops: operations.write_ops,
                write_bytes: operations.write_bytes,
                stat_ops: operations.stat_ops,
                getdents_ops: operations.getdents_ops,
                cache_hits: backend.cache_hits,
                cache_misses: backend.cache_misses,
                backend_read_ops: backend.backend_read_ops,
                backend_read_bytes: backend.backend_read_bytes,
                backend_read_time_ns: 0,
                backend_write_ops: backend.backend_write_ops,
                backend_write_bytes: backend.backend_write_bytes,
                backend_write_time_ns: 0,
                backend_flush_ops: backend.backend_flush_ops,
                backend_flush_time_ns: 0,
                errors: operations.errors,
                backend_errors: backend.backend_errors,
                sample_sequence: self.metrics_sequence,
                sample_time_ns,
                clock_domain,
                block_size,
                total_blocks,
                free_blocks,
                total_inodes,
                free_inodes,
            },
        }))
    }

    fn get_process_io<'s>(
        &'s mut self,
        request: control::get_process_io_request,
    ) -> Result<MethodReply<'s, control::get_process_io_response>, FailInvocation> {
        let value = self.process_io.borrow().get(request.pid);
        Ok(MethodReply::new(control::get_process_io_response {
            value: control::ProcessIoMetrics {
                backend_generation: self.backend_generation,
                read_bytes: value.read_bytes,
                write_bytes: value.write_bytes,
            },
        }))
    }

    fn take_process_io<'s>(
        &'s mut self,
        request: control::take_process_io_request,
    ) -> Result<MethodReply<'s, control::take_process_io_response>, FailInvocation> {
        let value = self.process_io.borrow_mut().take(request.pid);
        Ok(MethodReply::new(control::take_process_io_response {
            value: control::ProcessIoMetrics {
                backend_generation: self.backend_generation,
                read_bytes: value.read_bytes,
                write_bytes: value.write_bytes,
            },
        }))
    }

    fn finish_process_io<'s>(
        &'s mut self,
        request: control::finish_process_io_request,
    ) -> Result<MethodReply<'s, control::finish_process_io_response>, FailInvocation> {
        self.process_io.borrow_mut().finish(request.pid);
        Ok(MethodReply::new(control::finish_process_io_response {}))
    }

    fn list_process_io<'s>(
        &'s mut self,
        request: control::list_process_io_request,
    ) -> Result<MethodReply<'s, control::list_process_io_response>, FailInvocation> {
        let table = self.process_io.borrow();
        let mut pids = Vec::with_capacity(table.by_pid.len() + table.staged_by_pid.len());
        pids.extend(table.by_pid.keys().copied());
        pids.extend(table.staged_by_pid.keys().copied());
        pids.sort_unstable();
        pids.dedup();

        let mut entries = [control::ProcessIoEntry::default(); 64];
        let mut count = 0;
        for pid in pids
            .into_iter()
            .filter(|pid| *pid != 0 && *pid > request.after_pid)
            .take(entries.len())
        {
            let value = table.get(pid);
            entries[count] = control::ProcessIoEntry {
                pid,
                read_bytes: value.read_bytes,
                write_bytes: value.write_bytes,
            };
            count += 1;
        }
        let next_after_pid = if count == entries.len() {
            entries[count - 1].pid
        } else {
            0
        };
        Ok(MethodReply::new(control::list_process_io_response {
            value: control::ProcessIoPage {
                backend_generation: self.backend_generation,
                next_after_pid,
                count: count as u64,
                entries,
            },
        }))
    }

    fn prepare_unmount<'s>(
        &'s mut self,
        _request: control::prepare_unmount_request,
    ) -> Result<MethodReply<'s, control::prepare_unmount_response>, FailInvocation> {
        if self.directories.iter().any(|d| !d.anchor)
            || !self.files.is_empty()
            || !self.pending_directories.is_empty()
            || !self.pending_files.is_empty()
        {
            return Err(fail(FsError::new(Errno::EBusy)));
        }
        Ok(MethodReply::new(control::prepare_unmount_response {}))
    }

    fn shutdown<'s>(
        &'s mut self,
        _request: control::shutdown_request,
    ) -> Result<MethodReply<'s, control::shutdown_response>, FailInvocation> {
        self.shutdown_pending = true;
        Ok(MethodReply::new(control::shutdown_response {}))
    }

    fn lookup_target<'s>(
        &'s mut self,
        request: control::lookup_target_request<'_>,
    ) -> Result<MethodReply<'s, control::lookup_target_response<'s>>, FailInvocation> {
        let path = core::str::from_utf8(strip_nul(request.path))
            .map_err(|_| fail(FsError::new(Errno::EInval)))?;
        let service = self
            .service
            .as_ref()
            .ok_or_else(|| fail(FsError::new(Errno::EIo)))?;
        let worker = service.worker();
        let (parent_ino, leaf) = worker.resolve_parent(ROOT_INO, path).map_err(fail)?;
        let target_key = match worker.lookup_at(parent_ino, leaf.as_bytes()) {
            Ok(ino) => NodeKey::from_ino(ino, self.backend_generation),
            Err(err) if err.errno == Errno::ENoent => NodeKey::ZERO,
            Err(err) => return Err(fail(err)),
        };
        self.lookup_name = leaf.into_bytes();
        Ok(MethodReply::new(control::lookup_target_response {
            parent_dir: control::NodeKey {
                node_id: u64::from(parent_ino),
                generation: self.backend_generation.max(1),
            },
            node: control::NodeKey {
                node_id: target_key.node_id,
                generation: target_key.generation,
            },
            name_size: self.lookup_name.len() as u64,
            name: &self.lookup_name,
        }))
    }
}

struct DirectoryContext<'a, D: BlockClient + 'static> {
    service: &'a mut Ext4Service<D>,
    state: &'a mut DirectoryBinding,
    pending_dirs: &'a mut Vec<DirectoryBinding>,
    pending_files: &'a mut Vec<FileBinding>,
    mutation_namespace: Option<Rc<ProtocolClientEndpoint>>,
    backend_generation: u64,
    region: Option<sys::Handle>,
    caller_uid: u32,
    caller_gid: u32,
    metrics: Rc<Cell<FsOperationMetrics>>,
}

impl<D: BlockClient + 'static> DirectoryContext<'_, D> {
    fn base_ino(&self, path: &str) -> u32 {
        if path.starts_with('/') {
            ROOT_INO
        } else {
            self.state.ino
        }
    }

    fn open_dir(
        &mut self,
        ino: u32,
        path: String,
    ) -> Result<(ResourceSlot, ResourceTransferBuilder<'static>), FailInvocation> {
        let (client, server) =
            directory::create_endpoints(None).map_err(|_| fail(FsError::new(Errno::EIo)))?;
        let client = unsafe { OwnedHandle::from_raw(client.into_raw()) };
        let mut transfer = ResourceTransferBuilder::new();
        let slot = transfer
            .push_move(client)
            .map_err(|_| fail(FsError::new(Errno::EIo)))?;
        self.pending_dirs.push(DirectoryBinding {
            endpoint: server,
            ino,
            path,
            anchor: false,
            read_only: self.state.read_only,
            scratch: Vec::new(),
        });
        Ok((slot, transfer))
    }

    fn open_file(
        &mut self,
        ino: u32,
        generation: u64,
        kind: NodeKind,
        flags: u64,
    ) -> Result<(ResourceSlot, ResourceTransferBuilder<'static>), FailInvocation> {
        let (client, server) =
            file::create_endpoints(None).map_err(|_| fail(FsError::new(Errno::EIo)))?;
        let client = unsafe { OwnedHandle::from_raw(client.into_raw()) };
        let id = self.service.allocate_resource_id();
        self.service
            .open_description_with_id(id, ino, generation, kind, flags);
        let mut transfer = ResourceTransferBuilder::new();
        let slot = transfer
            .push_move(client)
            .map_err(|_| fail(FsError::new(Errno::EIo)))?;
        self.pending_files.push(FileBinding {
            endpoint: server,
            description_id: id,
            read_only: self.state.read_only,
            regions: servicekit::session_region::RegisteredRegionTable::default(),
        });
        Ok((slot, transfer))
    }

    fn begin_ns_mutation(
        &self,
        op: u32,
        old_parent: NodeKey,
        old_target: NodeKey,
        new_parent: NodeKey,
        new_target: NodeKey,
        old_name: &[u8],
        new_name: &[u8],
    ) -> Result<Option<ProtocolClientEndpoint>, FailInvocation> {
        let Some(ns) = self.mutation_namespace.as_ref() else {
            return Ok(None);
        };
        crate::namespace_binding::begin_mutation(
            ns, op, old_parent, old_target, new_parent, new_target, old_name, new_name,
        )
        .map(Some)
        .map_err(|_| fail(FsError::new(Errno::EBusy)))
    }
}

impl<D: BlockClient + 'static> DirectoryHandler for DirectoryContext<'_, D> {
    fn open<'s>(
        &'s mut self,
        r: directory::open_request<'_>,
    ) -> Result<MethodReply<'s, directory::open_response>, FailInvocation> {
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Open);
        let raw_path = core::str::from_utf8(strip_nul(r.path))
            .map_err(|_| fail(FsError::new(Errno::EInval)))?;
        let flags = r.flags & !OPEN_CHROOT;
        let create = (flags & OPEN_CREATE) != 0;
        let excl = (flags & OPEN_EXCL) != 0;
        let trunc = (flags & OPEN_TRUNC) != 0;
        let want_dir = (r.mode & OPEN_DIRECTORY) != 0;
        let want_write = (r.mode & (OPEN_WRITE | OPEN_APPEND)) != 0;

        if (create || trunc || want_write)
            && (self.state.read_only || self.service.worker().is_read_only())
        {
            return Err(fail(FsError::new(Errno::ERofs)));
        }

        let base = self.base_ino(raw_path);
        let trimmed = raw_path.trim_matches('/');
        let ino = if trimmed.is_empty() {
            base
        } else {
            match self.service.worker().lookup_rel(base, trimmed) {
                Ok(found) => {
                    if create && excl {
                        return Err(fail(FsError::new(Errno::EExist)));
                    }
                    found
                }
                Err(err) if err.errno == Errno::ENoent && create => {
                    let (parent_ino, leaf) = self
                        .service
                        .worker()
                        .resolve_parent(base, trimmed)
                        .map_err(fail)?;
                    let parent_key = NodeKey::from_ino(parent_ino, self.backend_generation);
                    let ticket = self.begin_ns_mutation(
                        crate::namespace_binding::OP_CREATE,
                        NodeKey::ZERO,
                        NodeKey::ZERO,
                        parent_key,
                        NodeKey::ZERO,
                        b"",
                        leaf.as_bytes(),
                    )?;
                    let created = self.service.worker().create_at(
                        parent_ino,
                        leaf.as_bytes(),
                        0o644,
                        self.caller_uid,
                        self.caller_gid,
                    );
                    match created {
                        Ok(new_ino) => {
                            if let Some(t) = ticket {
                                let _ = crate::namespace_binding::commit_or_reconcile(&t);
                            }
                            new_ino
                        }
                        Err(e) => {
                            if let Some(t) = ticket {
                                let _ = crate::namespace_binding::abort(&t);
                            }
                            return Err(fail(e));
                        }
                    }
                }
                Err(err) => return Err(fail(err)),
            }
        };

        let st = self.service.worker().stat_ino(ino).map_err(fail)?;
        if st.kind == NodeKind::Directory {
            if want_write || trunc {
                return Err(fail(FsError::new(Errno::EIsDir)));
            }
            let next_path = if raw_path.starts_with('/') {
                String::from(raw_path)
            } else if self.state.path == "/" {
                alloc::format!("/{trimmed}")
            } else if trimmed.is_empty() {
                self.state.path.clone()
            } else {
                alloc::format!("{}/{trimmed}", self.state.path)
            };
            let (slot, t) = self.open_dir(ino, next_path)?;
            operation.complete(0);
            return Ok(MethodReply::with_resources(
                directory::open_response { object: slot },
                t,
            ));
        }

        if want_dir {
            return Err(fail(FsError::new(Errno::ENotDir)));
        }
        if trunc {
            self.service.worker().truncate_ino(ino, 0).map_err(fail)?;
        }
        let (slot, t) = self.open_file(ino, st.generation, st.kind, r.mode)?;
        operation.complete(0);
        Ok(MethodReply::with_resources(
            directory::open_response { object: slot },
            t,
        ))
    }

    fn list<'s>(
        &'s mut self,
        r: directory::list_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, directory::list_response>, FailInvocation> {
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Getdents);
        let window = if r.requested_bytes == 0 {
            65_536
        } else {
            r.requested_bytes
        };
        let window = usize::try_from(window).map_err(|_| fail(FsError::new(Errno::EInval)))?;
        if window == 0 {
            operation.complete(0);
            return Ok(MethodReply::new(directory::list_response {
                next: r.offset,
                count: 0,
                bytes: 0,
            }));
        }
        let handle = region_handle(self.region)?;
        let list_result = servicekit::memory::with_region_write(handle, 0, window, |out| {
            self.service
                .list_dir_page(self.state.ino, r.offset, r.requested_bytes, out)
        });
        let (next, count, bytes) = list_result
            .map_err(|_| fail(FsError::new(Errno::EInval)))?
            .map_err(fail)?;
        operation.complete(bytes);
        Ok(MethodReply::new(directory::list_response {
            next,
            count,
            bytes,
        }))
    }

    fn stat<'s>(
        &'s mut self,
        _: directory::stat_request,
    ) -> Result<MethodReply<'s, directory::stat_response>, FailInvocation> {
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Stat);
        let st = self.service.worker().stat_ino(self.state.ino).map_err(fail)?;
        operation.complete(0);
        Ok(MethodReply::new(directory::stat_response {
            value: stat_value(st),
        }))
    }

    fn create<'s>(
        &'s mut self,
        r: directory::create_request<'_>,
    ) -> Result<MethodReply<'s, directory::create_response>, FailInvocation> {
        if self.state.read_only || self.service.worker().is_read_only() {
            return Err(fail(FsError::new(Errno::ERofs)));
        }
        let raw_path = core::str::from_utf8(strip_nul(r.path))
            .map_err(|_| fail(FsError::new(Errno::EInval)))?;
        let base = self.base_ino(raw_path);
        let (parent_ino, leaf) = self
            .service
            .worker()
            .resolve_parent(base, raw_path)
            .map_err(fail)?;
        let is_dir = (r.flags & CREATE_DIRECTORY) != 0;
        let perm = if (r.mode & 0o7777) != 0 {
            (r.mode & 0o7777) as u16
        } else if is_dir {
            0o755
        } else {
            0o644
        };
        let parent_key = NodeKey::from_ino(parent_ino, self.backend_generation);
        let op = if is_dir {
            crate::namespace_binding::OP_MKDIR
        } else {
            crate::namespace_binding::OP_CREATE
        };
        let ticket = self.begin_ns_mutation(
            op,
            NodeKey::ZERO,
            NodeKey::ZERO,
            parent_key,
            NodeKey::ZERO,
            b"",
            leaf.as_bytes(),
        )?;
        let res = if is_dir {
            self.service.worker().mkdir_at(
                parent_ino,
                leaf.as_bytes(),
                perm,
                self.caller_uid,
                self.caller_gid,
            )
        } else {
            self.service.worker().create_at(
                parent_ino,
                leaf.as_bytes(),
                perm,
                self.caller_uid,
                self.caller_gid,
            )
        };
        match res {
            Ok(_) => {
                if let Some(t) = ticket {
                    let _ = crate::namespace_binding::commit_or_reconcile(&t);
                }
                Ok(MethodReply::new(directory::create_response {}))
            }
            Err(err) => {
                if let Some(t) = ticket {
                    let _ = crate::namespace_binding::abort(&t);
                }
                Err(fail(err))
            }
        }
    }

    fn remove<'s>(
        &'s mut self,
        r: directory::remove_request<'_>,
    ) -> Result<MethodReply<'s, directory::remove_response>, FailInvocation> {
        if self.state.read_only || self.service.worker().is_read_only() {
            return Err(fail(FsError::new(Errno::ERofs)));
        }
        let raw_path = core::str::from_utf8(strip_nul(r.path))
            .map_err(|_| fail(FsError::new(Errno::EInval)))?;
        let base = self.base_ino(raw_path);
        let (parent_ino, leaf) = self
            .service
            .worker()
            .resolve_parent(base, raw_path)
            .map_err(fail)?;
        let target_ino = self
            .service
            .worker()
            .lookup_at(parent_ino, leaf.as_bytes())
            .map_err(fail)?;
        let target_st = self.service.worker().stat_ino(target_ino).map_err(fail)?;
        let is_rmdir = (r.flags & CREATE_DIRECTORY) != 0 || target_st.kind == NodeKind::Directory;
        let parent_key = NodeKey::from_ino(parent_ino, self.backend_generation);
        let target_key = NodeKey::from_ino(target_ino, self.backend_generation);
        let op = if is_rmdir {
            crate::namespace_binding::OP_RMDIR
        } else {
            crate::namespace_binding::OP_UNLINK
        };
        let ticket = self.begin_ns_mutation(
            op,
            parent_key,
            target_key,
            NodeKey::ZERO,
            NodeKey::ZERO,
            leaf.as_bytes(),
            b"",
        )?;
        let res = if is_rmdir {
            self.service.worker().rmdir_at(parent_ino, leaf.as_bytes())
        } else {
            self.service.worker().unlink_at(parent_ino, leaf.as_bytes())
        };
        match res {
            Ok(()) => {
                if let Some(t) = ticket {
                    let _ = crate::namespace_binding::commit_or_reconcile(&t);
                }
                Ok(MethodReply::new(directory::remove_response {}))
            }
            Err(err) => {
                if let Some(t) = ticket {
                    let _ = crate::namespace_binding::abort(&t);
                }
                Err(fail(err))
            }
        }
    }

    fn path<'s>(
        &'s mut self,
        _: directory::path_request,
    ) -> Result<MethodReply<'s, directory::path_response<'s>>, FailInvocation> {
        self.state.scratch.clear();
        self.state.scratch.extend_from_slice(self.state.path.as_bytes());
        Ok(MethodReply::new(directory::path_response {
            path: &self.state.scratch,
        }))
    }

    fn access<'s>(
        &'s mut self,
        r: directory::access_request<'_>,
    ) -> Result<MethodReply<'s, directory::access_response>, FailInvocation> {
        let raw_path = core::str::from_utf8(strip_nul(r.path))
            .map_err(|_| fail(FsError::new(Errno::EInval)))?;
        let base = self.base_ino(raw_path);
        let _ = self.service.worker().lookup_rel(base, raw_path).map_err(fail)?;
        Ok(MethodReply::new(directory::access_response {}))
    }

    fn rename<'s>(
        &'s mut self,
        r: directory::rename_request<'_>,
    ) -> Result<MethodReply<'s, directory::rename_response>, FailInvocation> {
        if self.state.read_only || self.service.worker().is_read_only() {
            return Err(fail(FsError::new(Errno::ERofs)));
        }
        let first = core::str::from_utf8(strip_nul(&r.first[..r.first_size as usize]))
            .map_err(|_| fail(FsError::new(Errno::EInval)))?;
        let second = core::str::from_utf8(strip_nul(&r.second[..r.second_size as usize]))
            .map_err(|_| fail(FsError::new(Errno::EInval)))?;
        let (src_parent, src_name) = self
            .service
            .worker()
            .resolve_parent(self.base_ino(first), first)
            .map_err(fail)?;
        let (dst_parent, dst_name) = self
            .service
            .worker()
            .resolve_parent(self.base_ino(second), second)
            .map_err(fail)?;
        self.service
            .worker()
            .rename_at(src_parent, src_name.as_bytes(), dst_parent, dst_name.as_bytes(), true)
            .map_err(fail)?;
        Ok(MethodReply::new(directory::rename_response {}))
    }

    fn link<'s>(
        &'s mut self,
        r: directory::link_request<'_>,
    ) -> Result<MethodReply<'s, directory::link_response>, FailInvocation> {
        if self.state.read_only || self.service.worker().is_read_only() {
            return Err(fail(FsError::new(Errno::ERofs)));
        }
        let first = core::str::from_utf8(strip_nul(&r.first[..r.first_size as usize]))
            .map_err(|_| fail(FsError::new(Errno::EInval)))?;
        let second = core::str::from_utf8(strip_nul(&r.second[..r.second_size as usize]))
            .map_err(|_| fail(FsError::new(Errno::EInval)))?;
        let target_ino = self
            .service
            .worker()
            .lookup_rel(self.base_ino(first), first)
            .map_err(fail)?;
        let (dst_parent, dst_name) = self
            .service
            .worker()
            .resolve_parent(self.base_ino(second), second)
            .map_err(fail)?;
        self.service
            .worker()
            .link_at(target_ino, dst_parent, dst_name.as_bytes())
            .map_err(fail)?;
        Ok(MethodReply::new(directory::link_response {}))
    }

    fn symlink<'s>(
        &'s mut self,
        r: directory::symlink_request<'_>,
    ) -> Result<MethodReply<'s, directory::symlink_response>, FailInvocation> {
        if self.state.read_only || self.service.worker().is_read_only() {
            return Err(fail(FsError::new(Errno::ERofs)));
        }
        let target = strip_nul(&r.first[..r.first_size as usize]);
        let linkpath = core::str::from_utf8(strip_nul(&r.second[..r.second_size as usize]))
            .map_err(|_| fail(FsError::new(Errno::EInval)))?;
        let (dst_parent, dst_name) = self
            .service
            .worker()
            .resolve_parent(self.base_ino(linkpath), linkpath)
            .map_err(fail)?;
        self.service
            .worker()
            .symlink_at(dst_parent, dst_name.as_bytes(), target)
            .map_err(fail)?;
        Ok(MethodReply::new(directory::symlink_response {}))
    }

    fn readlink<'s>(
        &'s mut self,
        r: directory::readlink_request<'_>,
    ) -> Result<MethodReply<'s, directory::readlink_response<'s>>, FailInvocation> {
        let raw_path = core::str::from_utf8(strip_nul(&r.path[..r.size as usize]))
            .map_err(|_| fail(FsError::new(Errno::EInval)))?;
        let ino = self
            .service
            .worker()
            .resolve_path(self.base_ino(raw_path), raw_path, false)
            .map_err(fail)?;
        let target = self.service.worker().read_link_ino(ino).map_err(fail)?;
        self.state.scratch = target;
        Ok(MethodReply::new(directory::readlink_response {
            target: &self.state.scratch,
        }))
    }

    fn set_current<'s>(
        &'s mut self,
        _: directory::set_current_request,
    ) -> Result<MethodReply<'s, directory::set_current_response>, FailInvocation> {
        Ok(MethodReply::new(directory::set_current_response {}))
    }

    fn set_root<'s>(
        &'s mut self,
        _: directory::set_root_request,
    ) -> Result<MethodReply<'s, directory::set_root_response>, FailInvocation> {
        Ok(MethodReply::new(directory::set_root_response {}))
    }

    fn clone_binding<'s>(
        &'s mut self,
        _: directory::clone_binding_request,
    ) -> Result<MethodReply<'s, directory::clone_binding_response>, FailInvocation> {
        let (slot, transfer) = self.open_dir(self.state.ino, self.state.path.clone())?;
        Ok(MethodReply::with_resources(
            directory::clone_binding_response { directory: slot },
            transfer,
        ))
    }

    fn stat_node<'s>(
        &'s mut self,
        r: directory::stat_node_request<'_>,
    ) -> Result<MethodReply<'s, directory::stat_node_response>, FailInvocation> {
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Stat);
        if (r.flags & !LOOKUP_NOFOLLOW) != 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        let raw_path = core::str::from_utf8(strip_nul(&r.path[..r.path_size as usize]))
            .map_err(|_| fail(FsError::new(Errno::EInval)))?;
        let follow_final = (r.flags & LOOKUP_NOFOLLOW) == 0;
        let ino = self
            .service
            .worker()
            .resolve_path(self.base_ino(raw_path), raw_path, follow_final)
            .map_err(fail)?;
        let st = self.service.worker().stat_ino(ino).map_err(fail)?;
        operation.complete(0);
        Ok(MethodReply::new(directory::stat_node_response {
            value: stat_value(st),
        }))
    }

    fn sync<'s>(
        &'s mut self,
        _: directory::sync_request,
    ) -> Result<MethodReply<'s, directory::sync_response>, FailInvocation> {
        self.service.worker().sync().map_err(fail)?;
        Ok(MethodReply::new(directory::sync_response {}))
    }

    fn rename_at<'s>(
        &'s mut self,
        r: directory::rename_at_request<'_>,
        request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, directory::rename_at_response>, FailInvocation> {
        if r.flags != 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        if self.state.read_only || self.service.worker().is_read_only() {
            return Err(fail(FsError::new(Errno::ERofs)));
        }
        // Consume moved new_parent handle; vfsd validates same-mount ownership.
        let _new_parent_handle = request_resources.take(r.new_parent);
        let first = core::str::from_utf8(strip_nul(&r.first[..r.first_size as usize]))
            .map_err(|_| fail(FsError::new(Errno::EInval)))?;
        let second = core::str::from_utf8(strip_nul(&r.second[..r.second_size as usize]))
            .map_err(|_| fail(FsError::new(Errno::EInval)))?;
        let (src_parent, src_name) = self
            .service
            .worker()
            .resolve_parent(self.base_ino(first), first)
            .map_err(fail)?;
        let (dst_parent, dst_name) = self
            .service
            .worker()
            .resolve_parent(self.base_ino(second), second)
            .map_err(fail)?;
        self.service
            .worker()
            .rename_at(src_parent, src_name.as_bytes(), dst_parent, dst_name.as_bytes(), true)
            .map_err(fail)?;
        Ok(MethodReply::new(directory::rename_at_response {}))
    }

    fn link_at<'s>(
        &'s mut self,
        r: directory::link_at_request<'_>,
        request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, directory::link_at_response>, FailInvocation> {
        if (r.flags & !1) != 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        if self.state.read_only || self.service.worker().is_read_only() {
            return Err(fail(FsError::new(Errno::ERofs)));
        }
        let _new_parent_handle = request_resources.take(r.new_parent);
        let first = core::str::from_utf8(strip_nul(&r.first[..r.first_size as usize]))
            .map_err(|_| fail(FsError::new(Errno::EInval)))?;
        let second = core::str::from_utf8(strip_nul(&r.second[..r.second_size as usize]))
            .map_err(|_| fail(FsError::new(Errno::EInval)))?;
        let target_ino = self
            .service
            .worker()
            .lookup_rel(self.base_ino(first), first)
            .map_err(fail)?;
        let (dst_parent, dst_name) = self
            .service
            .worker()
            .resolve_parent(self.base_ino(second), second)
            .map_err(fail)?;
        self.service
            .worker()
            .link_at(target_ino, dst_parent, dst_name.as_bytes())
            .map_err(fail)?;
        Ok(MethodReply::new(directory::link_at_response {}))
    }

    fn set_metadata<'s>(
        &'s mut self,
        r: directory::set_metadata_request<'_>,
    ) -> Result<MethodReply<'s, directory::set_metadata_response>, FailInvocation> {
        if (r.flags & !LOOKUP_NOFOLLOW) != 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        if self.state.read_only || self.service.worker().is_read_only() {
            return Err(fail(FsError::new(Errno::ERofs)));
        }
        let raw_path = core::str::from_utf8(strip_nul(&r.path[..r.path_size as usize]))
            .map_err(|_| fail(FsError::new(Errno::EInval)))?;
        let follow_final = (r.flags & LOOKUP_NOFOLLOW) == 0;
        let ino = if raw_path.trim_matches('/').is_empty() {
            self.state.ino
        } else {
            self.service
                .worker()
                .resolve_path(self.base_ino(raw_path), raw_path, follow_final)
                .map_err(fail)?
        };
        self.service
            .worker()
            .set_metadata_ino(
                ino,
                MetadataUpdateSpec {
                    mask: r.update.mask,
                    mode: r.update.mode,
                    atime_sec: r.update.access_seconds,
                    atime_nsec: r.update.access_nanoseconds,
                    mtime_sec: r.update.modify_seconds,
                    mtime_nsec: r.update.modify_nanoseconds,
                    uid: r.update.uid,
                    gid: r.update.gid,
                },
            )
            .map_err(fail)?;
        Ok(MethodReply::new(directory::set_metadata_response {}))
    }

    fn clone_scoped<'s>(
        &'s mut self,
        r: directory::clone_scoped_request,
    ) -> Result<MethodReply<'s, directory::clone_scoped_response>, FailInvocation> {
        if (r.scope_flags & !0b111) != 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        let (client, server) =
            directory::create_endpoints(None).map_err(|_| fail(FsError::new(Errno::EIo)))?;
        let client = unsafe { OwnedHandle::from_raw(client.into_raw()) };
        let mut transfer = ResourceTransferBuilder::new();
        let slot = transfer
            .push_move(client)
            .map_err(|_| fail(FsError::new(Errno::EIo)))?;
        self.pending_dirs.push(DirectoryBinding {
            endpoint: server,
            ino: self.state.ino,
            path: self.state.path.clone(),
            anchor: false,
            read_only: self.state.read_only || (r.scope_flags & 2) != 0,
            scratch: Vec::new(),
        });
        Ok(MethodReply::with_resources(
            directory::clone_scoped_response { directory: slot },
            transfer,
        ))
    }
}

struct FileContext<'a, D: BlockClient + 'static> {
    service: &'a mut Ext4Service<D>,
    description_id: u64,
    read_only: bool,
    regions: &'a mut servicekit::session_region::RegisteredRegionTable,
    region: Option<sys::Handle>,
    caller_pid: u64,
    metrics: Rc<Cell<FsOperationMetrics>>,
    process_io: Rc<RefCell<ProcessIoTable>>,
}

impl<D: BlockClient + 'static> FileContext<'_, D> {
    fn desc(&self) -> Result<(u32, i64, u64), FailInvocation> {
        let d = self
            .service
            .description(self.description_id)
            .ok_or_else(|| fail(FsError::new(Errno::EBadf)))?;
        Ok((d.ino, d.offset, d.flags))
    }

    fn ensure_readable(&self) -> Result<(), FailInvocation> {
        let (_, _, flags) = self.desc()?;
        if (flags & OPEN_READ) == 0 {
            return Err(fail(FsError::new(Errno::EBadf)));
        }
        Ok(())
    }

    fn ensure_writable(&self) -> Result<(), FailInvocation> {
        let (_, _, flags) = self.desc()?;
        if (flags & (OPEN_WRITE | OPEN_APPEND)) == 0 {
            return Err(fail(FsError::new(Errno::EBadf)));
        }
        if self.read_only || self.service.worker().is_read_only() {
            return Err(fail(FsError::new(Errno::ERofs)));
        }
        Ok(())
    }

    fn do_read(&mut self, offset: u64, size: u64) -> Result<u64, FailInvocation> {
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Read);
        self.ensure_readable()?;
        let (ino, _, _) = self.desc()?;
        let len = usize::try_from(size).map_err(|_| fail(FsError::new(Errno::EInval)))?;
        if len == 0 {
            operation.complete(0);
            return Ok(0);
        }
        let handle = region_handle(self.region)?;
        let count = servicekit::memory::with_region_write(handle, 0, len, |out| {
            self.service.worker().read_ino(ino, offset, out)
        })
        .map_err(|_| fail(FsError::new(Errno::EInval)))?
        .map_err(fail)? as u64;
        self.process_io.borrow_mut().record_read(self.caller_pid, count);
        operation.complete(count);
        Ok(count)
    }

    fn do_write(&mut self, offset: u64, size: u64) -> Result<u64, FailInvocation> {
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Write);
        self.ensure_writable()?;
        let (ino, _, _) = self.desc()?;
        let len = usize::try_from(size).map_err(|_| fail(FsError::new(Errno::EInval)))?;
        if len == 0 {
            operation.complete(0);
            return Ok(0);
        }
        let handle = region_handle(self.region)?;
        let count = servicekit::memory::with_region_read(handle, 0, len, |input| {
            self.service.worker().pwrite_ino(ino, offset, input)
        })
        .map_err(|_| fail(FsError::new(Errno::EInval)))?
        .map_err(fail)?;
        self.process_io
            .borrow_mut()
            .record_write(self.caller_pid, count);
        operation.complete(count);
        Ok(count)
    }
}

impl<D: BlockClient + 'static> FileHandler for FileContext<'_, D> {
    fn pread<'s>(
        &'s mut self,
        r: file::pread_request,
        _: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::pread_response>, FailInvocation> {
        if r.offset < 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        let count = self.do_read(r.offset as u64, r.size)?;
        Ok(MethodReply::new(file::pread_response { count }))
    }

    fn pwrite<'s>(
        &'s mut self,
        r: file::pwrite_request,
        _: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::pwrite_response>, FailInvocation> {
        if r.offset < 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        let count = self.do_write(r.offset as u64, r.size)?;
        Ok(MethodReply::new(file::pwrite_response { count }))
    }

    fn seek<'s>(
        &'s mut self,
        r: file::seek_request,
    ) -> Result<MethodReply<'s, file::seek_response>, FailInvocation> {
        let (ino, current, _) = self.desc()?;
        let base = match r.whence {
            0 => 0i64,
            1 => current,
            2 => {
                let st = self.service.worker().stat_ino(ino).map_err(fail)?;
                i64::try_from(st.size).map_err(|_| fail(FsError::new(Errno::EFbig)))?
            }
            _ => return Err(fail(FsError::new(Errno::EInval))),
        };
        let next = base
            .checked_add(r.offset)
            .ok_or_else(|| fail(FsError::new(Errno::EInval)))?;
        if next < 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        if let Some(d) = self.service.description_mut(self.description_id) {
            d.offset = next;
        }
        Ok(MethodReply::new(file::seek_response { offset: next }))
    }

    fn stat<'s>(
        &'s mut self,
        _: file::stat_request,
    ) -> Result<MethodReply<'s, file::stat_response>, FailInvocation> {
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Stat);
        let (ino, _, _) = self.desc()?;
        let st = self.service.worker().stat_ino(ino).map_err(fail)?;
        operation.complete(0);
        Ok(MethodReply::new(file::stat_response {
            value: file_stat(st),
        }))
    }

    fn sync<'s>(
        &'s mut self,
        _: file::sync_request,
    ) -> Result<MethodReply<'s, file::sync_response>, FailInvocation> {
        self.service.worker().sync().map_err(fail)?;
        Ok(MethodReply::new(file::sync_response {}))
    }

    fn truncate<'s>(
        &'s mut self,
        r: file::truncate_request,
    ) -> Result<MethodReply<'s, file::truncate_response>, FailInvocation> {
        self.ensure_writable()?;
        let (ino, _, _) = self.desc()?;
        self.service
            .worker()
            .truncate_ino(ino, r.length)
            .map_err(fail)?;
        Ok(MethodReply::new(file::truncate_response {}))
    }

    fn allocate<'s>(
        &'s mut self,
        r: file::allocate_request,
    ) -> Result<MethodReply<'s, file::allocate_response>, FailInvocation> {
        self.ensure_writable()?;
        let (ino, _, _) = self.desc()?;
        self.service
            .worker()
            .allocate_ino(ino, r.offset, r.length)
            .map_err(fail)?;
        Ok(MethodReply::new(file::allocate_response {}))
    }

    fn get_flags<'s>(
        &'s mut self,
        _: file::get_flags_request,
    ) -> Result<MethodReply<'s, file::get_flags_response>, FailInvocation> {
        let (_, _, flags) = self.desc()?;
        Ok(MethodReply::new(file::get_flags_response { flags }))
    }

    fn set_flags<'s>(
        &'s mut self,
        r: file::set_flags_request,
    ) -> Result<MethodReply<'s, file::set_flags_response>, FailInvocation> {
        if let Some(d) = self.service.description_mut(self.description_id) {
            d.flags = r.flags;
            Ok(MethodReply::new(file::set_flags_response {}))
        } else {
            Err(fail(FsError::new(Errno::EBadf)))
        }
    }

    fn device_control<'s>(
        &'s mut self,
        _: file::device_control_request,
        _: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::device_control_response>, FailInvocation> {
        Err(fail(FsError::new(Errno::EOpNotSupp)))
    }

    fn read<'s>(
        &'s mut self,
        r: file::read_request,
        _: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::read_response>, FailInvocation> {
        let (_, offset, _) = self.desc()?;
        let count = self.do_read(offset as u64, r.size)?;
        if let Some(d) = self.service.description_mut(self.description_id) {
            d.offset = d.offset.saturating_add(count as i64);
        }
        Ok(MethodReply::new(file::read_response { count }))
    }

    fn write<'s>(
        &'s mut self,
        r: file::write_request,
        _: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::write_response>, FailInvocation> {
        let (ino, offset, flags) = self.desc()?;
        let write_offset = if (flags & OPEN_APPEND) != 0 {
            self.service.worker().stat_ino(ino).map_err(fail)?.size
        } else {
            offset as u64
        };
        let count = self.do_write(write_offset, r.size)?;
        if let Some(d) = self.service.description_mut(self.description_id) {
            d.offset = (write_offset + count) as i64;
        }
        Ok(MethodReply::new(file::write_response { count }))
    }

    fn preadv<'s>(
        &'s mut self,
        r: file::preadv_request,
        _: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::preadv_response>, FailInvocation> {
        if r.offset < 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        let count = self.do_read(r.offset as u64, r.size)?;
        Ok(MethodReply::new(file::preadv_response { count }))
    }

    fn pwritev<'s>(
        &'s mut self,
        r: file::pwritev_request,
        _: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::pwritev_response>, FailInvocation> {
        if r.offset < 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        let count = self.do_write(r.offset as u64, r.size)?;
        Ok(MethodReply::new(file::pwritev_response { count }))
    }

    fn readv<'s>(
        &'s mut self,
        r: file::readv_request,
        _: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::readv_response>, FailInvocation> {
        let (_, offset, _) = self.desc()?;
        let count = self.do_read(offset as u64, r.size)?;
        if let Some(d) = self.service.description_mut(self.description_id) {
            d.offset = d.offset.saturating_add(count as i64);
        }
        Ok(MethodReply::new(file::readv_response { count }))
    }

    fn writev<'s>(
        &'s mut self,
        r: file::writev_request,
        _: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::writev_response>, FailInvocation> {
        let (ino, offset, flags) = self.desc()?;
        let write_offset = if (flags & OPEN_APPEND) != 0 {
            self.service.worker().stat_ino(ino).map_err(fail)?.size
        } else {
            offset as u64
        };
        let count = self.do_write(write_offset, r.size)?;
        if let Some(d) = self.service.description_mut(self.description_id) {
            d.offset = (write_offset + count) as i64;
        }
        Ok(MethodReply::new(file::writev_response { count }))
    }

    fn materialize<'s>(
        &'s mut self,
        _: file::materialize_request,
    ) -> Result<MethodReply<'s, file::materialize_response>, FailInvocation> {
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Read);
        self.ensure_readable()?;
        let (ino, _, _) = self.desc()?;
        let st = self.service.worker().stat_ino(ino).map_err(fail)?;
        if st.kind == NodeKind::Directory {
            return Err(fail(FsError::new(Errno::EIsDir)));
        }
        if st.size == 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        if st.size > sys::MEMORY_OBJECT_MAX_BYTES {
            return Err(fail(FsError::new(Errno::EFbig)));
        }
        let length = usize::try_from(st.size).map_err(|_| fail(FsError::new(Errno::EFbig)))?;
        let generation = self.service.worker().content_generation(ino);

        #[cfg(target_os = "naos")]
        let object = {
            let object = servicekit::memory::MemoryObject::new_sealable(length)
                .map_err(|_| fail(FsError::new(Errno::EIo)))?;
            let mut mapping = servicekit::memory::map_write(object.as_handle(), length)
                .map_err(|_| fail(FsError::new(Errno::EIo)))?;
            let mut offset = 0usize;
            while offset < length {
                let end = core::cmp::min(offset.saturating_add(64 * 1024), length);
                let count = self
                    .service
                    .worker()
                    .read_ino(ino, offset as u64, &mut mapping.as_mut_slice()[offset..end])
                    .map_err(fail)?;
                if count != end - offset {
                    return Err(fail(FsError::new(Errno::EIo)));
                }
                offset = end;
            }
            drop(mapping);
            servicekit::memory::into_immutable_blocking(object)
                .map_err(|_| fail(FsError::new(Errno::EIo)))?
        };
        #[cfg(not(target_os = "naos"))]
        let object = {
            let mut snapshot = vec![0u8; length];
            let count = self
                .service
                .worker()
                .read_ino(ino, 0, &mut snapshot)
                .map_err(fail)?;
            if count != length {
                return Err(fail(FsError::new(Errno::EIo)));
            }
            servicekit::memory::create_and_fill_read_only(&snapshot)
                .map_err(|_| fail(FsError::new(Errno::EIo)))?
        };

        let mut transfer = ResourceTransferBuilder::new();
        let slot = transfer
            .push_move(object)
            .map_err(|_| fail(FsError::new(Errno::EIo)))?;
        operation.complete(st.size);
        Ok(MethodReply::with_resources(
            file::materialize_response {
                object: slot,
                length: st.size,
                generation,
                device: st.dev,
                inode: st.ino,
            },
            transfer,
        ))
    }

    fn set_metadata<'s>(
        &'s mut self,
        r: file::set_metadata_request,
    ) -> Result<MethodReply<'s, file::set_metadata_response>, FailInvocation> {
        if self.read_only || self.service.worker().is_read_only() {
            return Err(fail(FsError::new(Errno::ERofs)));
        }
        let (ino, _, _) = self.desc()?;
        self.service
            .worker()
            .set_metadata_ino(
                ino,
                MetadataUpdateSpec {
                    mask: r.update.mask,
                    mode: r.update.mode,
                    atime_sec: r.update.access_seconds,
                    atime_nsec: r.update.access_nanoseconds,
                    mtime_sec: r.update.modify_seconds,
                    mtime_nsec: r.update.modify_nanoseconds,
                    uid: r.update.uid,
                    gid: r.update.gid,
                },
            )
            .map_err(fail)?;
        Ok(MethodReply::new(file::set_metadata_response {}))
    }

    fn flock<'s>(
        &'s mut self,
        _: file::flock_request,
    ) -> Result<MethodReply<'s, file::flock_response>, FailInvocation> {
        Err(fail(FsError::new(Errno::EInval)))
    }

    fn register_region<'s>(
        &'s mut self,
        r: file::register_region_request,
        _: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::register_region_response>, FailInvocation> {
        let size = usize::try_from(r.size).map_err(|_| fail(FsError::new(Errno::EInval)))?;
        let handle = region_handle(self.region)?;
        let region_id = self
            .regions
            .register_from_raw_handle(handle, size, r.rights)
            .map_err(|err| {
                use servicekit::session_region::RegionError;
                match err {
                    RegionError::InvalidArgument | RegionError::Memory(_) => {
                        fail(FsError::new(Errno::EInval))
                    }
                    RegionError::AccessDenied => fail(FsError::new(Errno::EAccess)),
                    RegionError::NotFound => fail(FsError::new(Errno::ENoent)),
                    RegionError::QuotaExceeded => FailInvocation::domain(-12),
                }
            })?;
        Ok(MethodReply::new(file::register_region_response { region_id }))
    }

    fn unregister_region<'s>(
        &'s mut self,
        r: file::unregister_region_request,
    ) -> Result<MethodReply<'s, file::unregister_region_response>, FailInvocation> {
        self.regions
            .unregister(r.region_id)
            .map_err(|_| fail(FsError::new(Errno::ENoent)))?;
        Ok(MethodReply::new(file::unregister_region_response {}))
    }

    fn pread_registered<'s>(
        &'s mut self,
        r: file::pread_registered_request,
    ) -> Result<MethodReply<'s, file::pread_registered_response>, FailInvocation> {
        const FILE_REGISTERED_USE_CURSOR: u64 = 1 << 1;
        let use_cursor = (r.flags & FILE_REGISTERED_USE_CURSOR) != 0;
        if !use_cursor && r.offset < 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Read);
        self.ensure_readable()?;
        let (ino, desc_offset, _) = self.desc()?;
        let read_offset = if use_cursor {
            desc_offset.max(0) as u64
        } else {
            r.offset as u64
        };
        let len = usize::try_from(r.size).map_err(|_| fail(FsError::new(Errno::EInval)))?;
        if len == 0 {
            operation.complete(0);
            return Ok(MethodReply::new(file::pread_registered_response { count: 0 }));
        }
        let region = self
            .regions
            .get(r.region_id)
            .map_err(|_| fail(FsError::new(Errno::ENoent)))?;
        let count = region
            .with_write_slice(r.region_offset, len, |out| {
                self.service.worker().read_ino(ino, read_offset, out)
            })
            .map_err(|err| {
                use servicekit::session_region::RegionError;
                match err {
                    RegionError::AccessDenied => fail(FsError::new(Errno::EAccess)),
                    _ => fail(FsError::new(Errno::EInval)),
                }
            })?
            .map_err(fail)? as u64;
        if use_cursor {
            if let Some(d) = self.service.description_mut(self.description_id) {
                d.offset = d.offset.saturating_add(count as i64);
            }
        }
        self.process_io.borrow_mut().record_read(self.caller_pid, count);
        operation.complete(count);
        Ok(MethodReply::new(file::pread_registered_response { count }))
    }

    fn pwrite_registered<'s>(
        &'s mut self,
        r: file::pwrite_registered_request,
    ) -> Result<MethodReply<'s, file::pwrite_registered_response>, FailInvocation> {
        const FILE_REGISTERED_USE_CURSOR: u64 = 1 << 1;
        let use_cursor = (r.flags & FILE_REGISTERED_USE_CURSOR) != 0;
        if !use_cursor && r.offset < 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Write);
        self.ensure_writable()?;
        let (ino, desc_offset, desc_flags) = self.desc()?;
        let write_offset = if use_cursor {
            if (desc_flags & OPEN_APPEND) != 0 {
                self.service.worker().stat_ino(ino).map_err(fail)?.size
            } else {
                desc_offset.max(0) as u64
            }
        } else {
            r.offset as u64
        };
        let len = usize::try_from(r.size).map_err(|_| fail(FsError::new(Errno::EInval)))?;
        if len == 0 {
            operation.complete(0);
            return Ok(MethodReply::new(file::pwrite_registered_response { count: 0 }));
        }
        let region = self
            .regions
            .get(r.region_id)
            .map_err(|_| fail(FsError::new(Errno::ENoent)))?;
        let count = region
            .with_read_slice(r.region_offset, len, |input| {
                self.service.worker().pwrite_ino(ino, write_offset, input)
            })
            .map_err(|err| {
                use servicekit::session_region::RegionError;
                match err {
                    RegionError::AccessDenied => fail(FsError::new(Errno::EAccess)),
                    _ => fail(FsError::new(Errno::EInval)),
                }
            })?
            .map_err(fail)?;
        if use_cursor {
            if let Some(d) = self.service.description_mut(self.description_id) {
                d.offset = (write_offset as i64).saturating_add(count as i64);
            }
        }
        self.process_io
            .borrow_mut()
            .record_write(self.caller_pid, count);
        operation.complete(count);
        Ok(MethodReply::new(file::pwrite_registered_response { count }))
    }
}
