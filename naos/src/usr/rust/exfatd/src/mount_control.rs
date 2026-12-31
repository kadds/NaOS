//! Worker-side MountControl and application-facing FAT data plane.
//!
//! Open descriptions retain a path and offset, not a `fatfs::File<'_>`.
//! Operations reopen the path, keeping this single-threaded server free of
//! self-referential lifetimes while preserving POSIX sequential offsets.

extern crate alloc;

use crate::block::BlockClient;
use crate::core::{
    CREATE_DIRECTORY, FatService, LockRequestOutcome, OPEN_APPEND, OPEN_CREATE, OPEN_DIRECTORY,
    OPEN_EXCL, OPEN_READ, OPEN_TRUNC, OPEN_WRITE, file_stat, stat_value,
};
use crate::errno::{Errno, FsError};
use crate::worker::{FatWorker, NodeKind};
use alloc::{collections::BTreeMap, rc::Rc, string::String, vec, vec::Vec};
use core::cell::{Cell, RefCell};
use naos_idl::directory::{self, DirectoryHandler};
use naos_idl::file::{self, FileHandler};
use naos_idl::mount_control as control;
use naos_idl::namespace_binding as namespace_wire;
use naos_idl::{
    CallError, DispatchOutcome, FailInvocation, MethodReply, OwnedHandle, ProtocolClientEndpoint,
    ProtocolServerEndpoint, ReceivedResources, ResourceSlot, ResourceTransferBuilder,
    ResponderHandle, receive_request,
};
use naos_sys as sys;

pub use control::{PROTOCOL_RIGHTS, PROTOCOL_SCOPE, PROTOCOL_UUID};

const MAX_WIRE_BYTES: usize = 65_536;
const LOOKUP_NOFOLLOW: u64 = 1;
const OPEN_CHROOT: u64 = 1 << 63;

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

const MOUNT_METRICS_VALID_OPERATIONS: u64 = 1 << 0;
const MOUNT_METRICS_VALID_BYTES: u64 = 1 << 1;
const MOUNT_METRICS_VALID_CACHE: u64 = 1 << 2;
const MOUNT_METRICS_VALID_BLOCK_READ: u64 = 1 << 3;
const MOUNT_METRICS_VALID_BLOCK_WRITE: u64 = 1 << 4;
const MOUNT_METRICS_VALID_BLOCK_FLUSH: u64 = 1 << 5;
const MOUNT_METRICS_VALID_ERRORS: u64 = 1 << 6;
const MOUNT_METRICS_VALID_SAMPLE_TIME: u64 = 1 << 7;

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
    succeeded: bool,
    process_io: Option<(Rc<RefCell<ProcessIoTable>>, u64)>,
}

impl FsOperationGuard {
    fn new(metrics: Rc<Cell<FsOperationMetrics>>, operation: FsOperation) -> Self {
        let mut counts = metrics.get();
        match operation {
            FsOperation::Open => counts.open_ops = counts.open_ops.saturating_add(1),
            FsOperation::Read => counts.read_ops = counts.read_ops.saturating_add(1),
            FsOperation::Write => counts.write_ops = counts.write_ops.saturating_add(1),
            FsOperation::Stat => counts.stat_ops = counts.stat_ops.saturating_add(1),
            FsOperation::Getdents => counts.getdents_ops = counts.getdents_ops.saturating_add(1),
        }
        metrics.set(counts);
        Self {
            metrics,
            operation,
            succeeded: false,
            process_io: None,
        }
    }

    fn with_process_io(mut self, table: Rc<RefCell<ProcessIoTable>>, pid: u64) -> Self {
        self.process_io = Some((table, pid));
        self
    }

    fn complete(mut self, bytes: u64) {
        self.succeeded = true;
        let mut counts = self.metrics.get();
        match self.operation {
            FsOperation::Read => counts.read_bytes = counts.read_bytes.saturating_add(bytes),
            FsOperation::Write => counts.write_bytes = counts.write_bytes.saturating_add(bytes),
            FsOperation::Open | FsOperation::Stat | FsOperation::Getdents => {}
        }
        self.metrics.set(counts);
        if let Some((table, pid)) = &self.process_io {
            let mut table = table.borrow_mut();
            match self.operation {
                FsOperation::Read => table.record_read(*pid, bytes),
                FsOperation::Write => table.record_write(*pid, bytes),
                FsOperation::Open | FsOperation::Stat | FsOperation::Getdents => {}
            }
        }
    }
}

impl Drop for FsOperationGuard {
    fn drop(&mut self) {
        if !self.succeeded {
            let mut counts = self.metrics.get();
            counts.errors = counts.errors.saturating_add(1);
            self.metrics.set(counts);
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NodeKey {
    pub node_id: u64,
    pub generation: u64,
}
impl NodeKey {
    const ZERO: Self = Self {
        node_id: 0,
        generation: 0,
    };
}
fn fail(e: FsError) -> FailInvocation {
    FailInvocation::domain(-(e.errno.to_i32() as i64))
}

/// Region handle for a request the generated dispatcher already validated
/// (slot 0 binding/scope/rights/disposition); `None` means the request
/// arrived without its mandatory bulk reference.
fn region_handle(region: Option<sys::Handle>) -> Result<sys::Handle, FailInvocation> {
    region.ok_or_else(|| fail(FsError::new(Errno::EInval)))
}

/// Raw slot-0 region handle of a request that carries a bulk payload.
fn request_region(incoming: &naos_idl::IncomingRequest<'_>) -> Option<sys::Handle> {
    ResourceSlot::new(0)
        .and_then(|slot| incoming.resources.get(slot))
        .map(OwnedHandle::get)
}

/// Bytes to move through a request region: the caller must grant a window at
/// least as large as the requested transfer, and the transfer must fit a
/// host-side length before any mapping is attempted.
fn transfer_bytes(size: u64) -> Result<usize, FailInvocation> {
    if size > 65_536 {
        return Err(fail(FsError::new(Errno::EInval)));
    }
    usize::try_from(size).map_err(|_| fail(FsError::new(Errno::EInval)))
}

/// Validate the fixed-size iovec description before mapping the request
/// region.  The region is the concatenation of the individual iovecs, so a
/// malformed layout must not make the worker read or write past the granted
/// window.
fn iov_segment_count(layout: &file::IOVLayout, size: u64) -> Result<usize, FailInvocation> {
    let count =
        usize::try_from(layout.segment_count).map_err(|_| fail(FsError::new(Errno::EInval)))?;
    if count > layout.lengths.len() {
        return Err(fail(FsError::new(Errno::EInval)));
    }
    let total = layout.lengths[..count]
        .iter()
        .try_fold(0_u64, |total, length| total.checked_add(*length))
        .ok_or_else(|| fail(FsError::new(Errno::EInval)))?;
    if total != size {
        return Err(fail(FsError::new(Errno::EInval)));
    }
    Ok(count)
}

fn strip_nul(p: &[u8]) -> &[u8] {
    let mut n = p.len();
    while n > 0 && p[n - 1] == 0 {
        n -= 1;
    }
    &p[..n]
}
fn join(base: &str, child: &[u8], confined: bool) -> Result<String, FailInvocation> {
    let child =
        core::str::from_utf8(strip_nul(child)).map_err(|_| fail(FsError::new(Errno::EInval)))?;
    if child.starts_with('/') && !confined {
        Ok(child.into())
    } else if child.starts_with('/') {
        let child = child.trim_start_matches('/');
        if child.is_empty() {
            Ok(base.into())
        } else if base == "/" || base.is_empty() {
            Ok(alloc::format!("/{child}"))
        } else {
            Ok(alloc::format!("{base}/{child}"))
        }
    } else if base == "/" || base.is_empty() {
        Ok(alloc::format!("/{child}"))
    } else {
        Ok(alloc::format!("{base}/{child}"))
    }
}
fn absolute(p: &str) -> String {
    if p.is_empty() {
        "/".into()
    } else if p.starts_with('/') {
        p.into()
    } else {
        alloc::format!("/{p}")
    }
}

fn call_failure(error: CallError) -> FailInvocation {
    match error {
        CallError::Outcome { protocol_error, .. } if protocol_error != 0 => {
            FailInvocation::domain(protocol_error)
        }
        CallError::Status(sys::STATUS_PEER_CLOSED) | CallError::InvalidHandle => {
            fail(FsError::new(Errno::ENodev))
        }
        _ => fail(FsError::new(Errno::EIo)),
    }
}

/// Resolve an absolute path through the vfsd NamespaceBinding held alongside
/// a worker Directory. Relative paths remain local to the FAT root; absolute
/// paths must re-enter the system namespace so `/etc` cannot accidentally mean
/// `<mount-root>/etc` for an application using this system-root endpoint.
fn resolve_absolute(
    namespace: &ProtocolClientEndpoint,
    path: &[u8],
    open_flags: u64,
) -> Result<OwnedHandle, FailInvocation> {
    if path.is_empty() || path[0] != b'/' || path.len() > 4095 {
        return Err(fail(FsError::new(Errno::EInval)));
    }
    let request = namespace_wire::resolve_absolute_request {
        walk: namespace_wire::WalkContext {
            open_flags,
            remaining_symlinks: 8,
            reserved: 0,
        },
        path_size: path.len() as u64,
        path,
    };
    let mut request_wire =
        vec![0_u8; namespace_wire::RESOLVE_ABSOLUTE_REQUEST_HEADER_BYTES + path.len()];
    let mut invocation = namespace_wire::submit_resolve_absolute(
        namespace,
        &request,
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(call_failure)?;
    if !servicekit::wait_for_completion(invocation.get(), u64::MAX) {
        return Err(fail(FsError::new(Errno::EIo)));
    }
    let mut response_wire = [0_u8; namespace_wire::RESOLVE_ABSOLUTE_RESPONSE_HEADER_BYTES];
    let (response, mut resources) =
        namespace_wire::take_resolve_absolute(&mut invocation, &mut response_wire)
            .map_err(call_failure)?;
    resources
        .take(response.object)
        .ok_or_else(|| fail(FsError::new(Errno::EIo)))
}

pub struct DirectoryBinding {
    pub endpoint: ProtocolServerEndpoint,
    pub path: String,
    pub namespace: Option<Rc<naos_idl::ProtocolClientEndpoint>>,
    /// When set, absolute child paths are interpreted below this binding's
    /// path.  This is the endpoint-local root installed by CHROOT.
    pub confined: bool,
    /// The root/parent anchor is held by vfsd itself and does not count as an
    /// application reference during unmount admission.
    pub anchor: bool,
    /// Backing store for the inline `path` reply, which borrows from the
    /// binding for the duration of the dispatch.  It never carries a bulk
    /// payload: the wire bounds a path at 4096 bytes.
    scratch: Vec<u8>,
}
struct FileBinding {
    endpoint: ProtocolServerEndpoint,
    description: u64,
    regions: servicekit::session_region::RegisteredRegionTable,
}

struct PendingFlock {
    session: u64,
    responder: ResponderHandle,
}

#[derive(Default)]
struct ContentVersions {
    next: u64,
    by_path: BTreeMap<String, u64>,
}

impl ContentVersions {
    fn new() -> Self {
        Self {
            next: 1,
            by_path: BTreeMap::new(),
        }
    }

    fn allocate(&mut self) -> Result<u64, FailInvocation> {
        let generation = self.next;
        self.next = self
            .next
            .checked_add(1)
            .ok_or_else(|| fail(FsError::new(Errno::EInval)))?;
        Ok(generation)
    }

    fn current(&mut self, path: &str) -> Result<u64, FailInvocation> {
        if let Some(generation) = self.by_path.get(path) {
            return Ok(*generation);
        }
        let generation = self.allocate()?;
        self.by_path.insert(String::from(path), generation);
        Ok(generation)
    }

    /// Reserve a fresh version before a mutation. The caller publishes it
    /// before touching FAT so a partial failed write cannot retain a stale
    /// source identity.
    fn prepare_update(&mut self, path: &str) -> Result<Option<u64>, FailInvocation> {
        if !self.by_path.contains_key(path) {
            return Ok(None);
        }
        self.allocate().map(Some)
    }

    fn commit_update(&mut self, path: &str, generation: Option<u64>) {
        if let Some(generation) = generation {
            self.by_path.insert(String::from(path), generation);
        }
    }
}

pub struct MountControlServer<D: BlockClient + Clone> {
    control: ProtocolServerEndpoint,
    service: Option<FatService<D>>,
    directories: Vec<DirectoryBinding>,
    files: Vec<FileBinding>,
    pending_flocks: BTreeMap<u64, PendingFlock>,
    pending_directories: Vec<DirectoryBinding>,
    pending_files: Vec<FileBinding>,
    /// Successful renames are applied to all open descriptions after the
    /// current endpoint finishes dispatch.  FAT handles are reopened by
    /// path for each operation, so keeping this path index coherent is what
    /// preserves POSIX "open fd survives rename" semantics.
    pending_renames: Vec<(String, String)>,
    /// vfsd's post-commit NamespaceBinding.  It is retained separately from
    /// DirectoryBinding::namespace because absolute paths on this worker must
    /// remain local to the mounted FAT root, while mutations still need the
    /// binding's reservation authority.
    mutation_namespace: Option<Rc<naos_idl::ProtocolClientEndpoint>>,
    backend_generation: u64,
    request_wire: Vec<u8>,
    reply_wire: Vec<u8>,
    lookup_name: Vec<u8>,
    content_versions: ContentVersions,
    shutdown_pending: bool,
    stopped: bool,
    metrics: Rc<Cell<FsOperationMetrics>>,
    process_io: Rc<RefCell<ProcessIoTable>>,
    metrics_sequence: u64,
}

impl<D: BlockClient + Clone> MountControlServer<D> {
    /// # Safety `raw` must be the uniquely owned MountControl server end.
    pub unsafe fn from_raw(raw: sys::Handle) -> Self {
        Self {
            control: unsafe { ProtocolServerEndpoint::from_raw(raw) },
            service: None,
            directories: Vec::new(),
            files: Vec::new(),
            pending_flocks: BTreeMap::new(),
            pending_directories: Vec::new(),
            pending_files: Vec::new(),
            pending_renames: Vec::new(),
            mutation_namespace: None,
            backend_generation: 0,
            request_wire: vec![0; MAX_WIRE_BYTES],
            reply_wire: vec![0; MAX_WIRE_BYTES],
            lookup_name: Vec::new(),
            content_versions: ContentVersions::new(),
            shutdown_pending: false,
            stopped: false,
            metrics: Rc::new(Cell::new(FsOperationMetrics::default())),
            process_io: Rc::new(RefCell::new(ProcessIoTable::default())),
            metrics_sequence: 0,
        }
    }
    pub fn install_worker(&mut self, worker: FatWorker<D>) {
        self.service = Some(FatService::new(worker));
    }

    /// Attach a Directory server end accepted from the public filesystem
    /// listener. The listener is intentionally separate from MountControl:
    /// vfsd owns the namespace route, while this server owns the worker's
    /// data-plane endpoints after the mount ticket commits.
    pub fn add_directory_endpoint(&mut self, endpoint: ProtocolServerEndpoint) {
        self.pending_directories.push(DirectoryBinding {
            endpoint,
            path: "/".into(),
            namespace: None,
            confined: false,
            anchor: false,
            scratch: Vec::new(),
        });
    }
    pub fn is_stopped(&self) -> bool {
        self.stopped
    }

    fn flush_lock_grants(&mut self) {
        let grants = match self.service.as_mut() {
            Some(service) => service.flush_lock_grants(),
            None => return,
        };
        for grant in grants {
            let Some(mut pending) = self.pending_flocks.remove(&grant.responder) else {
                continue;
            };
            if pending.responder.reply(&[], &[]).is_err() {
                if let Some(service) = self.service.as_mut() {
                    service.release_session_locks(pending.session);
                }
            }
        }
    }

    fn handle_file_flock(
        &mut self,
        session: u64,
        incoming: &mut naos_idl::IncomingRequest<'_>,
    ) {
        let Some(mut responder) = incoming.responder.take() else {
            return;
        };
        let request = match file::decode_flock_request(incoming.wire) {
            Ok(request) => request,
            Err(_) => {
                let _ = responder.fail(FailInvocation::protocol_violation());
                return;
            }
        };
        if file::validate_flock_request_received_resources(&request, &incoming.resources).is_err()
        {
            let _ = responder.fail(FailInvocation::protocol_violation());
            return;
        }
        let responder_id = responder.get();
        let Some(service) = self.service.as_mut() else {
            let _ = responder.fail(fail(FsError::new(Errno::EIo)));
            return;
        };
        match service.flock(session, request.operation, request.flags, responder_id) {
            Ok(LockRequestOutcome::Granted) => {
                self.flush_lock_grants();
                let _ = responder.reply(&[], &[]);
            }
            Ok(LockRequestOutcome::WouldBlock) => {
                let _ = responder.fail(fail(FsError::new(Errno::EWouldBlock)));
            }
            Ok(LockRequestOutcome::Queued { .. }) => {
                self.pending_flocks
                    .insert(responder_id, PendingFlock { session, responder });
            }
            Err(error) => {
                let _ = responder.fail(fail(error));
            }
        }
    }

    /// Return every endpoint that can make [`serve_once`] do work. The Tokio
    /// NaOS adapter registers this snapshot with Mio; `serve_once` itself then
    /// remains a non-blocking dispatch pass.
    pub fn wait_handles(&self) -> Vec<sys::Handle> {
        let mut handles = Vec::with_capacity(1 + self.directories.len() + self.files.len());
        handles.push(self.control.get());
        handles.extend(
            self.directories
                .iter()
                .map(|binding| binding.endpoint.get()),
        );
        handles.extend(self.files.iter().map(|binding| binding.endpoint.get()));
        handles
    }
    pub fn take_worker(&mut self) -> Option<FatWorker<D>> {
        self.service.take().map(FatService::into_worker)
    }
    pub fn trim_caches(&self, critical: bool) -> (usize, usize) {
        self.service
            .as_ref()
            .map(|service| service.trim_caches(critical))
            .unwrap_or((0, 0))
    }
    pub fn serve_once(&mut self) -> Result<bool, sys::Status> {
        if self.stopped {
            return Ok(false);
        }
        let mut did = false;
        let mut wire = core::mem::take(&mut self.request_wire);
        match receive_request(&self.control, &mut wire) {
            Ok(i) => {
                did = true;
                self.serve_control(i)?;
            }
            Err(naos_idl::CallError::Status(s)) if s == sys::STATUS_WOULD_BLOCK => {}
            Err(naos_idl::CallError::Status(s)) if s == sys::STATUS_PEER_CLOSED => {
                self.stopped = true
            }
            Err(_) => {}
        }
        self.request_wire = wire;
        self.apply_pending_renames();

        // Observe closed File endpoints before servicing Directory metadata
        // operations. A caller may close a file and immediately unlink its
        // pathname; polling directories first would see the stale open
        // description and incorrectly return EBUSY for one dispatch pass.
        let mut i = 0;
        while i < self.files.len() {
            self.apply_pending_renames();
            let mut w = core::mem::take(&mut self.request_wire);
            let r = receive_request(&self.files[i].endpoint, &mut w);
            match r {
                Ok(mut incoming) => {
                    did = true;
                    if incoming.method_id == file::METHOD_FLOCK {
                        let session = self.files[i].description;
                        self.handle_file_flock(session, &mut incoming);
                        i += 1;
                    } else {
                        let region = request_region(&incoming);
                        let Some(worker) = self.service.as_mut() else {
                            return Err(sys::STATUS_PEER_CLOSED);
                        };
                        let state = &mut self.files[i];
                        let mut h = FileContext {
                            service: worker,
                            state,
                            content_versions: &mut self.content_versions,
                            region,
                            metrics: Rc::clone(&self.metrics),
                            caller_pid: incoming.caller_pid,
                            process_io: Rc::clone(&self.process_io),
                        };
                        let _ = file::dispatch(&mut h, incoming, &mut self.reply_wire);
                        i += 1;
                    }
                }
                Err(naos_idl::CallError::Status(s)) if s == sys::STATUS_WOULD_BLOCK => i += 1,
                Err(_) => {
                    let description = self.files[i].description;
                    self.files.swap_remove(i);
                    self.pending_flocks.retain(|_, pending| pending.session != description);
                    if let Some(service) = self.service.as_mut() {
                        service.remove_description(description);
                    }
                    self.flush_lock_grants();
                }
            }
            self.request_wire = w;
        }

        let mut i = 0;
        while i < self.directories.len() {
            self.apply_pending_renames();
            let mut w = core::mem::take(&mut self.request_wire);
            let r = receive_request(&self.directories[i].endpoint, &mut w);
            match r {
                Ok(incoming) => {
                    did = true;
                    let method_id = incoming.method_id;
                    if incoming.method_id == directory::METHOD_RENAME_AT
                        || incoming.method_id == directory::METHOD_LINK_AT
                    {
                        self.serve_pair_method(i, incoming);
                        i += 1;
                        self.request_wire = w;
                        continue;
                    }
                    let Some(worker) = self.service.as_mut() else {
                        return Err(sys::STATUS_PEER_CLOSED);
                    };
                    let region = request_region(&incoming);
                    let state = &mut self.directories[i];
                    let mut h = DirectoryContext {
                        service: worker,
                        state,
                        pending: &mut self.pending_directories,
                        pending_files: &mut self.pending_files,
                        renames: &mut self.pending_renames,
                        content_versions: &mut self.content_versions,
                        mutation_namespace: self.mutation_namespace.clone(),
                        backend_generation: self.backend_generation,
                        region,
                        metrics: Rc::clone(&self.metrics),
                    };
                    if let Err(error) = directory::dispatch(&mut h, incoming, &mut self.reply_wire)
                    {
                        log::error!(
                            "directory dispatch failed method={} error={error:?}",
                            method_id
                        );
                    }
                    i += 1;
                }
                Err(naos_idl::CallError::Status(s)) if s == sys::STATUS_WOULD_BLOCK => i += 1,
                Err(_) => {
                    self.directories.swap_remove(i);
                }
            }
            self.request_wire = w;
        }
        self.directories.append(&mut self.pending_directories);
        self.files.append(&mut self.pending_files);
        self.apply_pending_renames();
        Ok(did)
    }

    /// Serve the revision-2 two-dirfd mutation methods.  The moved
    /// `new_parent` endpoint is a capability, not a stable raw handle, so the
    /// worker resolves its binding path by issuing a re-entrant `path` call
    /// and pumping its own directory endpoints until that call completes.
    /// This keeps cross-directory rename within one FAT worker atomic while
    /// preserving the MOVE disposition contract.
    fn serve_pair_method(&mut self, index: usize, mut incoming: naos_idl::IncomingRequest<'_>) {
        let Some(mut responder) = incoming.responder.take() else {
            return;
        };
        if incoming.method_id == directory::METHOD_LINK_AT {
            let _ = responder.fail(fail(FsError::new(Errno::EOpNotSupp)));
            return;
        }
        let request = match directory::decode_rename_at_request(incoming.wire) {
            Ok(request) => request,
            Err(_) => {
                let _ = responder.fail(FailInvocation::protocol_violation());
                return;
            }
        };
        if directory::validate_rename_at_request_received_resources(&request, &incoming.resources)
            .is_err()
            || request.flags != 0
        {
            let _ = responder.fail(fail(FsError::new(Errno::EInval)));
            return;
        }
        let Some(parent) = incoming.resources.take(request.new_parent) else {
            let _ = responder.fail(fail(FsError::new(Errno::EInval)));
            return;
        };
        let parent = unsafe { ProtocolClientEndpoint::from_raw(parent.into_raw()) };
        let parent_path = match self.probe_directory_path(&parent) {
            Ok(path) => path,
            Err(error) => {
                let _ = responder.fail(error);
                return;
            }
        };
        let old_base = self.directories[index].path.clone();
        let old_path = match join(&old_base, request.first, self.directories[index].confined) {
            Ok(path) => path,
            Err(error) => {
                let _ = responder.fail(error);
                return;
            }
        };
        let new_path = match join(&parent_path, request.second, false) {
            Ok(path) => path,
            Err(error) => {
                let _ = responder.fail(error);
                return;
            }
        };
        let identity_path = absolute(&new_path);
        let generation = if old_path != new_path {
            match self.content_versions.prepare_update(&identity_path) {
                Ok(generation) => generation,
                Err(error) => {
                    let _ = responder.fail(error);
                    return;
                }
            }
        } else {
            None
        };
        let Some(worker) = self.service.as_ref() else {
            let _ = responder.fail(fail(FsError::new(Errno::EIo)));
            return;
        };
        let old_side = match lookup_mutation_side(worker, &old_path, self.backend_generation, true)
        {
            Ok(side) => side,
            Err(error) => {
                let _ = responder.fail(fail(error));
                return;
            }
        };
        let new_side = match lookup_mutation_side(worker, &new_path, self.backend_generation, false)
        {
            Ok(side) => side,
            Err(error) => {
                let _ = responder.fail(fail(error));
                return;
            }
        };
        let old_target = old_side.target.unwrap_or(NodeKey::ZERO);
        let mutation = with_mutation(
            self.mutation_namespace.as_deref(),
            crate::namespace_binding::OP_RENAME,
            old_side.parent,
            old_target,
            new_side.parent,
            new_side.target.unwrap_or(NodeKey::ZERO),
            &old_side.name,
            &new_side.name,
            || worker.rename(&old_path, &new_path),
        );
        if let Err(error) = mutation {
            let _ = responder.fail(error);
            return;
        }
        self.content_versions
            .commit_update(&identity_path, generation);
        self.pending_renames.push((old_path, new_path));
        let mut response_wire = [0_u8; 64];
        let written = directory::encode_rename_at_response(
            &directory::rename_at_response {},
            &mut response_wire,
        )
        .unwrap_or(0);
        let _ = responder.reply(&response_wire[..written], &[]);
    }

    fn probe_directory_path(
        &mut self,
        endpoint: &ProtocolClientEndpoint,
    ) -> Result<String, FailInvocation> {
        let mut request_wire = [0_u8; 32];
        let mut invocation = directory::submit_path(
            endpoint,
            &directory::path_request {},
            ResourceTransferBuilder::new(),
            &mut request_wire,
            0,
        )
        .map_err(call_failure)?;
        let mut response_wire = [0_u8; MAX_WIRE_BYTES];
        for _ in 0..128 {
            match directory::take_path(&mut invocation, &mut response_wire) {
                Ok(response) => {
                    let value = core::str::from_utf8(response.path)
                        .map_err(|_| fail(FsError::new(Errno::EInval)))?;
                    return Ok(String::from(value));
                }
                Err(naos_idl::CallError::Status(sys::STATUS_WOULD_BLOCK)) => {}
                Err(error) => return Err(call_failure(error)),
            }
            let mut progressed = false;
            let count = self.directories.len();
            for index in 0..count {
                let mut wire = vec![0_u8; MAX_WIRE_BYTES];
                match receive_request(&self.directories[index].endpoint, &mut wire) {
                    Ok(request) => {
                        progressed = true;
                        let method_id = request.method_id;
                        if request.method_id == directory::METHOD_RENAME_AT
                            || request.method_id == directory::METHOD_LINK_AT
                        {
                            self.serve_pair_method(index, request);
                        } else {
                            let Some(worker) = self.service.as_mut() else {
                                return Err(fail(FsError::new(Errno::EIo)));
                            };
                            let region = request_region(&request);
                            let state = &mut self.directories[index];
                            let mut handler = DirectoryContext {
                                service: worker,
                                state,
                                pending: &mut self.pending_directories,
                                pending_files: &mut self.pending_files,
                                renames: &mut self.pending_renames,
                                content_versions: &mut self.content_versions,
                                mutation_namespace: self.mutation_namespace.clone(),
                                backend_generation: self.backend_generation,
                                region,
                                metrics: Rc::clone(&self.metrics),
                            };
                            if let Err(error) =
                                directory::dispatch(&mut handler, request, &mut self.reply_wire)
                            {
                                log::error!(
                                    "directory dispatch failed method={} error={error:?}",
                                    method_id
                                );
                            }
                        }
                    }
                    Err(naos_idl::CallError::Status(s)) if s == sys::STATUS_WOULD_BLOCK => {}
                    Err(_) => {}
                }
            }
            if !progressed {
                unsafe { sys::_s_yield() };
            }
        }
        Err(fail(FsError::new(Errno::EIo)))
    }

    fn apply_pending_renames(&mut self) {
        for (old, new) in self.pending_renames.drain(..) {
            for binding in &mut self.directories {
                rewrite_binding_path(&mut binding.path, &old, &new);
            }
            for binding in &mut self.pending_directories {
                rewrite_binding_path(&mut binding.path, &old, &new);
            }
            if let Some(service) = self.service.as_mut() {
                service.rewrite_open_paths(&old, &new);
            }
        }
    }
    fn serve_control(
        &mut self,
        incoming: naos_idl::IncomingRequest<'_>,
    ) -> Result<(), sys::Status> {
        let mut reply_wire = core::mem::take(&mut self.reply_wire);
        let result = control::dispatch(self, incoming, &mut reply_wire);
        self.reply_wire = reply_wire;

        if self.shutdown_pending {
            self.stopped = matches!(&result, Ok(DispatchOutcome::Completed));
            self.shutdown_pending = false;
        }

        match result {
            Ok(_) => Ok(()),
            Err(CallError::Status(status)) => Err(status),
            Err(_) => Err(sys::STATUS_INVALID_ARGUMENT),
        }
    }

    fn add_directory_binding(
        &mut self,
        path: String,
        namespace: Option<Rc<naos_idl::ProtocolClientEndpoint>>,
        anchor: bool,
    ) -> Result<(ResourceSlot, ResourceTransferBuilder<'static>), FailInvocation> {
        let (client, server) =
            directory::create_endpoints(None).map_err(|_| fail(FsError::new(Errno::EIo)))?;
        let client = unsafe { OwnedHandle::from_raw(client.into_raw()) };
        let mut t = ResourceTransferBuilder::new();
        let slot = t
            .push_move(client)
            .map_err(|_| fail(FsError::new(Errno::EIo)))?;
        self.pending_directories.push(DirectoryBinding {
            endpoint: server,
            path,
            namespace,
            confined: false,
            anchor,
            scratch: Vec::new(),
        });
        Ok((slot, t))
    }
}

impl<D: BlockClient + Clone> control::MountControlHandler for MountControlServer<D> {
    fn bind_root<'s>(
        &'s mut self,
        _request: control::bind_root_request,
    ) -> Result<MethodReply<'s, control::bind_root_response>, FailInvocation> {
        let (directory, resources) = self.add_directory_binding("/".into(), None, true)?;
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

        // The moved NamespaceBinding is the vfsd-issued proof that this worker
        // root may be published. Absolute application paths stay inside this
        // mounted FAT root instead of returning to vfsd's placeholder tree.
        let (directory, resources) = self.add_directory_binding("/".into(), None, true)?;
        Ok(MethodReply::with_resources(
            control::bind_node_response { directory },
            resources,
        ))
    }

    fn sync<'s>(
        &'s mut self,
        _request: control::sync_request,
    ) -> Result<MethodReply<'s, control::sync_response>, FailInvocation> {
        let worker = self
            .service
            .as_ref()
            .ok_or_else(|| fail(FsError::new(Errno::EIo)))?;
        worker
            .sync(true)
            .map_err(|_| fail(FsError::new(Errno::EIo)))?;
        Ok(MethodReply::new(control::sync_response {}))
    }

    fn get_metrics<'s>(
        &'s mut self,
        _request: control::get_metrics_request,
    ) -> Result<MethodReply<'s, control::get_metrics_response>, FailInvocation> {
        let worker = self
            .service
            .as_ref()
            .ok_or_else(|| fail(FsError::new(Errno::EIo)))?;
        let operations = self.metrics.get();
        let backend = worker.read_cache_stats();
        self.metrics_sequence = self.metrics_sequence.saturating_add(1);
        let sample_time_ns = servicekit::monotonic_ticks().saturating_mul(1_000);
        let clock_domain = if sample_time_ns == 0 { 0 } else { 1 };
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
                    },
                open_ops: operations.open_ops,
                read_ops: operations.read_ops,
                read_bytes: operations.read_bytes,
                write_ops: operations.write_ops,
                write_bytes: operations.write_bytes,
                stat_ops: operations.stat_ops,
                getdents_ops: operations.getdents_ops,
                cache_hits: backend.hits,
                cache_misses: backend.misses,
                backend_read_ops: backend.block_read_ops,
                backend_read_bytes: backend.block_read_bytes,
                backend_read_time_ns: backend.block_read_time_ns,
                backend_write_ops: backend.block_write_ops,
                backend_write_bytes: backend.block_write_bytes,
                backend_write_time_ns: backend.block_write_time_ns,
                backend_flush_ops: backend.block_flush_ops,
                backend_flush_time_ns: backend.block_flush_time_ns,
                errors: operations.errors,
                backend_errors: backend.backend_errors,
                sample_sequence: self.metrics_sequence,
                sample_time_ns,
                clock_domain,
                block_size: 0,
                total_blocks: 0,
                free_blocks: 0,
                total_inodes: 0,
                free_inodes: 0,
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
        if self.directories.iter().any(|directory| !directory.anchor)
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
        let worker = self
            .service
            .as_ref()
            .ok_or_else(|| fail(FsError::new(Errno::EIo)))?;
        let side =
            lookup_mutation_side(worker, path, self.backend_generation, true).map_err(fail)?;
        self.lookup_name = side.name;
        let target = side.target.unwrap_or(NodeKey::ZERO);
        Ok(MethodReply::new(control::lookup_target_response {
            parent_dir: control::NodeKey {
                node_id: side.parent.node_id,
                generation: side.parent.generation,
            },
            node: control::NodeKey {
                node_id: target.node_id,
                generation: target.generation,
            },
            name_size: self.lookup_name.len() as u64,
            name: &self.lookup_name,
        }))
    }
}

struct DirectoryContext<'a, D: BlockClient + Clone> {
    service: &'a mut FatService<D>,
    state: &'a mut DirectoryBinding,
    pending: &'a mut Vec<DirectoryBinding>,
    pending_files: &'a mut Vec<FileBinding>,
    renames: &'a mut Vec<(String, String)>,
    content_versions: &'a mut ContentVersions,
    mutation_namespace: Option<Rc<naos_idl::ProtocolClientEndpoint>>,
    backend_generation: u64,
    /// Slot-0 region handle of the request being dispatched, already checked
    /// by the generated binding/scope/rights/disposition validation.
    region: Option<sys::Handle>,
    metrics: Rc<Cell<FsOperationMetrics>>,
}

fn rewrite_binding_path(path: &mut String, old: &str, new: &str) {
    let is_descendant = path.len() > old.len()
        && path.starts_with(old)
        && path.as_bytes().get(old.len()) == Some(&b'/');
    if path == old || is_descendant {
        let suffix = String::from(&path[old.len()..]);
        path.clear();
        path.push_str(new);
        path.push_str(&suffix);
    }
}

struct MutationSide {
    parent: NodeKey,
    target: Option<NodeKey>,
    name: Vec<u8>,
}

/// Split a worker-local path without changing its semantics. The parent is
/// looked up independently so begin_mutation never reserves a guessed node.
fn mutation_path_parts(path: &str) -> Result<(String, Vec<u8>), FsError> {
    let relative = path.trim_start_matches('/');
    let relative = relative.strip_suffix('/').unwrap_or(relative);
    if relative.is_empty()
        || relative
            .split('/')
            .any(|component| component.is_empty() || component == "." || component == "..")
    {
        return Err(FsError::new(Errno::EInval));
    }
    let (parent, name) = match relative.rsplit_once('/') {
        Some((parent, name)) => (parent, name),
        None => ("", relative),
    };
    if name.is_empty() || name.len() > 255 {
        return Err(FsError::new(Errno::ENameTooLong));
    }
    let parent = if parent.is_empty() {
        String::from("/")
    } else {
        alloc::format!("/{parent}")
    };
    Ok((parent, name.as_bytes().to_vec()))
}

fn lookup_mutation_side<D: BlockClient + Clone>(
    service: &FatService<D>,
    path: &str,
    generation: u64,
    target_required: bool,
) -> Result<MutationSide, FsError> {
    let (parent_path, name) = mutation_path_parts(path)?;
    let parent_stat = service.lookup(&parent_path)?;
    if parent_stat.kind != NodeKind::Dir {
        return Err(FsError::new(Errno::ENotDir));
    }
    let target = match service.lookup(path) {
        Ok(stat) => Some(NodeKey {
            node_id: stat.ino,
            generation,
        }),
        Err(error) if error.errno == Errno::ENoent && !target_required => None,
        Err(error) => return Err(error),
    };
    Ok(MutationSide {
        parent: NodeKey {
            node_id: parent_stat.ino,
            generation,
        },
        target,
        name,
    })
}

/// Run one worker-local metadata operation under the vfsd reservation. The
/// None case is reserved for host fixture servers, which do not have a
/// kernel capability carrying NamespaceBinding.
fn with_mutation<T>(
    namespace: Option<&ProtocolClientEndpoint>,
    operation: u32,
    old_parent: NodeKey,
    old_target: NodeKey,
    new_parent: NodeKey,
    new_target: NodeKey,
    old_name: &[u8],
    new_name: &[u8],
    apply: impl FnOnce() -> Result<T, FsError>,
) -> Result<T, FailInvocation> {
    let ticket = match namespace {
        Some(namespace) => Some(
            crate::namespace_binding::begin_mutation(
                namespace, operation, old_parent, old_target, new_parent, new_target, old_name,
                new_name,
            )
            .map_err(|error| {
                log::error!(
                    "mutation reservation request failed operation={} error={error:?}",
                    operation
                );
                call_failure(error)
            })?,
        ),
        None => None,
    };

    match apply() {
        Ok(value) => {
            if let Some(ticket) = ticket {
                crate::namespace_binding::commit_or_reconcile(&ticket).map_err(call_failure)?;
            }
            Ok(value)
        }
        Err(error) => {
            if let Some(ticket) = ticket {
                if let Err(abort_error) = crate::namespace_binding::abort(&ticket) {
                    log::error!(
                        "mutation apply failed errno={} and abort failed error={abort_error:?}",
                        error.errno.to_i32()
                    );
                    return Err(call_failure(abort_error));
                }
            }
            log::error!("mutation apply failed errno={}", error.errno.to_i32());
            Err(fail(error))
        }
    }
}

impl<D: BlockClient + Clone> DirectoryContext<'_, D> {
    fn join_path(&self, child: &[u8]) -> Result<String, FailInvocation> {
        join(&self.state.path, child, self.state.confined)
    }

    fn mutation_namespace(&self) -> Option<&ProtocolClientEndpoint> {
        self.mutation_namespace.as_deref()
    }

    fn new_side(&self, path: &str) -> Result<MutationSide, FailInvocation> {
        lookup_mutation_side(self.service, path, self.backend_generation, false).map_err(|error| {
            log::error!(
                "mutation new-side lookup failed path={} errno={}",
                path,
                error.errno.to_i32()
            );
            fail(error)
        })
    }

    fn old_side(&self, path: &str) -> Result<MutationSide, FailInvocation> {
        lookup_mutation_side(self.service, path, self.backend_generation, true).map_err(|error| {
            log::error!(
                "mutation old-side lookup failed path={} errno={}",
                path,
                error.errno.to_i32()
            );
            fail(error)
        })
    }

    fn open_dir(
        &mut self,
        path: String,
        confined: bool,
    ) -> Result<(ResourceSlot, ResourceTransferBuilder<'static>), FailInvocation> {
        let (c, s) =
            directory::create_endpoints(None).map_err(|_| fail(FsError::new(Errno::EIo)))?;
        let c = unsafe { OwnedHandle::from_raw(c.into_raw()) };
        let mut t = ResourceTransferBuilder::new();
        let slot = t.push_move(c).map_err(|_| fail(FsError::new(Errno::EIo)))?;
        self.pending.push(DirectoryBinding {
            endpoint: s,
            path,
            namespace: self.state.namespace.clone(),
            confined,
            anchor: false,
            scratch: Vec::new(),
        });
        Ok((slot, t))
    }
    fn open_file(
        &mut self,
        path: String,
        flags: u64,
    ) -> Result<(ResourceSlot, ResourceTransferBuilder<'static>), FailInvocation> {
        let (c, s) = file::create_endpoints(None).map_err(|_| fail(FsError::new(Errno::EIo)))?;
        let c = unsafe { OwnedHandle::from_raw(c.into_raw()) };
        let mut t = ResourceTransferBuilder::new();
        let slot = t.push_move(c).map_err(|_| fail(FsError::new(Errno::EIo)))?;
        let description = self.service.open_description(path, flags);
        self.pending_files.push(FileBinding {
            endpoint: s,
            description,
            regions: servicekit::session_region::RegisteredRegionTable::default(),
        });
        Ok((slot, t))
    }
}
impl<D: BlockClient + Clone> DirectoryHandler for DirectoryContext<'_, D> {
    fn open<'s>(
        &'s mut self,
        r: directory::open_request<'_>,
    ) -> Result<MethodReply<'s, directory::open_response>, FailInvocation> {
        let raw_path = strip_nul(r.path);
        let chroot = r.flags & OPEN_CHROOT != 0;
        if raw_path.len() > 1
            && raw_path[0] == b'/'
            && self.state.namespace.is_some()
            && !self.state.confined
            && !chroot
        {
            let namespace = self.state.namespace.as_ref().expect("checked above");
            let object = resolve_absolute(namespace, raw_path, r.flags)?;
            let mut resources = ResourceTransferBuilder::new();
            let slot = resources
                .push_move(object)
                .map_err(|_| fail(FsError::new(Errno::EIo)))?;
            return Ok(MethodReply::with_resources(
                directory::open_response { object: slot },
                resources,
            ));
        }
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Open);
        let p = self.join_path(r.path).map_err(|error| {
            log::error!(
                "directory open path join failed base={} errno={:?}",
                self.state.path,
                error
            );
            error
        })?;
        let lookup_result = self.service.lookup(&p);
        let n = match lookup_result {
            Ok(n) => n,
            Err(e) if e.errno == Errno::ENoent && r.flags & OPEN_CREATE != 0 => {
                if r.flags & OPEN_DIRECTORY != 0 {
                    return Err(fail(e));
                }
                let side = self.new_side(&p)?;
                with_mutation(
                    self.mutation_namespace(),
                    crate::namespace_binding::OP_CREATE,
                    NodeKey::ZERO,
                    NodeKey::ZERO,
                    side.parent,
                    NodeKey::ZERO,
                    &[],
                    &side.name,
                    || self.service.create_file(&p).map(|_| ()),
                )?;
                match self.service.lookup(&p) {
                    Ok(value) => value,
                    Err(error) => {
                        log::error!(
                            "directory open created path lookup failed path={} errno={}",
                            p,
                            error.errno.to_i32()
                        );
                        return Err(fail(error));
                    }
                }
            }
            Err(e) => {
                log::error!(
                    "directory open lookup failed path={} errno={:?}",
                    p,
                    e.errno
                );
                return Err(fail(e));
            }
        };
        if r.flags & OPEN_CREATE != 0 && r.mode & OPEN_EXCL != 0 {
            return Err(fail(FsError::new(Errno::EExist)));
        }
        if n.kind == NodeKind::Dir {
            if r.flags & OPEN_TRUNC != 0 {
                return Err(fail(FsError::new(Errno::EIsDir)));
            }
            let (slot, t) = self.open_dir(absolute(&p), self.state.confined || chroot)?;
            let reply = MethodReply::with_resources(directory::open_response { object: slot }, t);
            operation.complete(0);
            Ok(reply)
        } else {
            if r.flags & OPEN_DIRECTORY != 0 {
                return Err(fail(FsError::new(Errno::ENotDir)));
            }
            if r.flags & OPEN_TRUNC != 0 {
                let path = absolute(&p);
                let generation = if n.size != 0 {
                    self.content_versions.prepare_update(&path)?
                } else {
                    None
                };
                self.content_versions.commit_update(&path, generation);
                self.service.truncate(&p).map_err(fail)?;
            }
            let (slot, t) = self.open_file(absolute(&p), r.mode)?;
            let reply = MethodReply::with_resources(directory::open_response { object: slot }, t);
            operation.complete(0);
            Ok(reply)
        }
    }
    fn list<'s>(
        &'s mut self,
        r: directory::list_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, directory::list_response>, FailInvocation> {
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Getdents);
        // `requested_bytes == 0` means "fill the maximum page"; the granted
        // window still bounds the write.  A zero-byte window is a legal empty
        // page and must not install a zero-length mapping.
        let window = if r.requested_bytes == 0 {
            65_536
        } else {
            r.requested_bytes
        };
        let window = usize::try_from(window).map_err(|_| fail(FsError::new(Errno::EInval)))?;
        if window == 0 {
            let reply = MethodReply::new(directory::list_response {
                next: r.offset,
                count: 0,
                bytes: 0,
            });
            operation.complete(0);
            return Ok(reply);
        }
        let handle = region_handle(self.region)?;
        let list_result = servicekit::memory::with_region_write(handle, 0, window, |out| {
            self.service
                .list(&self.state.path, r.offset, r.requested_bytes, out)
        });
        let (next, count, bytes) = list_result
            .map_err(|_| fail(FsError::new(Errno::EInval)))?
            .map_err(fail)?;
        let reply = MethodReply::new(directory::list_response { next, count, bytes });
        operation.complete(bytes);
        Ok(reply)
    }
    fn stat<'s>(
        &'s mut self,
        _: directory::stat_request,
    ) -> Result<MethodReply<'s, directory::stat_response>, FailInvocation> {
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Stat);
        let n = self.service.lookup(&self.state.path).map_err(fail)?;
        let reply = MethodReply::new(directory::stat_response {
            value: stat_value(n, self.service.device_id()),
        });
        operation.complete(0);
        Ok(reply)
    }
    fn create<'s>(
        &'s mut self,
        r: directory::create_request<'_>,
    ) -> Result<MethodReply<'s, directory::create_response>, FailInvocation> {
        let p = self.join_path(r.path)?;
        let side = self.new_side(&p)?;
        let operation = if r.flags & CREATE_DIRECTORY != 0 {
            crate::namespace_binding::OP_MKDIR
        } else {
            crate::namespace_binding::OP_CREATE
        };
        with_mutation(
            self.mutation_namespace(),
            operation,
            NodeKey::ZERO,
            NodeKey::ZERO,
            side.parent,
            NodeKey::ZERO,
            &[],
            &side.name,
            || {
                if r.flags & CREATE_DIRECTORY != 0 {
                    self.service.mkdir(&p)
                } else {
                    self.service.create_file(&p).map(|_| ())
                }
            },
        )?;
        Ok(MethodReply::new(directory::create_response {}))
    }
    fn remove<'s>(
        &'s mut self,
        r: directory::remove_request<'_>,
    ) -> Result<MethodReply<'s, directory::remove_response>, FailInvocation> {
        let p = self.join_path(r.path)?;
        // FAT has no inode-based reopen API. Refuse unlink while a live File
        // endpoint still names this object instead of returning success and
        // making the open description fail on its next I/O.
        if r.flags & CREATE_DIRECTORY == 0 && self.service.has_open_path(&p) {
            return Err(fail(FsError::new(Errno::EBusy)));
        }
        let side = self.old_side(&p)?;
        let operation = if r.flags & CREATE_DIRECTORY != 0 {
            crate::namespace_binding::OP_RMDIR
        } else {
            crate::namespace_binding::OP_UNLINK
        };
        let path = absolute(&p);
        let generation = if r.flags & CREATE_DIRECTORY == 0 {
            self.content_versions.prepare_update(&path)?
        } else {
            None
        };
        with_mutation(
            self.mutation_namespace(),
            operation,
            side.parent,
            side.target.unwrap_or(NodeKey::ZERO),
            NodeKey::ZERO,
            NodeKey::ZERO,
            &side.name,
            &[],
            || {
                if r.flags & CREATE_DIRECTORY != 0 {
                    self.service.rmdir(&p)
                } else {
                    self.service.unlink(&p)
                }
            },
        )?;
        self.content_versions.commit_update(&path, generation);
        Ok(MethodReply::new(directory::remove_response {}))
    }
    fn path<'s>(
        &'s mut self,
        _: directory::path_request,
    ) -> Result<MethodReply<'s, directory::path_response<'s>>, FailInvocation> {
        self.state.scratch = self.state.path.as_bytes().to_vec();
        Ok(MethodReply::new(directory::path_response {
            path: &self.state.scratch,
        }))
    }
    fn access<'s>(
        &'s mut self,
        r: directory::access_request<'_>,
    ) -> Result<MethodReply<'s, directory::access_response>, FailInvocation> {
        let p = self.join_path(r.path)?;
        let mode = u32::try_from(r.mode).map_err(|_| fail(FsError::new(Errno::EInval)))?;
        self.service.access(&p, mode).map_err(fail)?;
        Ok(MethodReply::new(directory::access_response {}))
    }
    fn rename<'s>(
        &'s mut self,
        r: directory::rename_request<'_>,
    ) -> Result<MethodReply<'s, directory::rename_response>, FailInvocation> {
        let old_path = self.join_path(r.first)?;
        let new_path = self.join_path(r.second)?;
        let identity_path = absolute(&new_path);
        let generation = if old_path != new_path {
            self.content_versions.prepare_update(&identity_path)?
        } else {
            None
        };
        let old_side = self.old_side(&old_path)?;
        let new_side = self.new_side(&new_path)?;
        with_mutation(
            self.mutation_namespace(),
            crate::namespace_binding::OP_RENAME,
            old_side.parent,
            old_side.target.unwrap_or(NodeKey::ZERO),
            new_side.parent,
            new_side.target.unwrap_or(NodeKey::ZERO),
            &old_side.name,
            &new_side.name,
            || self.service.rename(&old_path, &new_path),
        )?;
        self.content_versions
            .commit_update(&identity_path, generation);
        self.renames.push((old_path, new_path));
        Ok(MethodReply::new(directory::rename_response {}))
    }
    fn link<'s>(
        &'s mut self,
        _: directory::link_request<'_>,
    ) -> Result<MethodReply<'s, directory::link_response>, FailInvocation> {
        Err(fail(FsError::new(Errno::EOpNotSupp)))
    }
    fn symlink<'s>(
        &'s mut self,
        _: directory::symlink_request<'_>,
    ) -> Result<MethodReply<'s, directory::symlink_response>, FailInvocation> {
        Err(fail(FsError::new(Errno::EOpNotSupp)))
    }
    fn readlink<'s>(
        &'s mut self,
        _: directory::readlink_request<'_>,
    ) -> Result<MethodReply<'s, directory::readlink_response<'s>>, FailInvocation> {
        Err(fail(FsError::new(Errno::EOpNotSupp)))
    }
    fn set_current<'s>(
        &'s mut self,
        _: directory::set_current_request,
    ) -> Result<MethodReply<'s, directory::set_current_response>, FailInvocation> {
        Err(fail(FsError::new(Errno::EOpNotSupp)))
    }
    fn set_root<'s>(
        &'s mut self,
        _: directory::set_root_request,
    ) -> Result<MethodReply<'s, directory::set_root_response>, FailInvocation> {
        Err(fail(FsError::new(Errno::EOpNotSupp)))
    }
    fn clone_binding<'s>(
        &'s mut self,
        _: directory::clone_binding_request,
    ) -> Result<MethodReply<'s, directory::clone_binding_response>, FailInvocation> {
        let (slot, t) = self.open_dir(self.state.path.clone(), self.state.confined)?;
        Ok(MethodReply::with_resources(
            directory::clone_binding_response { directory: slot },
            t,
        ))
    }
    fn clone_scoped<'s>(
        &'s mut self,
        request: directory::clone_scoped_request,
    ) -> Result<MethodReply<'s, directory::clone_scoped_response>, FailInvocation> {
        if request.scope_flags & !7 != 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        let confined = self.state.confined || (request.scope_flags & 1 != 0);
        let (slot, t) = self.open_dir(self.state.path.clone(), confined)?;
        Ok(MethodReply::with_resources(
            directory::clone_scoped_response { directory: slot },
            t,
        ))
    }
    fn set_metadata<'s>(
        &'s mut self,
        request: directory::set_metadata_request<'_>,
    ) -> Result<MethodReply<'s, directory::set_metadata_response>, FailInvocation> {
        if request.flags & !LOOKUP_NOFOLLOW != 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        let path = self.join_path(request.path)?;
        let u = request.update;
        self.service
            .set_metadata(
                &path,
                u.mask,
                u.mode,
                (u.access_seconds, u.access_nanoseconds),
                (u.modify_seconds, u.modify_nanoseconds),
            )
            .map_err(fail)?;
        Ok(MethodReply::new(directory::set_metadata_response {}))
    }

    fn stat_node<'s>(
        &'s mut self,
        r: directory::stat_node_request<'_>,
    ) -> Result<MethodReply<'s, directory::stat_node_response>, FailInvocation> {
        if r.flags & !LOOKUP_NOFOLLOW != 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        let p = self.join_path(r.path)?;
        let n = self.service.lookup(&p).map_err(fail)?;
        Ok(MethodReply::new(directory::stat_node_response {
            value: stat_value(n, self.service.device_id()),
        }))
    }
    fn sync<'s>(
        &'s mut self,
        _: directory::sync_request,
    ) -> Result<MethodReply<'s, directory::sync_response>, FailInvocation> {
        self.service.sync(false).map_err(fail)?;
        Ok(MethodReply::new(directory::sync_response {}))
    }
    fn rename_at<'s>(
        &'s mut self,
        _: directory::rename_at_request<'_>,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, directory::rename_at_response>, FailInvocation> {
        Err(fail(FsError::new(Errno::EOpNotSupp)))
    }
    fn link_at<'s>(
        &'s mut self,
        _: directory::link_at_request<'_>,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, directory::link_at_response>, FailInvocation> {
        Err(fail(FsError::new(Errno::EOpNotSupp)))
    }
}

struct FileContext<'a, D: BlockClient + Clone> {
    service: &'a mut FatService<D>,
    state: &'a mut FileBinding,
    content_versions: &'a mut ContentVersions,
    /// Slot-0 region handle of the request being dispatched, already checked
    /// by the generated binding/scope/rights/disposition validation.
    region: Option<sys::Handle>,
    metrics: Rc<Cell<FsOperationMetrics>>,
    caller_pid: u64,
    process_io: Rc<RefCell<ProcessIoTable>>,
}
impl<D: BlockClient + Clone> FileContext<'_, D> {
    fn description(&self) -> Result<crate::core::OpenDescription, FailInvocation> {
        self.service
            .description(self.state.description)
            .cloned()
            .ok_or_else(|| fail(FsError::new(Errno::EBadf)))
    }

    fn readable(&self) -> Result<(), FailInvocation> {
        if self.description()?.flags & OPEN_READ != 0 {
            Ok(())
        } else {
            Err(fail(FsError::new(Errno::EBadf)))
        }
    }
    fn writable(&self) -> Result<(), FailInvocation> {
        if self.description()?.flags & OPEN_WRITE != 0 {
            Ok(())
        } else {
            Err(fail(FsError::new(Errno::EBadf)))
        }
    }
    /// Read from `o` into the caller's mapped region window.  The bytes go
    /// straight into the region, so no intermediate buffer is needed.
    fn read_at(&mut self, o: i64, out: &mut [u8]) -> Result<usize, FailInvocation> {
        if o < 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        let description = self.description()?;
        self.service
            .read_at(&description.path, o as u64, out)
            .map_err(fail)
    }
}
impl<D: BlockClient + Clone> FileHandler for FileContext<'_, D> {
    fn set_metadata<'s>(
        &'s mut self,
        request: file::set_metadata_request,
    ) -> Result<MethodReply<'s, file::set_metadata_response>, FailInvocation> {
        let path = self.description()?.path;
        let u = request.update;
        self.service
            .set_metadata(
                &path,
                u.mask,
                u.mode,
                (u.access_seconds, u.access_nanoseconds),
                (u.modify_seconds, u.modify_nanoseconds),
            )
            .map_err(fail)?;
        Ok(MethodReply::new(file::set_metadata_response {}))
    }

    fn flock<'s>(
        &'s mut self,
        request: file::flock_request,
    ) -> Result<MethodReply<'s, file::flock_response>, FailInvocation> {
        let session = self.state.description;
        match self
            .service
            .flock(session, request.operation, request.flags, 0)
            .map_err(fail)?
        {
            LockRequestOutcome::Granted => {
                let _ = self.service.flush_lock_grants();
                Ok(MethodReply::new(file::flock_response {}))
            }
            LockRequestOutcome::WouldBlock => {
                Err(fail(FsError::new(Errno::EWouldBlock)))
            }
            LockRequestOutcome::Queued { request_id } => {
                let _ = self.service.cancel_flock(session, request_id);
                Err(fail(FsError::new(Errno::EWouldBlock)))
            }
        }
    }

    fn register_region<'s>(
        &'s mut self,
        r: file::register_region_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::register_region_response>, FailInvocation> {
        let size = usize::try_from(r.size).map_err(|_| fail(FsError::new(Errno::EInval)))?;
        let handle = region_handle(self.region)?;
        let region_id = self
            .state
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
        self.state
            .regions
            .unregister(r.region_id)
            .map_err(|_| fail(FsError::new(Errno::ENoent)))?;
        Ok(MethodReply::new(file::unregister_region_response {}))
    }

    fn pread_registered<'s>(
        &'s mut self,
        r: file::pread_registered_request,
    ) -> Result<MethodReply<'s, file::pread_registered_response>, FailInvocation> {
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Read)
            .with_process_io(Rc::clone(&self.process_io), self.caller_pid);
        self.readable()?;
        let bytes = transfer_bytes(r.size)?;
        if bytes == 0 {
            operation.complete(0);
            return Ok(MethodReply::new(file::pread_registered_response { count: 0 }));
        }
        let region = self
            .state
            .regions
            .get(r.region_id)
            .map_err(|_| fail(FsError::new(Errno::ENoent)))?;
        let count = region
            .with_write_slice(r.region_offset, bytes, |out| self.read_at(r.offset, out))
            .map_err(|err| {
                use servicekit::session_region::RegionError;
                match err {
                    RegionError::AccessDenied => fail(FsError::new(Errno::EAccess)),
                    _ => fail(FsError::new(Errno::EInval)),
                }
            })?? as u64;
        operation.complete(count);
        Ok(MethodReply::new(file::pread_registered_response { count }))
    }

    fn pwrite_registered<'s>(
        &'s mut self,
        r: file::pwrite_registered_request,
    ) -> Result<MethodReply<'s, file::pwrite_registered_response>, FailInvocation> {
        if r.offset < 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Write)
            .with_process_io(Rc::clone(&self.process_io), self.caller_pid);
        self.writable()?;
        let bytes = transfer_bytes(r.size)?;
        if bytes == 0 {
            operation.complete(0);
            return Ok(MethodReply::new(file::pwrite_registered_response { count: 0 }));
        }
        let description = self.description()?;
        let generation = self.content_versions.prepare_update(&description.path)?;
        let region = self
            .state
            .regions
            .get(r.region_id)
            .map_err(|_| fail(FsError::new(Errno::ENoent)))?;
        let count = region
            .with_read_slice(r.region_offset, bytes, |input| {
                self.service
                    .write_at(&description.path, r.offset as u64, input)
            })
            .map_err(|err| {
                use servicekit::session_region::RegionError;
                match err {
                    RegionError::AccessDenied => fail(FsError::new(Errno::EAccess)),
                    _ => fail(FsError::new(Errno::EInval)),
                }
            })?
            .map_err(fail)? as u64;
        self.content_versions
            .commit_update(&description.path, generation);
        operation.complete(count);
        Ok(MethodReply::new(file::pwrite_registered_response { count }))
    }

    fn pread<'s>(
        &'s mut self,
        r: file::pread_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::pread_response>, FailInvocation> {
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Read)
            .with_process_io(Rc::clone(&self.process_io), self.caller_pid);
        self.readable()?;
        let bytes = transfer_bytes(r.size)?;
        // A zero-byte transfer is a legal empty read and must not install a
        // zero-length mapping.
        if bytes == 0 {
            let reply = MethodReply::new(file::pread_response { count: 0 });
            operation.complete(0);
            return Ok(reply);
        }
        let handle = region_handle(self.region)?;
        let offset = r.offset;
        let count = servicekit::memory::with_region_write(handle, 0, bytes, |out| {
            self.read_at(offset, out)
        })
        .map_err(|_| fail(FsError::new(Errno::EInval)))??;
        let reply = MethodReply::new(file::pread_response {
            count: count as u64,
        });
        operation.complete(count as u64);
        Ok(reply)
    }
    fn pwrite<'s>(
        &'s mut self,
        r: file::pwrite_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::pwrite_response>, FailInvocation> {
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Write)
            .with_process_io(Rc::clone(&self.process_io), self.caller_pid);
        self.writable()?;
        let bytes = transfer_bytes(r.size)?;
        if r.offset < 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        if bytes == 0 {
            let reply = MethodReply::new(file::pwrite_response { count: 0 });
            operation.complete(0);
            return Ok(reply);
        }
        let handle = region_handle(self.region)?;
        let description = self.description()?;
        let generation = self.content_versions.prepare_update(&description.path)?;
        self.content_versions
            .commit_update(&description.path, generation);
        let offset = r.offset as u64;
        let count = servicekit::memory::with_region_read(handle, 0, bytes, |data| {
            self.service.write_at(&description.path, offset, data)
        })
        .map_err(|_| fail(FsError::new(Errno::EInval)))?
        .map_err(fail)?;
        let reply = MethodReply::new(file::pwrite_response {
            count: count as u64,
        });
        operation.complete(count as u64);
        Ok(reply)
    }
    fn seek<'s>(
        &'s mut self,
        r: file::seek_request,
    ) -> Result<MethodReply<'s, file::seek_response>, FailInvocation> {
        // Wire codes follow mlibc/Rust NaOS protocol constants: 0=current,
        // 1=begin, 2=end (not the libc SEEK_* values themselves).
        let description = self.description()?;
        let b = match r.whence {
            0 => description.offset,
            1 => 0,
            2 => self.service.lookup(&description.path).map_err(fail)?.size as i64,
            _ => return Err(fail(FsError::new(Errno::EInval))),
        };
        let n = b
            .checked_add(r.offset)
            .ok_or_else(|| fail(FsError::new(Errno::EInval)))?;
        if n < 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        if !self.service.set_offset(self.state.description, n) {
            return Err(fail(FsError::new(Errno::EBadf)));
        }
        Ok(MethodReply::new(file::seek_response { offset: n }))
    }
    fn stat<'s>(
        &'s mut self,
        _: file::stat_request,
    ) -> Result<MethodReply<'s, file::stat_response>, FailInvocation> {
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Stat);
        let description = self.description()?;
        let n = self.service.lookup(&description.path).map_err(fail)?;
        let reply = MethodReply::new(file::stat_response {
            value: file_stat(n, self.service.device_id()),
        });
        operation.complete(0);
        Ok(reply)
    }
    fn sync<'s>(
        &'s mut self,
        _: file::sync_request,
    ) -> Result<MethodReply<'s, file::sync_response>, FailInvocation> {
        self.service.sync(true).map_err(fail)?;
        Ok(MethodReply::new(file::sync_response {}))
    }
    fn truncate<'s>(
        &'s mut self,
        r: file::truncate_request,
    ) -> Result<MethodReply<'s, file::truncate_response>, FailInvocation> {
        self.writable()?;
        let description = self.description()?;
        let old_size = self.service.lookup(&description.path).map_err(fail)?.size;
        let generation = if old_size != r.length {
            self.content_versions.prepare_update(&description.path)?
        } else {
            None
        };
        self.content_versions
            .commit_update(&description.path, generation);
        self.service
            .truncate_to(&description.path, r.length)
            .map_err(fail)?;
        Ok(MethodReply::new(file::truncate_response {}))
    }
    fn allocate<'s>(
        &'s mut self,
        _: file::allocate_request,
    ) -> Result<MethodReply<'s, file::allocate_response>, FailInvocation> {
        Err(fail(FsError::new(Errno::EOpNotSupp)))
    }
    fn get_flags<'s>(
        &'s mut self,
        _: file::get_flags_request,
    ) -> Result<MethodReply<'s, file::get_flags_response>, FailInvocation> {
        let description = self.description()?;
        Ok(MethodReply::new(file::get_flags_response {
            flags: description.flags,
        }))
    }
    fn set_flags<'s>(
        &'s mut self,
        r: file::set_flags_request,
    ) -> Result<MethodReply<'s, file::set_flags_response>, FailInvocation> {
        if !self.service.set_flags(self.state.description, r.flags) {
            return Err(fail(FsError::new(Errno::EBadf)));
        }
        Ok(MethodReply::new(file::set_flags_response {}))
    }
    fn device_control<'s>(
        &'s mut self,
        _: file::device_control_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::device_control_response>, FailInvocation> {
        Err(fail(FsError::new(Errno::EOpNotSupp)))
    }
    fn read<'s>(
        &'s mut self,
        r: file::read_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::read_response>, FailInvocation> {
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Read)
            .with_process_io(Rc::clone(&self.process_io), self.caller_pid);
        self.readable()?;
        let bytes = transfer_bytes(r.size)?;
        if bytes == 0 {
            let reply = MethodReply::new(file::read_response { count: 0 });
            operation.complete(0);
            return Ok(reply);
        }
        let handle = region_handle(self.region)?;
        let offset = self.description()?.offset;
        let count = servicekit::memory::with_region_write(handle, 0, bytes, |out| {
            self.read_at(offset, out)
        })
        .map_err(|_| fail(FsError::new(Errno::EInval)))??;
        if !self
            .service
            .set_offset(self.state.description, offset + count as i64)
        {
            return Err(fail(FsError::new(Errno::EBadf)));
        }
        let reply = MethodReply::new(file::read_response {
            count: count as u64,
        });
        operation.complete(count as u64);
        Ok(reply)
    }
    fn write<'s>(
        &'s mut self,
        r: file::write_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::write_response>, FailInvocation> {
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Write)
            .with_process_io(Rc::clone(&self.process_io), self.caller_pid);
        self.writable()?;
        let bytes = transfer_bytes(r.size)?;
        if bytes == 0 {
            let reply = MethodReply::new(file::write_response { count: 0 });
            operation.complete(0);
            return Ok(reply);
        }
        let handle = region_handle(self.region)?;
        let description = self.description()?;
        let generation = self.content_versions.prepare_update(&description.path)?;
        self.content_versions
            .commit_update(&description.path, generation);
        let o = if description.flags & OPEN_APPEND != 0 {
            self.service.lookup(&description.path).map_err(fail)?.size as i64
        } else {
            description.offset
        };
        let count = servicekit::memory::with_region_read(handle, 0, bytes, |data| {
            self.service.write_at(&description.path, o as u64, data)
        })
        .map_err(|_| fail(FsError::new(Errno::EInval)))?
        .map_err(fail)?;
        if !self
            .service
            .set_offset(self.state.description, o + count as i64)
        {
            return Err(fail(FsError::new(Errno::EBadf)));
        }
        let reply = MethodReply::new(file::write_response {
            count: count as u64,
        });
        operation.complete(count as u64);
        Ok(reply)
    }
    fn preadv<'s>(
        &'s mut self,
        r: file::preadv_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::preadv_response>, FailInvocation> {
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Read)
            .with_process_io(Rc::clone(&self.process_io), self.caller_pid);
        self.readable()?;
        let bytes = transfer_bytes(r.size)?;
        let segment_count = iov_segment_count(&r.layout, r.size)?;
        if r.offset < 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        if bytes == 0 {
            let reply = MethodReply::new(file::preadv_response { count: 0 });
            operation.complete(0);
            return Ok(reply);
        }
        let handle = region_handle(self.region)?;
        let path = self.description()?.path;
        let count = servicekit::memory::with_region_write(handle, 0, bytes, |out| {
            let mut copied = 0usize;
            let mut offset = r.offset as u64;
            for length in r.layout.lengths[..segment_count].iter().copied() {
                let length =
                    usize::try_from(length).map_err(|_| fail(FsError::new(Errno::EInval)))?;
                let end = copied
                    .checked_add(length)
                    .ok_or_else(|| fail(FsError::new(Errno::EInval)))?;
                let read = self
                    .service
                    .read_at(&path, offset, &mut out[copied..end])
                    .map_err(fail)?;
                copied += read;
                offset = offset
                    .checked_add(read as u64)
                    .ok_or_else(|| fail(FsError::new(Errno::EInval)))?;
                if read != length {
                    break;
                }
            }
            Ok(copied)
        })
        .map_err(|_| fail(FsError::new(Errno::EInval)))??;
        let reply = MethodReply::new(file::preadv_response {
            count: count as u64,
        });
        operation.complete(count as u64);
        Ok(reply)
    }
    fn pwritev<'s>(
        &'s mut self,
        r: file::pwritev_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::pwritev_response>, FailInvocation> {
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Write)
            .with_process_io(Rc::clone(&self.process_io), self.caller_pid);
        self.writable()?;
        let bytes = transfer_bytes(r.size)?;
        let segment_count = iov_segment_count(&r.layout, r.size)?;
        if r.offset < 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        if bytes == 0 {
            let reply = MethodReply::new(file::pwritev_response { count: 0 });
            operation.complete(0);
            return Ok(reply);
        }
        let handle = region_handle(self.region)?;
        let path = self.description()?.path;
        let generation = self.content_versions.prepare_update(&path)?;
        self.content_versions.commit_update(&path, generation);
        let count = servicekit::memory::with_region_read(handle, 0, bytes, |data| {
            let mut copied = 0usize;
            let mut offset = r.offset as u64;
            for length in r.layout.lengths[..segment_count].iter().copied() {
                let length =
                    usize::try_from(length).map_err(|_| fail(FsError::new(Errno::EInval)))?;
                let end = copied
                    .checked_add(length)
                    .ok_or_else(|| fail(FsError::new(Errno::EInval)))?;
                let written = self
                    .service
                    .write_at(&path, offset, &data[copied..end])
                    .map_err(fail)?;
                copied += written;
                offset = offset
                    .checked_add(written as u64)
                    .ok_or_else(|| fail(FsError::new(Errno::EInval)))?;
                if written != length {
                    break;
                }
            }
            Ok(copied)
        })
        .map_err(|_| fail(FsError::new(Errno::EInval)))??;
        let reply = MethodReply::new(file::pwritev_response {
            count: count as u64,
        });
        operation.complete(count as u64);
        Ok(reply)
    }
    fn readv<'s>(
        &'s mut self,
        r: file::readv_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::readv_response>, FailInvocation> {
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Read)
            .with_process_io(Rc::clone(&self.process_io), self.caller_pid);
        self.readable()?;
        let bytes = transfer_bytes(r.size)?;
        let segment_count = iov_segment_count(&r.layout, r.size)?;
        if bytes == 0 {
            let reply = MethodReply::new(file::readv_response { count: 0 });
            operation.complete(0);
            return Ok(reply);
        }
        let handle = region_handle(self.region)?;
        let description = self.description()?;
        let path = description.path;
        let offset = description.offset;
        if offset < 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        let count = servicekit::memory::with_region_write(handle, 0, bytes, |out| {
            let mut copied = 0usize;
            let mut position = offset as u64;
            for length in r.layout.lengths[..segment_count].iter().copied() {
                let length =
                    usize::try_from(length).map_err(|_| fail(FsError::new(Errno::EInval)))?;
                let end = copied
                    .checked_add(length)
                    .ok_or_else(|| fail(FsError::new(Errno::EInval)))?;
                let read = self
                    .service
                    .read_at(&path, position, &mut out[copied..end])
                    .map_err(fail)?;
                copied += read;
                position = position
                    .checked_add(read as u64)
                    .ok_or_else(|| fail(FsError::new(Errno::EInval)))?;
                if read != length {
                    break;
                }
            }
            Ok(copied)
        })
        .map_err(|_| fail(FsError::new(Errno::EInval)))??;
        let new_offset = offset
            .checked_add(count as i64)
            .ok_or_else(|| fail(FsError::new(Errno::EInval)))?;
        if !self.service.set_offset(self.state.description, new_offset) {
            return Err(fail(FsError::new(Errno::EBadf)));
        }
        let reply = MethodReply::new(file::readv_response {
            count: count as u64,
        });
        operation.complete(count as u64);
        Ok(reply)
    }
    fn writev<'s>(
        &'s mut self,
        r: file::writev_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::writev_response>, FailInvocation> {
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Write)
            .with_process_io(Rc::clone(&self.process_io), self.caller_pid);
        self.writable()?;
        let bytes = transfer_bytes(r.size)?;
        let segment_count = iov_segment_count(&r.layout, r.size)?;
        if bytes == 0 {
            let reply = MethodReply::new(file::writev_response { count: 0 });
            operation.complete(0);
            return Ok(reply);
        }
        let handle = region_handle(self.region)?;
        let description = self.description()?;
        let path = description.path;
        let generation = self.content_versions.prepare_update(&path)?;
        self.content_versions.commit_update(&path, generation);
        let offset = if description.flags & OPEN_APPEND != 0 {
            self.service.lookup(&path).map_err(fail)?.size
        } else {
            u64::try_from(description.offset).map_err(|_| fail(FsError::new(Errno::EInval)))?
        };
        let count = servicekit::memory::with_region_read(handle, 0, bytes, |data| {
            let mut copied = 0usize;
            let mut position = offset;
            for length in r.layout.lengths[..segment_count].iter().copied() {
                let length =
                    usize::try_from(length).map_err(|_| fail(FsError::new(Errno::EInval)))?;
                let end = copied
                    .checked_add(length)
                    .ok_or_else(|| fail(FsError::new(Errno::EInval)))?;
                let written = self
                    .service
                    .write_at(&path, position, &data[copied..end])
                    .map_err(fail)?;
                copied += written;
                position = position
                    .checked_add(written as u64)
                    .ok_or_else(|| fail(FsError::new(Errno::EInval)))?;
                if written != length {
                    break;
                }
            }
            Ok(copied)
        })
        .map_err(|_| fail(FsError::new(Errno::EInval)))??;
        let new_offset = offset
            .checked_add(count as u64)
            .and_then(|offset| i64::try_from(offset).ok())
            .ok_or_else(|| fail(FsError::new(Errno::EInval)))?;
        if !self.service.set_offset(self.state.description, new_offset) {
            return Err(fail(FsError::new(Errno::EBadf)));
        }
        let reply = MethodReply::new(file::writev_response {
            count: count as u64,
        });
        operation.complete(count as u64);
        Ok(reply)
    }
    fn materialize<'s>(
        &'s mut self,
        _: file::materialize_request,
    ) -> Result<MethodReply<'s, file::materialize_response>, FailInvocation> {
        // Snapshotting an executable or mapping backing is loader/page-cache
        // materialization, not a caller read against the file stream; do not
        // attribute the entire binary image to the process's wait4 I/O totals.
        let operation = FsOperationGuard::new(Rc::clone(&self.metrics), FsOperation::Read);
        self.readable()?;
        let description = self.description()?;
        let generation = self.content_versions.current(&description.path)?;
        let metadata = self.service.lookup(&description.path).map_err(fail)?;
        // This server dispatches requests serially, so no write can interleave
        // between the metadata lookup and the snapshot read.
        let mut file = self.service.open_file(&description.path).map_err(fail)?;
        let size = file.size().map_err(fail)?;
        if metadata.size != size || metadata.kind != NodeKind::File {
            return Err(fail(FsError::new(Errno::EIo)));
        }
        if size == 0 {
            return Err(fail(FsError::new(Errno::EInval)));
        }
        if size > sys::MEMORY_OBJECT_MAX_BYTES {
            return Err(fail(FsError::new(Errno::EFbig)));
        }
        let length = usize::try_from(size).map_err(|_| fail(FsError::new(Errno::EFbig)))?;
        #[cfg(target_os = "naos")]
        let object = {
            // Fill the final MemoryObject directly.  The old path held a
            // complete file snapshot, then a second MemoryObject copy, and
            // then a read-back verification buffer during every exec.
            let object = servicekit::memory::MemoryObject::new_sealable(length)
                .map_err(|_| fail(FsError::new(Errno::EIo)))?;
            let mut mapping = servicekit::memory::map_write(object.as_handle(), length)
                .map_err(|_| fail(FsError::new(Errno::EIo)))?;

            let mut offset = 0usize;
            while offset < length {
                let end = core::cmp::min(offset.saturating_add(64 * 1024), length);
                let count = file
                    .read_at(offset as u64, &mut mapping.as_mut_slice()[offset..end])
                    .map_err(fail)?;
                if count != end - offset {
                    return Err(fail(FsError::new(Errno::EIo)));
                }
                offset = end;
            }
            drop(mapping);
            let object = servicekit::memory::into_immutable_blocking(object)
                .map_err(|_| fail(FsError::new(Errno::EIo)))?;
            object
        };
        #[cfg(not(target_os = "naos"))]
        let object = {
            let mut snapshot = vec![0u8; length];
            let count = file.read_at(0, &mut snapshot).map_err(fail)?;
            if count != length {
                return Err(fail(FsError::new(Errno::EIo)));
            }
            servicekit::memory::create_and_fill_read_only(&snapshot)
                .map_err(|_| fail(FsError::new(Errno::EIo)))?
        };
        let mut resources = ResourceTransferBuilder::new();
        let slot = resources
            .push_move(object)
            .map_err(|_| fail(FsError::new(Errno::EIo)))?;
        let reply = MethodReply::with_resources(
            file::materialize_response {
                object: slot,
                length: size,
                generation,
                device: self.service.device_id(),
                inode: metadata.ino,
            },
            resources,
        );
        operation.complete(size);
        Ok(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_paths_are_relative_to_binding() {
        assert_eq!(join("/", b"etc\0", false).unwrap(), "/etc");
        assert_eq!(join("/etc", b"motd", false).unwrap(), "/etc/motd");
        assert_eq!(join("/etc", b"/absolute", false).unwrap(), "/absolute");
        assert_eq!(join("/srv", b"/absolute", true).unwrap(), "/srv/absolute");
        assert!(join("/", &[0xff], false).is_err());
    }

    #[test]
    fn vectored_layout_is_bounded_by_transfer_size() {
        let layout = file::IOVLayout {
            segment_count: 2,
            lengths: [3, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        };
        assert_eq!(iov_segment_count(&layout, 7).unwrap(), 2);
        assert!(iov_segment_count(&layout, 6).is_err());

        let too_many = file::IOVLayout {
            segment_count: 17,
            ..layout
        };
        assert!(iov_segment_count(&too_many, 7).is_err());
    }

    #[test]
    fn stat_conversion_reports_fat_node_type_and_size() {
        let value = crate::worker::NodeStat {
            ino: 7,
            size: 512,
            kind: NodeKind::File,
            accessed: (0, 0),
            modified: (0, 0),
            created: (0, 0),
        };
        let result = stat_value(value, 11);
        assert_eq!(result.device, 11);
        assert_eq!(result.inode, 7);
        assert_eq!(result.size, 512);
        assert_eq!(result.mode & 0o170000, 0o100000);
        assert_eq!(result.blocks, 1);
    }

    #[test]
    fn content_version_is_stable_until_a_mutation() {
        let mut versions = ContentVersions::new();
        let first = versions.current("/libsample.so").unwrap();
        assert_eq!(versions.current("/libsample.so").unwrap(), first);

        let update = versions.prepare_update("/libsample.so").unwrap();
        versions.commit_update("/libsample.so", update);
        let second = versions.current("/libsample.so").unwrap();
        assert_ne!(second, first);
        assert_eq!(versions.current("/libsample.so").unwrap(), second);
    }
}
