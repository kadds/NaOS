//! File/Directory protocol server over the RAM backend
//! (USERSPACE_FILESYSTEM_ADR §5.2-§5.4).
//!
//! Every client-visible endpoint is a real protocol endpoint pair created in
//! this process: the client end travels to the caller as a MOVE resource,
//! the server end stays in [`VfsServer`] and is served by a single
//! round-robin dispatch loop. Semantics mirrored from the frozen contracts:
//!
//! * every `open`/`clone_binding` yields an independent endpoint; clones of
//!   a Directory share its visible root/current pair (the Directory wire has
//!   no cursor state -- `list` offsets travel with each request, §5.2);
//! * File open descriptions share offset state across clones per §5.2;
//! * `stat_node` NOFOLLOW applies to the final component only, with the
//!   backend's global symlink budget surfacing ELOOP;
//! * `rename_at`/`link_at` consume their MOVE-disposition `new_parent` and
//!   resolve both sides before any mutation; within one vfsd instance EXDEV
//!   cannot occur, so a foreign endpoint fails EINVAL without side effects;
//! * `set_current`/`set_root` are frozen compatibility no-ops answered
//!   ENOTSUP (§5.3.4);
//! * `materialize` snapshots at admission, refuses directories (EISDIR) and
//!   files beyond NA_MEMORY_OBJECT_MAX_BYTES (EFBIG), and hands out an
//!   immutable READ|MAP|INFO MemoryObject (§5.4).

use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::Cell;
use core::mem::ManuallyDrop;

use naos_idl::directory::{self, DirectoryHandler};
use naos_idl::file::{self, FileHandler};
use naos_idl::mount_control as mc_wire;
use naos_idl::{
    CallError, DispatchOutcome, FailInvocation, Invocation, MethodReply, OwnedHandle,
    ProtocolClientEndpoint, ProtocolServerEndpoint, ReceivedResources, ResponderHandle,
    ResourceSlot, ResourceTransferBuilder,
};
use naos_file_lock::{AcquireOutcome, Grant, LockKey, LockMode, LockTable};
use naos_sys as sys;

use crate::backend::{FileKind, Metadata, NodeId, RamFs};
use crate::errno::Errno;
use crate::mount_admin::{
    MountControlCtx, NamespaceCtx, VfsCtl, binding_references_mount, ns_state_references_mount,
    run_mount_control, run_mount_ticket, run_mutation_ticket, run_namespace_binding, run_vfs_admin,
};

/// Pseudo st_dev reported for the single RAM instance (VFS ADR §6.2).
const PSEUDO_DEVICE: u64 = 1;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ProcessIoBytes {
    pub(crate) read_bytes: u64,
    pub(crate) write_bytes: u64,
}

#[derive(Default)]
pub struct ProcessIoTable {
    by_pid: BTreeMap<u64, ProcessIoBytes>,
    staged_by_pid: BTreeMap<u64, ProcessIoBytes>,
}

/// Owner-maintained metrics for the embedded root RAM filesystem. Mounted
/// external workers retain ownership of their own metrics snapshots.
#[derive(Default)]
pub(crate) struct RootMountMetrics {
    sample_sequence: Cell<u64>,
    open_ops: Cell<u64>,
    read_ops: Cell<u64>,
    read_bytes: Cell<u64>,
    write_ops: Cell<u64>,
    write_bytes: Cell<u64>,
    stat_ops: Cell<u64>,
    getdents_ops: Cell<u64>,
    errors: Cell<u64>,
}

impl RootMountMetrics {
    fn increment(counter: &Cell<u64>) {
        counter.set(counter.get().saturating_add(1));
    }

    fn add(counter: &Cell<u64>, value: u64) {
        counter.set(counter.get().saturating_add(value));
    }

    pub(crate) fn record_open(&self) {
        Self::increment(&self.open_ops);
    }

    pub(crate) fn record_read_request(&self) {
        Self::increment(&self.read_ops);
    }

    pub(crate) fn record_read_bytes(&self, bytes: usize) {
        Self::add(&self.read_bytes, bytes as u64);
    }

    pub(crate) fn record_write_request(&self) {
        Self::increment(&self.write_ops);
    }

    pub(crate) fn record_write_bytes(&self, bytes: usize) {
        Self::add(&self.write_bytes, bytes as u64);
    }

    pub(crate) fn record_stat(&self) {
        Self::increment(&self.stat_ops);
    }

    pub(crate) fn record_getdents(&self) {
        Self::increment(&self.getdents_ops);
    }

    pub(crate) fn record_error(&self) {
        Self::increment(&self.errors);
    }

    pub(crate) fn snapshot(&self, backend_generation: u64) -> mc_wire::MountMetrics {
        let sample_sequence = self.sample_sequence.get().saturating_add(1);
        self.sample_sequence.set(sample_sequence);
        let sample_time_ns = servicekit::monotonic_ticks().saturating_mul(1_000);
        mc_wire::MountMetrics {
            backend_generation,
            // The embedded RAM backend has no block backend or cache accounting.
            validity: 1 | 2 | 64 | if sample_time_ns != 0 { 128 } else { 0 },
            open_ops: self.open_ops.get(),
            read_ops: self.read_ops.get(),
            read_bytes: self.read_bytes.get(),
            write_ops: self.write_ops.get(),
            write_bytes: self.write_bytes.get(),
            stat_ops: self.stat_ops.get(),
            getdents_ops: self.getdents_ops.get(),
            cache_hits: 0,
            cache_misses: 0,
            backend_read_ops: 0,
            backend_read_bytes: 0,
            backend_read_time_ns: 0,
            backend_write_ops: 0,
            backend_write_bytes: 0,
            backend_write_time_ns: 0,
            backend_flush_ops: 0,
            backend_flush_time_ns: 0,
            errors: self.errors.get(),
            backend_errors: 0,
            sample_sequence,
            sample_time_ns,
            clock_domain: if sample_time_ns == 0 { 0 } else { 1 },
            block_size: 0,
            total_blocks: 0,
            free_blocks: 0,
            total_inodes: 0,
            free_inodes: 0,
        }
    }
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

    pub(crate) fn get(&self, pid: u64) -> ProcessIoBytes {
        let mut value = self.by_pid.get(&pid).copied().unwrap_or_default();
        if let Some(staged) = self.staged_by_pid.get(&pid) {
            value.read_bytes = value.read_bytes.saturating_add(staged.read_bytes);
            value.write_bytes = value.write_bytes.saturating_add(staged.write_bytes);
        }
        value
    }

    pub(crate) fn take(&mut self, pid: u64) -> ProcessIoBytes {
        let newly_recorded = self.by_pid.remove(&pid).unwrap_or_default();
        let staged = self.staged_by_pid.entry(pid).or_default();
        staged.read_bytes = staged.read_bytes.saturating_add(newly_recorded.read_bytes);
        staged.write_bytes = staged
            .write_bytes
            .saturating_add(newly_recorded.write_bytes);
        *staged
    }

    pub(crate) fn archive(&mut self, pid: u64, value: ProcessIoBytes) {
        if pid == 0 {
            return;
        }
        let entry = self
            .staged_by_pid
            .entry(pid)
            .or_insert_with(|| self.by_pid.remove(&pid).unwrap_or_default());
        entry.read_bytes = entry.read_bytes.saturating_add(value.read_bytes);
        entry.write_bytes = entry.write_bytes.saturating_add(value.write_bytes);
    }

    pub(crate) fn entries_after(&self, after_pid: u64, limit: usize) -> Vec<(u64, ProcessIoBytes)> {
        let mut pids = Vec::with_capacity(self.by_pid.len() + self.staged_by_pid.len());
        pids.extend(self.by_pid.keys().copied());
        pids.extend(self.staged_by_pid.keys().copied());
        pids.sort_unstable();
        pids.dedup();
        pids.into_iter()
            .filter(|pid| *pid != 0 && *pid > after_pid)
            .take(limit)
            .map(|pid| (pid, self.get(pid)))
            .collect()
    }

    pub(crate) fn finish(&mut self, pid: u64) {
        self.staged_by_pid.remove(&pid);
    }
}

// Wire flag vocabulary shared with the Phase-3 kernel adapter / mlibc.
mod walk_flags {
    pub const CREATE: u64 = 1;
    /// `not_resolve_symbolic_link`: keep the final component un-followed.
    pub const NOFOLLOW_FINAL: u64 = 8;
    pub const DIRECTORY: u64 = 16;
    pub const FILE: u64 = 32;
    pub const TRUNC: u64 = 256;
    /// Reject absolute paths and `..` traversal escaping the base directory.
    pub const RESOLVE_BENEATH: u64 = 1 << 16;
    /// Reject any symlink encountered during path resolution (`ELOOP`).
    pub const RESOLVE_NO_SYMLINKS: u64 = 1 << 17;
}

mod open_mode {
    pub const READ: u64 = 1;
    pub const WRITE: u64 = 2;
    pub const EXEC: u64 = 4;
    pub const APPEND: u64 = 8;
    pub const EXCL: u64 = 128;
}

/// Populate `cred.groups` from `/etc/passwd` and `/etc/group` text contents.
pub(crate) fn populate_supplementary_groups_from_files(
    cred: &mut naos_dac::Credentials,
    passwd: &str,
    group: &str,
) {
    let mut username: Option<&str> = None;
    for line in passwd.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split(':');
        let Some(name) = fields.next() else {
            continue;
        };
        let _pw = fields.next();
        let Some(uid_str) = fields.next() else {
            continue;
        };
        if let Ok(uid) = uid_str.parse::<u32>() {
            if uid == cred.euid {
                username = Some(name);
                break;
            }
        }
    }
    let Some(user) = username else {
        return;
    };
    for line in group.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut fields = line.split(':');
        let _gname = fields.next();
        let _gpw = fields.next();
        let Some(gid_str) = fields.next() else {
            continue;
        };
        let Some(members) = fields.next() else {
            continue;
        };
        let Ok(gid) = gid_str.parse::<u32>() else {
            continue;
        };
        if members.split(',').any(|m| m.trim() == user) {
            if cred.group_count < naos_dac::MAX_GROUPS
                && !cred.groups[..cred.group_count].contains(&gid)
            {
                cred.groups[cred.group_count] = gid;
                cred.group_count += 1;
            }
        }
    }
}

fn build_caller_credentials(
    root_fs: &RamFs,
    ruid: u32,
    euid: u32,
    rgid: u32,
    egid: u32,
) -> naos_dac::Credentials {
    let mut cred = naos_dac::Credentials::from_ids(ruid, euid, rgid, egid);
    if euid == 0 {
        return cred;
    }
    let root = root_fs.root();
    let Ok(passwd_node) = root_fs.lookup_scoped(root, root, b"/etc/passwd", true) else {
        return cred;
    };
    let Ok(group_node) = root_fs.lookup_scoped(root, root, b"/etc/group", true) else {
        return cred;
    };
    let (Some(passwd_bytes), Some(group_bytes)) = (
        root_fs.read_node_bytes(passwd_node),
        root_fs.read_node_bytes(group_node),
    ) else {
        return cred;
    };
    if let (Ok(passwd_str), Ok(group_str)) = (
        core::str::from_utf8(passwd_bytes),
        core::str::from_utf8(group_bytes),
    ) {
        populate_supplementary_groups_from_files(&mut cred, passwd_str, group_str);
    }
    cred
}

fn path_escapes_beneath(path: &[u8]) -> bool {
    if path.starts_with(b"/") {
        return true;
    }
    let mut depth: i32 = 0;
    for comp in path.split(|&b| b == b'/') {
        if comp.is_empty() || comp == b"." {
            continue;
        }
        if comp == b".." {
            depth -= 1;
            if depth < 0 {
                return true;
            }
        } else {
            depth += 1;
        }
    }
    false
}

/// `NA_DIRECTORY_OPEN_FLAG_CHROOT` (abi.h): the opened directory becomes the
/// new endpoint's visible root.
const OPEN_FLAG_CHROOT: u64 = 1 << 63;

/// `NA_DIRECTORY_LOOKUP_FLAG_NOFOLLOW` for stat_node (abi.h).
const LOOKUP_NOFOLLOW: u64 = 1;

/// `fs::create_flags::directory` for create/remove.
const CREATE_FLAG_DIRECTORY: u64 = 1;

/// POSIX st_mode type bits.
const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;
const S_IFLNK: u32 = 0o120000;

fn fail(errno: Errno) -> FailInvocation {
    FailInvocation::domain(-(errno.to_i32() as i64))
}

/// Bytes to move through a request's bulk region: the caller must grant a
/// window at least as large as the requested size, and the size must fit a
/// host-side length before any mapping is attempted.
fn bulk_transfer_bytes(size: u64) -> Result<usize, FailInvocation> {
    usize::try_from(size).map_err(|_| fail(Errno::EInval))
}

/// Region handle for a request the generated dispatcher already validated
/// (slot 0 binding/scope/rights/disposition); `None` means the request
/// arrived without its mandatory bulk reference.
fn region_handle(region: Option<sys::Handle>) -> Result<sys::Handle, FailInvocation> {
    region.ok_or_else(|| fail(Errno::EInval))
}

fn strip_nul(path: &[u8]) -> &[u8] {
    let mut end = path.len();
    while end > 0 && path[end - 1] == 0 {
        end -= 1;
    }
    &path[..end]
}

fn directory_stat(meta: Metadata) -> directory::Stat {
    let mode_bits = match meta.kind {
        FileKind::Regular => S_IFREG,
        FileKind::Directory => S_IFDIR,
        FileKind::Symlink => S_IFLNK,
    };
    // Single-user system (uid/gid 0); permissions are rwxr-xr-x.
    directory::Stat {
        device: PSEUDO_DEVICE,
        inode: meta.node_id,
        links: meta.nlink,
        mode: mode_bits | meta.permissions,
        uid: 0,
        gid: 0,
        padding: 0,
        device_id: 0,
        size: meta.size as i64,
        block_size: 4096,
        blocks: ((meta.size + 511) / 512) as i64,
        access_seconds: meta.accessed.0,
        access_nanoseconds: meta.accessed.1,
        modify_seconds: meta.modified.0,
        modify_nanoseconds: meta.modified.1,
        change_seconds: meta.changed.0,
        change_nanoseconds: meta.changed.1,
        unused0: 0,
        unused1: 0,
        unused2: 0,
    }
}

fn file_stat(meta: Metadata) -> file::Stat {
    let value = directory_stat(meta);
    file::Stat {
        device: value.device,
        inode: value.inode,
        links: value.links,
        mode: value.mode,
        uid: value.uid,
        gid: value.gid,
        padding: value.padding,
        device_id: value.device_id,
        size: value.size,
        block_size: value.block_size,
        blocks: value.blocks,
        access_seconds: value.access_seconds,
        access_nanoseconds: value.access_nanoseconds,
        modify_seconds: value.modify_seconds,
        modify_nanoseconds: value.modify_nanoseconds,
        change_seconds: value.change_seconds,
        change_nanoseconds: value.change_nanoseconds,
        unused0: value.unused0,
        unused1: value.unused1,
        unused2: value.unused2,
    }
}

/// Namespace path scope carried by a vfsd-managed `Directory` endpoint
/// pointing inside an external mount, keeping `..`, cross-mount traversal, and
/// chroot confinement inside vfsd.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ExternalDirectoryScope {
    pub(crate) root_path: Vec<u8>,
    pub(crate) current_path: Vec<u8>,
}

/// What a live server endpoint is bound to.
#[derive(Clone, Copy, Debug)]
pub enum Binding {
    /// A Directory endpoint: owning backend mount plus visible-root/current
    /// nodes. The root RAM instance is [`crate::mount::ROOT_MOUNT_ID`].
    Directory {
        mount: u64,
        root: NodeId,
        current: NodeId,
    },
    /// A vfsd-managed Directory endpoint pointing inside an external mount.
    ExternalDirectory {
        mount: u64,
        root: NodeId,
        current: NodeId,
        scope_id: u64,
    },
    /// A File endpoint over one open description; `mode` keeps the open-mode
    /// bits so read/write enforcement survives clones.
    File { mount: u64, fd: u64, mode: u64 },
    /// The `Vfs` admin control-plane endpoint (scope 16).
    VfsAdmin,
    /// One pending/published MountTicket (scope 19).
    MountTicket { ticket: u64 },
    /// One open mutation reservation lease (scope 22).
    MutationTicket { ticket: u64 },
    /// A private NamespaceBinding routing context (scope 18, §6.3 r6).
    NamespaceBinding(NsBindingState),
    /// A worker-side MountControl endpoint retained for the embedded fallback
    /// and host tests. External workers receive the server half directly;
    /// vfsd keeps the client authority in `mount_controls`.
    MountControl { ticket: u64 },
}

/// Routing context carried by every NamespaceBinding endpoint
/// (`{namespace_instance, visible_root_node, current_node, mount_stack}` of
/// §6.3; `namespace_instance` is validated at mint time, not per request).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NsBindingState {
    pub visible_root_mount: u64,
    pub visible_root: NodeId,
    pub current_mount: u64,
    pub current: NodeId,
    /// Depth of namespace mounts entered through this binding chain.
    pub mount_stack: u32,
}

pub(crate) struct Entry {
    pub(crate) endpoint: ProtocolServerEndpoint,
    pub(crate) binding: Binding,
}

#[derive(Clone, Copy)]
enum PairOperation {
    Rename,
    Link,
}

/// Registrations produced inside a handler while the serve loop holds the
/// entry borrow; joined after the request completes. The trailing value is
/// the raw handle and stable capability identity of the minted client end,
/// remembered so `rename_at` / `link_at` can resolve a transferred
/// `new_parent` after the kernel renumbers its handle.
pub(crate) type PendingRegistration = (ProtocolServerEndpoint, Binding, Option<(sys::Handle, u64)>);

/// The whole vfsd serving state: RAM backend plus the endpoint table.
struct PendingLock {
    session: u64,
    responder: ResponderHandle,
}

pub struct VfsServer {
    fs: RamFs,
    locks: LockTable,
    pending_lock_grants: Vec<Grant>,
    pending_flocks: BTreeMap<u64, PendingLock>,
    file_regions: BTreeMap<sys::Handle, servicekit::session_region::RegisteredRegionTable>,
    entries: BTreeMap<sys::Handle, Entry>,
    /// Directory client ends this server minted, keyed by stable capability
    /// identity and mapped to their `(root, current)` scope. The identity is
    /// preserved when the kernel MOVE-transfers and renumbers the handle.
    clients: BTreeMap<u64, (u64, NodeId, NodeId)>,
    /// Server-end to client-end association for endpoints minted by vfsd.
    /// It lets peer-close remove the corresponding client registry entry;
    /// the kernel may renumber a moved capability, so the association cannot
    /// be reconstructed from the server handle later.
    client_by_server: BTreeMap<sys::Handle, u64>,
    /// External-mount Directory scopes keyed by `scope_id`.
    external_directories: BTreeMap<u64, ExternalDirectoryScope>,
    /// Client capability object_id -> ExternalDirectoryScope for `rename_at`.
    external_clients: BTreeMap<u64, ExternalDirectoryScope>,
    next_external_directory_id: u64,
    pending: Vec<PendingRegistration>,
    /// Mount topology, shared reservation table and ticket machines.
    topology: crate::mount::Topology,
    /// Backend instances of committed child mounts keyed by mount id.
    backends: BTreeMap<u64, RamFs>,
    /// Backends created by prepare_mount whose worker has not committed yet.
    pending_backends: BTreeMap<u64, RamFs>,
    /// NamespaceBinding client ends this server minted, for MountControl.
    /// bind_node to translate a moved-in binding back to its routing state.
    binding_clients: BTreeMap<u64, NsBindingState>,
    /// Per-mount anchor caches (`root_anchor`, `parent_anchor`). These are
    /// vfsd-private and never count toward busy refs (§6.2 r7 ④).
    root_anchors: BTreeMap<u64, OwnedHandle>,
    parent_anchors: BTreeMap<u64, OwnedHandle>,
    /// Client halves of worker MountControl pairs. The server half is moved
    /// to the filesystem worker; vfsd retains this control authority for
    /// lifecycle RPCs after the worker commits.
    mount_controls: BTreeMap<u64, OwnedHandle>,
    /// I/O bytes for File endpoints owned by vfsd's embedded RAM backend.
    process_io: ProcessIoTable,
    /// Metrics for operations handled by the embedded root RAM backend.
    root_metrics: RootMountMetrics,
    /// Production vfsd uses independently spawned workers; host tests keep
    /// the embedded RAM backend enabled to exercise namespace semantics.
    external_workers: bool,
    /// Tokio registrations for all current endpoint and listener handles.
    /// This is refreshed only when the handle set changes.
    readiness: servicekit::ReadinessSet,
}

impl VfsServer {
    pub fn new(fs: RamFs) -> Self {
        Self {
            fs,
            locks: LockTable::new(),
            pending_lock_grants: Vec::new(),
            pending_flocks: BTreeMap::new(),
            file_regions: BTreeMap::new(),
            entries: BTreeMap::new(),
            clients: BTreeMap::new(),
            client_by_server: BTreeMap::new(),
            external_directories: BTreeMap::new(),
            external_clients: BTreeMap::new(),
            next_external_directory_id: 1,
            pending: Vec::new(),
            topology: crate::mount::Topology::new(0),
            backends: BTreeMap::new(),
            pending_backends: BTreeMap::new(),
            binding_clients: BTreeMap::new(),
            root_anchors: BTreeMap::new(),
            parent_anchors: BTreeMap::new(),
            mount_controls: BTreeMap::new(),
            process_io: ProcessIoTable::default(),
            root_metrics: RootMountMetrics::default(),
            external_workers: false,
            readiness: servicekit::ReadinessSet::new(),
        }
    }

    /// Construct the production server mode in which committed mounts are
    /// owned by external filesystem workers rather than a vfsd placeholder.
    pub fn new_external(fs: RamFs) -> Self {
        let mut server = Self::new(fs);
        server.external_workers = true;
        server
    }

    pub fn backend_mut(&mut self) -> &mut RamFs {
        &mut self.fs
    }

    pub fn backend(&self) -> &RamFs {
        &self.fs
    }

    pub fn endpoint_count(&self) -> usize {
        self.entries.len()
    }

    /// The root route becomes usable only after an external worker has
    /// committed a child mount and the post-commit bind_node handshake has
    /// installed its anchor.  Keeping this gate in vfsd prevents a Directory
    /// listener from exposing the placeholder root to init.
    pub fn root_route_ready(&self) -> bool {
        let mount = crate::mount::ROOT_MOUNT_ID;
        let root = node_key(&self.topology, mount, self.fs.root());
        self.topology
            .child_at(mount, root)
            .is_some_and(|child| self.root_anchors.contains_key(&child))
    }

    /// Register a Directory server endpoint rooted at `(root, current)` and
    /// return the client end for hand-out (bootstrap roots, listener
    /// accepts).
    pub fn new_directory_binding(
        &mut self,
        root: NodeId,
        current: NodeId,
    ) -> Result<OwnedHandle, sys::Status> {
        let (client, server) =
            directory::create_endpoints(None).map_err(|_| sys::STATUS_RESOURCE_EXHAUSTED)?;
        let client_id =
            naos_idl::object_id(client.get()).map_err(|_| sys::STATUS_RESOURCE_EXHAUSTED)?;
        let client_raw = client.into_raw();
        let server_raw = server.get();
        let handle = unsafe { OwnedHandle::from_raw(client_raw) };
        self.insert(
            server,
            Binding::Directory {
                mount: crate::mount::ROOT_MOUNT_ID,
                root,
                current,
            },
        );
        self.clients
            .insert(client_id, (crate::mount::ROOT_MOUNT_ID, root, current));
        self.client_by_server.insert(server_raw, client_id);
        Ok(handle)
    }

    fn insert(&mut self, endpoint: ProtocolServerEndpoint, binding: Binding) {
        self.entries
            .insert(endpoint.get(), Entry { endpoint, binding });
    }

    /// Drain accepted protocol server ends from the ServiceDirectory listen
    /// channel; each message carries one fresh Directory server endpoint.
    fn accept_connections(&mut self, listener: sys::Handle, admin: bool) {
        loop {
            let mut resources = [sys::HANDLE_INVALID; naos_idl::MAX_RESOURCES];
            let mut frame = sys::ChannelReceiveFrame {
                struct_size: core::mem::size_of::<sys::ChannelReceiveFrame>() as u32,
                bytes: 0,
                byte_capacity: 0,
                resources: resources.as_mut_ptr() as u64,
                resource_capacity: naos_idl::MAX_RESOURCES as u64,
                ..sys::ChannelReceiveFrame::default()
            };
            let status = unsafe { sys::_na_channel_receive(listener, &mut frame) };
            if status != sys::STATUS_OK || frame.actual_resources == 0 {
                return;
            }
            for index in 0..frame.actual_resources.min(naos_idl::MAX_RESOURCES as u64) as usize {
                let raw = resources[index];
                resources[index] = sys::HANDLE_INVALID;
                if raw == sys::HANDLE_INVALID {
                    continue;
                }
                // SAFETY: freshly received handle, uniquely owned here.
                let endpoint = unsafe { ProtocolServerEndpoint::from_raw(raw) };
                if admin {
                    self.insert(endpoint, Binding::VfsAdmin);
                } else {
                    let root = self.fs.root();
                    self.insert(
                        endpoint,
                        Binding::Directory {
                            mount: crate::mount::ROOT_MOUNT_ID,
                            root,
                            current: root,
                        },
                    );
                }
            }
        }
    }

    /// Serve one readable endpoint until it would block or die.
    fn service_endpoint(&mut self, handle: sys::Handle, wire: &mut [u8], reply_wire: &mut [u8]) {
        loop {
            let Some(entry) = self.entries.get(&handle) else {
                return;
            };
            let binding = entry.binding;
            // Split the struct so handlers can use the backend while the
            // loop reads the entry table.
            let VfsServer {
                fs,
                locks,
                pending_lock_grants,
                pending_flocks,
                file_regions,
                entries,
                clients,
                client_by_server,
                external_directories,
                external_clients,
                next_external_directory_id,
                pending,
                topology,
                backends,
                pending_backends,
                binding_clients,
                root_anchors,
                mount_controls,
                process_io,
                root_metrics,
                external_workers,
                readiness: _,
                parent_anchors: _,
            } = self;

            let incoming = {
                let endpoint = &entries.get(&handle).expect("checked above").endpoint;
                match naos_idl::receive_request(endpoint, wire) {
                    Ok(incoming) => incoming,
                    // Idle: keep the endpoint registered for later wakeups.
                    Err(naos_idl::CallError::Status(status))
                        if status == sys::STATUS_WOULD_BLOCK =>
                    {
                        return;
                    }
                    // Peer death or protocol garbage: drop the endpoint.
                    Err(_) => {
                        retire_endpoint(
                            handle,
                            entries,
                            clients,
                            client_by_server,
                            external_directories,
                            external_clients,
                            binding_clients,
                            topology,
                            pending_backends,
                            mount_controls,
                            locks,
                            pending_lock_grants,
                            pending_flocks,
                        );
                        return;
                    }
                }
            };

            // A migrated bulk method names its region as resource slot 0.
            // The generated `validate_<method>_request_received_resources`
            // already checked binding, scope, rights and disposition before
            // the handler runs; only the raw handle has to reach the context.
            let region = ResourceSlot::new(0)
                .and_then(|slot| incoming.resources.get(slot))
                .map(OwnedHandle::get);

            let outcome = match binding {
                Binding::Directory {
                    mount,
                    root,
                    current,
                }
                | Binding::ExternalDirectory {
                    mount,
                    root,
                    current,
                    ..
                } => {
                    let external_scope = match binding {
                        Binding::ExternalDirectory { scope_id, .. } => {
                            external_directories.get(&scope_id).cloned()
                        }
                        _ => None,
                    };
                    let caller_cred = build_caller_credentials(
                        fs,
                        incoming.caller_ruid,
                        incoming.caller_euid,
                        incoming.caller_rgid,
                        incoming.caller_egid,
                    );
                    let (backend, sub_backends) = match mount {
                        crate::mount::ROOT_MOUNT_ID => (fs, Some(backends)),
                        m => (
                            backends
                                .get_mut(&m)
                                .expect("backend alive while endpoints live"),
                            None,
                        ),
                    };
                    let mut handler = DirectoryContext {
                        fs: backend,
                        backends: sub_backends,
                        topology,
                        root_anchors,
                        pending,
                        entries,
                        clients: &*clients,
                        external_directories,
                        external_clients: &*external_clients,
                        next_external_directory_id,
                        external_scope,
                        mount,
                        root,
                        current,
                        root_metrics: if mount == crate::mount::ROOT_MOUNT_ID {
                            Some(root_metrics)
                        } else {
                            None
                        },
                        error_metrics_enabled: Cell::new(true),
                        region,
                        caller_cred,
                        scope_flags: 0,
                        scratch: Vec::new(),
                    };
                    directory::dispatch(&mut handler, incoming, reply_wire)
                }
                Binding::File { mount, fd, mode } => {
                    let caller_cred = build_caller_credentials(
                        fs,
                        incoming.caller_ruid,
                        incoming.caller_euid,
                        incoming.caller_rgid,
                        incoming.caller_egid,
                    );
                    let backend = match mount {
                        crate::mount::ROOT_MOUNT_ID => fs,
                        m => backends
                            .get_mut(&m)
                            .expect("backend alive while endpoints live"),
                    };
                    if incoming.method_id == file::METHOD_FLOCK {
                        handle_file_flock(
                            incoming,
                            mount,
                            fd,
                            backend,
                            locks,
                            pending_lock_grants,
                            pending_flocks,
                        );
                        Ok(DispatchOutcome::Completed)
                    } else {
                        let regions = file_regions.entry(handle).or_default();
                        let mut handler = FileContext {
                            fs: backend,
                            mount,
                            fd,
                            mode,
                            locks,
                            pending_lock_grants,
                            regions,
                            region,
                            caller_pid: incoming.caller_pid,
                            caller_cred,
                            process_io,
                            root_metrics: if mount == crate::mount::ROOT_MOUNT_ID {
                                Some(root_metrics)
                            } else {
                                None
                            },
                        };
                        file::dispatch(&mut handler, incoming, reply_wire)
                    }
                }
                Binding::VfsAdmin => run_vfs_admin(
                    VfsCtl {
                        root_fs: fs,
                        backends,
                        pending_backends,
                        topology,
                        entries,
                        clients,
                        binding_clients,
                        root_anchors,
                        mount_controls,
                        process_io,
                        root_metrics: Some(root_metrics),
                        external_workers: *external_workers,
                        pending,
                        reply_wire,
                    },
                    incoming,
                ),
                Binding::MountTicket { ticket } => run_mount_ticket(
                    fs,
                    topology,
                    pending_backends,
                    backends,
                    mount_controls,
                    pending,
                    root_anchors,
                    *external_workers,
                    ticket,
                    incoming,
                ),
                Binding::MutationTicket { ticket } => {
                    run_mutation_ticket(topology, ticket, incoming)
                }
                Binding::NamespaceBinding(state) => run_namespace_binding(
                    NamespaceCtx {
                        root_fs: fs,
                        backends,
                        topology,
                        pending,
                        state,
                        mint_directory: crate::mount_admin::real_directory_pair,
                        mint_ns_binding: crate::mount_admin::real_namespace_binding_pair,
                        mint_mutation_ticket: crate::mount_admin::real_mutation_ticket_pair,
                    },
                    incoming,
                    reply_wire,
                ),
                Binding::MountControl { ticket } => run_mount_control(
                    MountControlCtx {
                        root_fs: fs,
                        backends,
                        topology,
                        pending,
                        entries,
                        binding_clients,
                        process_io,
                        ticket,
                        mint_directory: crate::mount_admin::real_directory_pair,
                    },
                    incoming,
                    reply_wire,
                ),
            };

            // Handler-produced endpoints join the table after dispatch.
            for (server, registration, client) in core::mem::take(pending) {
                if let Some((_, object_id)) = client.as_ref() {
                    match &registration {
                        Binding::Directory {
                            mount,
                            root,
                            current,
                        } => {
                            clients.insert(*object_id, (*mount, *root, *current));
                        }
                        Binding::ExternalDirectory {
                            mount,
                            root,
                            current,
                            scope_id,
                        } => {
                            clients.insert(*object_id, (*mount, *root, *current));
                            if let Some(scope) = external_directories.get(scope_id).cloned() {
                                external_clients.insert(*object_id, scope);
                            }
                        }
                        Binding::NamespaceBinding(state) => {
                            binding_clients.insert(*object_id, *state);
                        }
                        _ => {}
                    }
                }
                let server_raw = server.get();
                insert_entry(entries, server, registration);
                if let Some((_, object_id)) = client {
                    client_by_server.insert(server_raw, object_id);
                }
            }

            match outcome {
                Ok(DispatchOutcome::Completed) | Ok(DispatchOutcome::Accepted) => {}
                // Unsupported method / protocol violation: close like the
                // C++ dispatcher does.
                Ok(DispatchOutcome::Rejected) | Err(_) => {
                    retire_endpoint(
                        handle,
                        entries,
                        clients,
                        client_by_server,
                        external_directories,
                        external_clients,
                        binding_clients,
                        topology,
                        pending_backends,
                        mount_controls,
                        locks,
                        pending_lock_grants,
                        pending_flocks,
                    );
                    return;
                }
            }
        }
    }

    /// One round-robin pass: wait for activity on any served endpoint (and
    /// the optional connection listener), then serve what became ready.
    pub fn serve_once(
        &mut self,
        listener: Option<sys::Handle>,
        wire: &mut [u8],
        reply_wire: &mut [u8],
    ) -> Result<(), sys::Status> {
        if let Some(listener) = listener {
            let listeners = [(listener, false)];
            self.serve_once_with_listeners(&listeners, wire, reply_wire)
        } else {
            self.serve_once_with_listeners(&[], wire, reply_wire)
        }
    }

    /// One round-robin pass over multiple persistent service listeners.
    /// `admin` marks listeners whose accepted endpoints carry the Vfs admin
    /// binding; all other listeners produce root Directory bindings.
    pub fn serve_once_with_listeners(
        &mut self,
        listeners: &[(sys::Handle, bool)],
        wire: &mut [u8],
        reply_wire: &mut [u8],
    ) -> Result<(), sys::Status> {
        let mut handles: Vec<sys::Handle> = self.entries.keys().copied().collect();
        handles.extend(listeners.iter().map(|(listener, _)| *listener));
        // Worker-side MountControl client halves are not protocol servers in
        // vfsd, but their peer-close signal is the crash/lifecycle boundary
        // for a mounted worker and must participate in the same wait pass.
        handles.extend(self.mount_controls.values().map(OwnedHandle::get));
        if handles.is_empty() {
            // Nothing to serve yet; report so callers can retry later.
            return Err(sys::STATUS_WOULD_BLOCK);
        }
        // Wake periodically even when no endpoint is active so PREPARED
        // mount/mutation reservations are expired by the service itself.
        let observed =
            match servicekit::wait_ready(&handles, Some(crate::mount::TICKET_TIMEOUT_TICKS)) {
                Ok(event) => {
                    let mut signals = 0;
                    if event.readable {
                        signals |= sys::SIGNAL_READABLE;
                    }
                    if event.writable {
                        signals |= sys::SIGNAL_WRITABLE;
                    }
                    if event.read_closed || event.write_closed {
                        signals |= sys::SIGNAL_PEER_CLOSED;
                    }
                    if event.error {
                        signals |= sys::SIGNAL_OBJECT_REVOKED;
                    }
                    vec![(handles[event.index], signals)]
                }
                Err(sys::STATUS_WAIT_TIMED_OUT) | Err(sys::STATUS_WOULD_BLOCK) => Vec::new(),
                Err(status) => return Err(status),
            };

        self.serve_observed(listeners, observed, wire, reply_wire)
    }

    /// Tokio/Mio variant of [`Self::serve_once`]. Capability registrations are
    /// attached to servicekit's platform reactor and the endpoint state
    /// machine is kept in this crate; only readiness delivery crosses the
    /// runtime boundary.
    pub async fn serve_once_async(
        &mut self,
        listener: Option<sys::Handle>,
        wire: &mut [u8],
        reply_wire: &mut [u8],
    ) -> Result<(), sys::Status> {
        if let Some(listener) = listener {
            let listeners = [(listener, false)];
            self.serve_once_async_with_listeners(&listeners, wire, reply_wire)
                .await
        } else {
            self.serve_once_async_with_listeners(&[], wire, reply_wire)
                .await
        }
    }

    /// Async variant of [`Self::serve_once_with_listeners`].
    pub async fn serve_once_async_with_listeners(
        &mut self,
        listeners: &[(sys::Handle, bool)],
        wire: &mut [u8],
        reply_wire: &mut [u8],
    ) -> Result<(), sys::Status> {
        let mut handles: Vec<sys::Handle> = self.entries.keys().copied().collect();
        for (listener, _) in listeners {
            handles.push(*listener);
        }
        handles.extend(self.mount_controls.values().map(OwnedHandle::get));
        if handles.is_empty() {
            return Err(sys::STATUS_WOULD_BLOCK);
        }

        self.readiness.refresh(&handles)?;
        let (ready_index, observed) = match self
            .readiness
            .wait(Some(crate::mount::TICKET_TIMEOUT_TICKS))
            .await
        {
            Ok(event) => {
                let index = event.index;
                let mut signals = 0;
                if event.readable {
                    signals |= sys::SIGNAL_READABLE;
                }
                if event.writable {
                    signals |= sys::SIGNAL_WRITABLE;
                }
                if event.read_closed || event.write_closed {
                    signals |= sys::SIGNAL_PEER_CLOSED;
                }
                if event.error {
                    signals |= sys::SIGNAL_OBJECT_REVOKED;
                }
                (Some(index), vec![(handles[index], signals)])
            }
            Err(sys::STATUS_WAIT_TIMED_OUT) => (None, Vec::new()),
            Err(status) => return Err(status),
        };
        self.topology.poll_expiry(servicekit::monotonic_ticks());
        let result = self.serve_observed(listeners, observed, wire, reply_wire);
        if let Some(index) = ready_index {
            self.readiness.clear(index);
        }
        result
    }

    fn serve_observed(
        &mut self,
        listeners: &[(sys::Handle, bool)],
        observed: Vec<(sys::Handle, u64)>,
        wire: &mut [u8],
        reply_wire: &mut [u8],
    ) -> Result<(), sys::Status> {
        self.topology.poll_expiry(servicekit::monotonic_ticks());

        // New connections first so fresh endpoints can be served below.
        for (listener, admin) in listeners {
            for (handle, signals) in &observed {
                if *handle == *listener && signals & sys::SIGNAL_READABLE != 0 {
                    self.accept_connections(*listener, *admin);
                }
            }
        }

        // Dead peers release their endpoints before serving.
        for (handle, signals) in &observed {
            if listeners.iter().any(|(listener, _)| *listener == *handle)
                || *handle == sys::HANDLE_INVALID
            {
                continue;
            }
            if signals & (sys::SIGNAL_PEER_CLOSED | sys::SIGNAL_OBJECT_REVOKED) != 0 {
                retire_endpoint(
                    *handle,
                    &mut self.entries,
                    &mut self.clients,
                    &mut self.client_by_server,
                    &mut self.external_directories,
                    &mut self.external_clients,
                    &mut self.binding_clients,
                    &mut self.topology,
                    &mut self.pending_backends,
                    &mut self.mount_controls,
                    &mut self.locks,
                    &mut self.pending_lock_grants,
                    &mut self.pending_flocks,
                );
            }
        }

        // A worker crash closes the MountControl peer. Drop the stale client
        // authority and expire its pending topology reservations before
        // accepting any later mount-manager request.
        let closed_controls: Vec<u64> = observed
            .iter()
            .filter_map(|(handle, signals)| {
                if signals & (sys::SIGNAL_PEER_CLOSED | sys::SIGNAL_OBJECT_REVOKED) == 0 {
                    return None;
                }
                self.mount_controls
                    .iter()
                    .find_map(|(ticket, endpoint)| (endpoint.get() == *handle).then_some(*ticket))
            })
            .collect();
        for ticket in closed_controls {
            self.mount_controls.remove(&ticket);
            let failed_mount = crate::mount_admin::peer_closed_control(
                ticket,
                &mut self.topology,
                &mut self.pending_backends,
            );
            for mount in failed_mount {
                self.root_anchors.remove(&mount);
                self.backends.remove(&mount);
                if let Some(child_ticket) =
                    crate::mount_admin::control_mount_ticket_for_mount(mount)
                {
                    self.mount_controls.remove(&child_ticket);
                }
                crate::mount_admin::unlink_control_mount(mount);
                self.entries
                    .retain(|_, entry| !binding_references_mount(&entry.binding, mount));
                self.clients.retain(|_, (owner, _, _)| *owner != mount);
                self.binding_clients
                    .retain(|_, state| !ns_state_references_mount(*state, mount));
            }
        }

        for (handle, signals) in &observed {
            if listeners.iter().any(|(listener, _)| *listener == *handle)
                || *handle == sys::HANDLE_INVALID
            {
                continue;
            }
            if signals & sys::SIGNAL_READABLE != 0 {
                self.service_endpoint(*handle, wire, reply_wire);
            }
        }
        Ok(())
    }
}

/// Release ticket reservations when a server endpoint's peer closes.  This
/// runs before any subsequent readable request is serviced, so a worker that
/// disappears cannot leave a mount reservation or pending backend stranded.
fn cleanup_peer_binding(
    binding: Binding,
    topology: &mut crate::mount::Topology,
    pending_backends: &mut BTreeMap<u64, RamFs>,
) {
    cleanup_peer_binding_with_controls(binding, topology, pending_backends, None);
}

/// Variant used by the live serve loop.  A MountTicket peer close must drop
/// both sides of the prepared worker control pair; otherwise a worker that
/// lost its ticket can retain a stale control capability until process exit.
fn cleanup_peer_binding_with_controls(
    binding: Binding,
    topology: &mut crate::mount::Topology,
    pending_backends: &mut BTreeMap<u64, RamFs>,
    mut mount_controls: Option<&mut BTreeMap<u64, OwnedHandle>>,
) {
    match binding {
        Binding::MountTicket { ticket } => {
            let expired = topology.expire_mount_ticket(ticket);
            if expired {
                pending_backends.remove(&ticket);
                if let Some(controls) = mount_controls.as_deref_mut() {
                    controls.remove(&ticket);
                }
            }
        }
        Binding::MutationTicket { ticket } => {
            topology.expire_mutation_ticket(ticket);
        }
        Binding::MountControl { ticket } => {
            crate::mount_admin::peer_closed_control(ticket, topology, pending_backends);
        }
        // A NamespaceBinding is an application routing capability, not the
        // worker control channel.  Closing one endpoint must only remove its
        // own registry association; unrelated PREPARED mount tickets remain
        // valid until their ticket/control peer closes or they expire.
        Binding::NamespaceBinding(_) => {}
        _ => {}
    }
}

fn insert_entry(
    entries: &mut BTreeMap<sys::Handle, Entry>,
    endpoint: ProtocolServerEndpoint,
    binding: Binding,
) {
    entries.insert(endpoint.get(), Entry { endpoint, binding });
}

/// Retire one endpoint and release everything its binding owned.
///
/// Every fault path funnels here -- an unreadable frame, a protocol violation,
/// a dispatch error, a closed peer -- so "what a fault costs" is decided once
/// and identically: that endpoint, its client authority, and any reservation or
/// control pair its binding held go away, and the service keeps serving every
/// other peer.  Getting this wrong in one of the paths is how a single bad peer
/// would strand a mount reservation or take the whole service down, so the
/// sequence lives here rather than being repeated at each call site.
///
/// Takes the field references rather than `&mut self` because the request loop
/// needs them split while it reads the entry table.
fn retire_endpoint(
    handle: sys::Handle,
    entries: &mut BTreeMap<sys::Handle, Entry>,
    clients: &mut BTreeMap<u64, (u64, NodeId, NodeId)>,
    client_by_server: &mut BTreeMap<sys::Handle, u64>,
    external_directories: &mut BTreeMap<u64, ExternalDirectoryScope>,
    external_clients: &mut BTreeMap<u64, ExternalDirectoryScope>,
    binding_clients: &mut BTreeMap<u64, NsBindingState>,
    topology: &mut crate::mount::Topology,
    pending_backends: &mut BTreeMap<u64, RamFs>,
    mount_controls: &mut BTreeMap<u64, OwnedHandle>,
    locks: &mut LockTable,
    pending_lock_grants: &mut Vec<Grant>,
    pending_flocks: &mut BTreeMap<u64, PendingLock>,
) {
    let Some(entry) = entries.remove(&handle) else {
        return;
    };
    if let Binding::ExternalDirectory { scope_id, .. } = entry.binding {
        external_directories.remove(&scope_id);
    }
    if let Some(client) = client_by_server.remove(&handle) {
        clients.remove(&client);
        external_clients.remove(&client);
        binding_clients.remove(&client);
    }
    if let Binding::File { mount, fd, .. } = entry.binding {
        let session = file_lock_session(mount, fd);
        pending_flocks.retain(|_, pending| pending.session != session);
        pending_lock_grants.extend(locks.release_session(session));
        deliver_lock_grants(pending_flocks, locks, pending_lock_grants);
    }
    cleanup_peer_binding_with_controls(
        entry.binding,
        topology,
        pending_backends,
        Some(mount_controls),
    );
}

fn file_lock_session(mount: u64, fd: u64) -> u64 {
    mount.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ fd
}

fn deliver_lock_grants(
    pending_flocks: &mut BTreeMap<u64, PendingLock>,
    locks: &mut LockTable,
    pending_grants: &mut Vec<Grant>,
) {
    pending_grants.extend(locks.take_grants());
    while let Some(grant) = pending_grants.pop() {
        if let Some(mut pending) = pending_flocks.remove(&grant.responder) {
            if pending.responder.reply(&[], &[]).is_err() {
                pending_grants.extend(locks.release_session(pending.session));
            }
        }
    }
}

fn handle_file_flock(
    mut incoming: naos_idl::IncomingRequest<'_>,
    mount: u64,
    fd: u64,
    backend: &mut RamFs,
    locks: &mut LockTable,
    pending_lock_grants: &mut Vec<Grant>,
    pending_flocks: &mut BTreeMap<u64, PendingLock>,
) {
    let Some(mut responder) = incoming.responder.take() else {
        return;
    };
    let request = match file::decode_flock_request(incoming.wire) {
        Ok(value) => value,
        Err(_) => {
            let _ = responder.fail(FailInvocation::domain(-Errno::EInval.to_i32() as i64));
            return;
        }
    };
    if file::validate_flock_request_received_resources(&request, &incoming.resources).is_err() {
        let _ = responder.fail(FailInvocation::domain(-Errno::EInval.to_i32() as i64));
        return;
    }
    let metadata = match backend.fstat(fd) {
        Ok(value) => value,
        Err(error) => {
            let _ = responder.fail(FailInvocation::domain(-error.to_i32() as i64));
            return;
        }
    };
    let key = LockKey::new(mount, metadata.node_id);
    let session = file_lock_session(mount, fd);
    if request.flags & !1 != 0 {
        let _ = responder.fail(FailInvocation::domain(-Errno::EInval.to_i32() as i64));
        return;
    }
    let nonblock = request.flags & 1 != 0;
    let responder_id = responder.get();
    let outcome = match request.operation {
        1 => Ok(Some(locks.acquire(
            key,
            session,
            LockMode::Shared,
            nonblock,
            responder_id,
        ))),
        2 => Ok(Some(locks.acquire(
            key,
            session,
            LockMode::Exclusive,
            nonblock,
            responder_id,
        ))),
        3 => {
            pending_lock_grants.extend(locks.unlock(key, session));
            Ok(None)
        }
        _ => Err(()),
    };
    match outcome {
        Err(()) => {
            let _ = responder.fail(FailInvocation::domain(-Errno::EInval.to_i32() as i64));
        }
        Ok(None) => {
            deliver_lock_grants(pending_flocks, locks, pending_lock_grants);
            let _ = responder.reply(&[], &[]);
        }
        Ok(Some(AcquireOutcome::Acquired)) => {
            deliver_lock_grants(pending_flocks, locks, pending_lock_grants);
            let _ = responder.reply(&[], &[]);
        }
        Ok(Some(AcquireOutcome::WouldBlock)) => {
            let _ = responder.fail(FailInvocation::domain(-11));
        }
        Ok(Some(AcquireOutcome::Queued { .. })) => {
            pending_flocks.insert(
                responder_id,
                PendingLock {
                    session,
                    responder,
                },
            );
        }
    }
}

/// Apply a typed rename_at/link_at request. The generated dispatcher already
/// decodes the request and validates the moved `new_parent` resource.
fn run_pair_method(
    fs: &mut RamFs,
    topology: &mut crate::mount::Topology,
    entries: &BTreeMap<sys::Handle, Entry>,
    clients: &BTreeMap<u64, (u64, NodeId, NodeId)>,
    scope: (u64, NodeId, NodeId),
    operation: PairOperation,
    first: &[u8],
    second: &[u8],
    flags: u64,
    new_parent: ResourceSlot,
    resources: &ReceivedResources,
) -> Result<(), FailInvocation> {
    match operation {
        PairOperation::Rename if flags != 0 => return Err(fail(Errno::EInval)),
        PairOperation::Link if flags & !1 != 0 => return Err(fail(Errno::EInval)),
        _ => {}
    }

    // Resolve the transferred `new_parent` endpoint to its binding scope:
    // registered server ends first, then client ends this server minted.
    let peer = |slot: ResourceSlot,
                entries: &BTreeMap<sys::Handle, Entry>,
                clients: &BTreeMap<u64, (u64, NodeId, NodeId)>,
                resources: &ReceivedResources|
     -> Result<(u64, NodeId, NodeId), ()> {
        let raw = resources.get(slot).ok_or(())?.get();
        if let Some(Entry {
            binding:
                Binding::Directory {
                    mount,
                    root,
                    current,
                },
            ..
        }) = entries.get(&raw)
        {
            return Ok((*mount, *root, *current));
        }
        let object_id = naos_idl::object_id(raw).map_err(|_| ())?;
        if let Some(scope) = clients.get(&object_id) {
            return Ok(*scope);
        }
        Err(())
    };

    let peer_scope =
        peer(new_parent, entries, clients, resources).map_err(|()| fail(Errno::EInval))?;
    // Cross-mount rename/link fails EXDEV by identity comparison alone --
    // never an RPC, and without side effects (§6.4).
    if peer_scope.0 != scope.0 {
        return Err(fail(Errno::EXdev));
    }

    // Dry-run resolution so the reservation covers the real victims before
    // any metadata moves. Failures here are plain POSIX errors.
    let (old_parent, old_name, old_target) = match resolve_victims(fs, scope.1, scope.2, &first) {
        Ok(victim) => victim,
        Err(errno) => return Err(fail(errno)),
    };
    let new_side = match resolve_victims(fs, peer_scope.1, peer_scope.2, &second) {
        Ok((parent, name, target)) => (parent, name, Some(target)),
        Err(Errno::ENoent) => match fs.resolve_parent_scoped(peer_scope.1, peer_scope.2, &second) {
            Ok((parent, _name)) => (parent, last_component(&second).to_vec(), None),
            Err(errno) => return Err(fail(errno)),
        },
        Err(errno) => return Err(fail(errno)),
    };
    let mutation_operation = match operation {
        PairOperation::Rename => crate::internal::namespace_binding::OP_RENAME,
        PairOperation::Link => crate::internal::namespace_binding::OP_LINK,
    };
    let key = |mount: u64, id: NodeId| node_key(topology, mount, id);
    let ticket = match topology.begin_mutation(
        scope.0,
        mutation_operation,
        key(scope.0, old_parent),
        key(scope.0, old_target),
        key(scope.0, new_side.0),
        new_side
            .2
            .map(|id| key(scope.0, id))
            .unwrap_or(crate::internal::NodeKey::ZERO),
        &old_name,
        &new_side.1,
        servicekit::monotonic_ticks(),
    ) {
        Ok(ticket) => ticket,
        Err(errno) => return Err(fail(errno)),
    };

    let applied = apply_pair(
        fs,
        (scope.1, scope.2),
        operation,
        &first,
        (peer_scope.1, peer_scope.2),
        &second,
        flags,
    );
    match applied {
        Ok(()) => {
            // Local commit done under the held reservation: admit the
            // release (COMMITTING) and finish (COMMITTED).
            let _ = topology.admit_mutation(ticket);
            let _ = topology.finish_mutation(ticket, true);
            Ok(())
        }
        Err(errno) => {
            // No local effect happened: abort releases the reservation.
            let _ = topology.abort_mutation(ticket);
            Err(fail(errno))
        }
    }
}

#[cfg(test)]
pub(crate) fn dispatch_directory_for_test(
    fs: &mut RamFs,
    topology: &mut crate::mount::Topology,
    entries: &mut BTreeMap<sys::Handle, Entry>,
    clients: &BTreeMap<u64, (u64, NodeId, NodeId)>,
    scope: (u64, NodeId, NodeId),
    incoming: naos_idl::IncomingRequest<'_>,
    reply_wire: &mut [u8],
) -> Result<DispatchOutcome, CallError> {
    let root_anchors = BTreeMap::new();
    let mut pending = Vec::new();
    let mut external_directories = BTreeMap::new();
    let external_clients = BTreeMap::new();
    let mut next_external_directory_id = 1;
    let mut handler = DirectoryContext {
        fs,
        backends: None,
        topology,
        root_anchors: &root_anchors,
        pending: &mut pending,
        entries,
        clients,
        external_directories: &mut external_directories,
        external_clients: &external_clients,
        next_external_directory_id: &mut next_external_directory_id,
        external_scope: None,
        mount: scope.0,
        root: scope.1,
        current: scope.2,
        root_metrics: None,
        error_metrics_enabled: Cell::new(true),
        region: None,
        caller_cred: naos_dac::Credentials::from_ids(
            incoming.caller_ruid,
            incoming.caller_euid,
            incoming.caller_rgid,
            incoming.caller_egid,
        ),
        scope_flags: 0,
        scratch: Vec::new(),
    };
    directory::dispatch(&mut handler, incoming, reply_wire)
}

/// Generation-tagged wire identity of a backend node; the mount's backend
/// generation tags the instance so stale keys cannot alias a rebuilt mount.
fn node_key(topology: &crate::mount::Topology, mount: u64, id: NodeId) -> crate::internal::NodeKey {
    crate::internal::NodeKey {
        node_id: id,
        generation: topology
            .mount(mount)
            .map(|record| record.backend_generation)
            .unwrap_or(0),
    }
}

/// Split a scoped relative path into `(parent dir node, last component,
/// resolved final node)` without side effects.
fn resolve_victims(
    fs: &RamFs,
    root: NodeId,
    current: NodeId,
    path: &[u8],
) -> Result<(NodeId, Vec<u8>, NodeId), Errno> {
    let (parent, name) = fs.resolve_parent_scoped(root, current, path)?;
    let target = fs.lookup_scoped(root, parent, &name, false)?;
    Ok((parent, name, target))
}

/// Final component of a slash-separated relative path.
fn last_component(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|byte| *byte == b'/') {
        Some(pos) => &path[pos + 1..],
        None => path,
    }
}

/// The backend mutation shared by `rename_at` and `link_at`: resolve both
/// sides under their binding scopes and commit. `flags` only matters for
/// link_at (bit0 = AT_SYMLINK_FOLLOW).
fn apply_pair(
    fs: &mut RamFs,
    scope: (NodeId, NodeId),
    operation: PairOperation,
    first: &[u8],
    peer: (NodeId, NodeId),
    second: &[u8],
    flags: u64,
) -> Result<(), Errno> {
    match operation {
        PairOperation::Rename => fs.rename_scoped(scope.0, scope.1, first, peer.0, peer.1, second),
        PairOperation::Link if flags & 1 == 0 => {
            fs.link_scoped(scope.0, scope.1, first, peer.0, peer.1, second)
        }
        PairOperation::Link => {
            // AT_SYMLINK_FOLLOW: resolve the source fully, then hard-link.
            link_following(fs, scope.0, scope.1, first, peer.0, peer.1, second)
        }
    }
}

/// The AT_SYMLINK_FOLLOW branch of link_at: resolve the source through
/// symlinks, require a regular node, then hard-link under `(parent, name)`.
fn link_following(
    fs: &mut RamFs,
    root: NodeId,
    current: NodeId,
    source_path: &[u8],
    new_root: NodeId,
    new_current: NodeId,
    dest_path: &[u8],
) -> Result<(), Errno> {
    let source = fs.lookup_scoped(root, current, source_path, true)?;
    let meta = fs.metadata_of(source)?;
    if meta.kind != FileKind::Regular {
        return Err(if meta.kind == FileKind::Directory {
            Errno::EIsDir
        } else {
            Errno::Eperm
        });
    }
    let (parent, name) = fs.resolve_parent_scoped(new_root, new_current, dest_path)?;
    fs.link_node(parent, source, &name)
}

// ---------------------------------------------------------------------------
// Directory handler
// ---------------------------------------------------------------------------

struct DirectoryContext<'a> {
    fs: &'a mut RamFs,
    backends: Option<&'a mut BTreeMap<u64, RamFs>>,
    topology: &'a mut crate::mount::Topology,
    root_anchors: &'a BTreeMap<u64, OwnedHandle>,
    pending: &'a mut Vec<PendingRegistration>,
    entries: &'a mut BTreeMap<sys::Handle, Entry>,
    clients: &'a BTreeMap<u64, (u64, NodeId, NodeId)>,
    external_directories: &'a mut BTreeMap<u64, ExternalDirectoryScope>,
    external_clients: &'a BTreeMap<u64, ExternalDirectoryScope>,
    next_external_directory_id: &'a mut u64,
    external_scope: Option<ExternalDirectoryScope>,
    mount: u64,
    root: NodeId,
    current: NodeId,
    root_metrics: Option<&'a RootMountMetrics>,
    error_metrics_enabled: Cell<bool>,
    region: Option<sys::Handle>,
    caller_cred: naos_dac::Credentials,
    scope_flags: u64,
    scratch: Vec<u8>,
}

enum ResolvedPath {
    External {
        mount: u64,
        relative: Vec<u8>,
        absolute: Vec<u8>,
    },
    Local(Vec<u8>),
}

fn worker_call_failure(error: CallError) -> FailInvocation {
    match error {
        CallError::Outcome { protocol_error, .. } if protocol_error != 0 => {
            FailInvocation::domain(protocol_error)
        }
        CallError::Status(sys::STATUS_PEER_CLOSED) | CallError::InvalidHandle => {
            fail(Errno::ENodev)
        }
        _ => fail(Errno::EIo),
    }
}

fn wait_worker_call(invocation: &Invocation) -> Result<(), FailInvocation> {
    if !servicekit::wait_for_completion(invocation.get(), 5_000_000) {
        return Err(fail(Errno::EIo));
    }
    Ok(())
}

fn worker_endpoint(anchor: &OwnedHandle) -> ManuallyDrop<ProtocolClientEndpoint> {
    // The anchor remains owned by vfsd for the whole call. Protocol endpoints
    // are intentionally unique and cannot be duplicated; this temporary
    // typed view therefore must never run its destructor.
    ManuallyDrop::new(unsafe { ProtocolClientEndpoint::from_raw(anchor.get()) })
}

fn worker_clone_directory(anchor: &OwnedHandle) -> Result<OwnedHandle, FailInvocation> {
    let endpoint = worker_endpoint(anchor);
    let request = directory::clone_binding_request {};
    let mut request_wire = [0_u8; 16];
    let mut invocation = directory::submit_clone_binding(
        &endpoint,
        &request,
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(worker_call_failure)?;
    wait_worker_call(&invocation)?;
    let mut response_wire = [0_u8; 16];
    let (response, mut resources) =
        directory::take_clone_binding(&mut invocation, &mut response_wire)
            .map_err(worker_call_failure)?;
    resources
        .take(response.directory)
        .ok_or_else(|| fail(Errno::EIo))
}

fn worker_open_directory(
    endpoint: &ProtocolClientEndpoint,
    path: &[u8],
    mode: u64,
    flags: u64,
    mut wait: impl FnMut(&Invocation) -> Result<(), FailInvocation>,
) -> Result<OwnedHandle, FailInvocation> {
    let request = directory::open_request { mode, flags, path };
    let mut request_wire = [0_u8; 8192];
    let mut invocation = directory::submit_open(
        endpoint,
        &request,
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(worker_call_failure)?;
    wait(&invocation)?;
    let mut response_wire = [0_u8; 8192];
    let (response, mut resources) =
        directory::take_open(&mut invocation, &mut response_wire).map_err(worker_call_failure)?;
    resources
        .take(response.object)
        .ok_or_else(|| fail(Errno::EIo))
}

fn worker_list(
    endpoint: &ProtocolClientEndpoint,
    offset: u64,
    requested_bytes: u64,
    buffer_handle: OwnedHandle,
) -> Result<directory::list_response, FailInvocation> {
    let mut resources = ResourceTransferBuilder::new();
    let buffer = resources
        .push_duplicate(&buffer_handle)
        .map_err(|_| fail(Errno::EIo))?;
    let request = directory::list_request {
        offset,
        requested_bytes,
        buffer,
    };
    let mut request_wire = [0_u8; 64];
    let mut invocation =
        directory::submit_list(endpoint, &request, resources, &mut request_wire, 0)
            .map_err(worker_call_failure)?;
    wait_worker_call(&invocation)?;
    let mut response_wire = [0_u8; 64];
    directory::take_list(&mut invocation, &mut response_wire).map_err(worker_call_failure)
}

fn worker_sync(endpoint: &ProtocolClientEndpoint) -> Result<(), FailInvocation> {
    let request = directory::sync_request {};
    let mut request_wire = [0_u8; 16];
    let mut invocation = directory::submit_sync(
        endpoint,
        &request,
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(worker_call_failure)?;
    wait_worker_call(&invocation)?;
    let mut response_wire = [0_u8; 16];
    directory::take_sync(&mut invocation, &mut response_wire)
        .map(|_| ())
        .map_err(worker_call_failure)
}

fn worker_stat_directory(
    endpoint: &ProtocolClientEndpoint,
) -> Result<directory::Stat, FailInvocation> {
    let mut request_wire = [0_u8; 8];
    let request = directory::stat_request {};
    let mut invocation = directory::submit_stat(
        endpoint,
        &request,
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(worker_call_failure)?;
    wait_worker_call(&invocation)?;
    let mut response_wire = [0_u8; 256];
    directory::take_stat(&mut invocation, &mut response_wire)
        .map(|response| response.value)
        .map_err(worker_call_failure)
}

fn worker_stat_node(
    endpoint: &ProtocolClientEndpoint,
    path: &[u8],
    flags: u64,
) -> Result<directory::Stat, FailInvocation> {
    let request = directory::stat_node_request {
        flags,
        path_size: path.len() as u64,
        path,
    };
    let mut request_wire = [0_u8; 8192];
    let mut invocation = directory::submit_stat_node(
        endpoint,
        &request,
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(worker_call_failure)?;
    wait_worker_call(&invocation)?;
    let mut response_wire = [0_u8; 256];
    directory::take_stat_node(&mut invocation, &mut response_wire)
        .map(|response| response.value)
        .map_err(worker_call_failure)
}

fn worker_create(
    endpoint: &ProtocolClientEndpoint,
    path: &[u8],
    mode: u64,
    flags: u64,
    mut wait: impl FnMut(&Invocation) -> Result<(), FailInvocation>,
) -> Result<(), FailInvocation> {
    let request = directory::create_request { mode, flags, path };
    let mut request_wire = vec![0_u8; 8192];
    let mut invocation = directory::submit_create(
        endpoint,
        &request,
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(worker_call_failure)?;
    wait(&invocation)?;
    let mut response_wire = [0_u8; 64];
    directory::take_create(&mut invocation, &mut response_wire)
        .map(|_| ())
        .map_err(worker_call_failure)
}

fn worker_remove(
    endpoint: &ProtocolClientEndpoint,
    path: &[u8],
    mode: u64,
    flags: u64,
    mut wait: impl FnMut(&Invocation) -> Result<(), FailInvocation>,
) -> Result<(), FailInvocation> {
    let request = directory::remove_request { mode, flags, path };
    let mut request_wire = vec![0_u8; 8192];
    let mut invocation = directory::submit_remove(
        endpoint,
        &request,
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(worker_call_failure)?;
    wait(&invocation)?;
    let mut response_wire = [0_u8; 64];
    directory::take_remove(&mut invocation, &mut response_wire)
        .map(|_| ())
        .map_err(worker_call_failure)
}

fn worker_access(
    endpoint: &ProtocolClientEndpoint,
    path: &[u8],
    mode: u64,
) -> Result<(), FailInvocation> {
    let request = directory::access_request { mode, path };
    let mut request_wire = vec![0_u8; 8192];
    let mut invocation = directory::submit_access(
        endpoint,
        &request,
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(worker_call_failure)?;
    wait_worker_call(&invocation)?;
    let mut response_wire = [0_u8; 64];
    directory::take_access(&mut invocation, &mut response_wire)
        .map(|_| ())
        .map_err(worker_call_failure)
}

fn worker_rename(
    endpoint: &ProtocolClientEndpoint,
    first: &[u8],
    second: &[u8],
    mut wait: impl FnMut(&Invocation) -> Result<(), FailInvocation>,
) -> Result<(), FailInvocation> {
    let request = directory::rename_request {
        first_size: first.len() as u64,
        second_size: second.len() as u64,
        first,
        second,
    };
    let mut request_wire = vec![0_u8; 8192];
    let mut invocation = directory::submit_rename(
        endpoint,
        &request,
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(worker_call_failure)?;
    wait(&invocation)?;
    let mut response_wire = [0_u8; 64];
    directory::take_rename(&mut invocation, &mut response_wire)
        .map(|_| ())
        .map_err(worker_call_failure)
}

fn worker_symlink(
    endpoint: &ProtocolClientEndpoint,
    target: &[u8],
    link_path: &[u8],
    mut wait: impl FnMut(&Invocation) -> Result<(), FailInvocation>,
) -> Result<(), FailInvocation> {
    let request = directory::symlink_request {
        first_size: target.len() as u64,
        second_size: link_path.len() as u64,
        first: target,
        second: link_path,
    };
    let mut request_wire = vec![0_u8; 8192];
    let mut invocation = directory::submit_symlink(
        endpoint,
        &request,
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(worker_call_failure)?;
    wait(&invocation)?;
    let mut response_wire = [0_u8; 64];
    directory::take_symlink(&mut invocation, &mut response_wire)
        .map(|_| ())
        .map_err(worker_call_failure)
}

fn worker_readlink(
    endpoint: &ProtocolClientEndpoint,
    path: &[u8],
) -> Result<Vec<u8>, FailInvocation> {
    let request = directory::readlink_request {
        size: path.len() as u64,
        path,
    };
    let mut request_wire = vec![0_u8; 8192];
    let mut invocation = directory::submit_readlink(
        endpoint,
        &request,
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(worker_call_failure)?;
    wait_worker_call(&invocation)?;
    let mut response_wire = vec![0_u8; 8192];
    let response = directory::take_readlink(&mut invocation, &mut response_wire)
        .map_err(worker_call_failure)?;
    Ok(response.target.to_vec())
}

fn worker_link(
    endpoint: &ProtocolClientEndpoint,
    first: &[u8],
    second: &[u8],
    mut wait: impl FnMut(&Invocation) -> Result<(), FailInvocation>,
) -> Result<(), FailInvocation> {
    let request = directory::link_request {
        first_size: first.len() as u64,
        second_size: second.len() as u64,
        first,
        second,
    };
    let mut request_wire = vec![0_u8; 8192];
    let mut invocation = directory::submit_link(
        endpoint,
        &request,
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    )
    .map_err(worker_call_failure)?;
    wait(&invocation)?;
    let mut response_wire = [0_u8; 64];
    directory::take_link(&mut invocation, &mut response_wire)
        .map(|_| ())
        .map_err(worker_call_failure)
}

fn namespace_path(components: &[&[u8]]) -> Vec<u8> {
    let mut path = Vec::from(b"/" as &[u8]);
    for (index, component) in components.iter().enumerate() {
        if index != 0 {
            path.push(b'/');
        }
        path.extend_from_slice(component);
    }
    path
}

fn resolve_dot_components<F>(
    path: &[u8],
    ensure_directory: F,
) -> Result<Vec<u8>, FailInvocation>
where
    F: FnMut(&[u8]) -> Result<(), FailInvocation>,
{
    resolve_dot_components_in_root(path, b"/", ensure_directory)
}

fn resolve_dot_components_in_root<F>(
    path: &[u8],
    root_path: &[u8],
    mut ensure_directory: F,
) -> Result<Vec<u8>, FailInvocation>
where
    F: FnMut(&[u8]) -> Result<(), FailInvocation>,
{
    if !path.starts_with(b"/") || !root_path.starts_with(b"/") {
        return Err(fail(Errno::EInval));
    }
    let min_depth = root_path
        .split(|byte| *byte == b'/')
        .filter(|component| !component.is_empty())
        .count();
    let components: Vec<&[u8]> = path
        .split(|byte| *byte == b'/')
        .filter(|component| !component.is_empty())
        .collect();
    let terminal_directory = path.ends_with(b"/")
        || components
            .last()
            .is_some_and(|component| *component == b"." || *component == b"..");
    let has_dotdot = components.iter().any(|component| *component == b"..");
    let mut resolved: Vec<&[u8]> = Vec::new();
    for (index, component) in components.iter().enumerate() {
        match *component {
            b"." => {}
            b".." => {
                if resolved.len() > min_depth {
                    resolved.pop();
                }
            }
            _ => {
                resolved.push(component);
                if has_dotdot && index + 1 < components.len() {
                    ensure_directory(&namespace_path(&resolved))?;
                }
            }
        }
    }
    let resolved = namespace_path(&resolved);
    if terminal_directory {
        ensure_directory(&resolved)?;
    }
    Ok(resolved)
}

fn join_namespace_path(root_path: &[u8], current_path: &[u8], path: &[u8]) -> Vec<u8> {
    if path.starts_with(b"/") {
        if root_path == b"/" {
            Vec::from(path)
        } else {
            let mut joined = Vec::from(root_path);
            joined.extend_from_slice(path);
            joined
        }
    } else {
        let mut joined = Vec::from(current_path);
        if joined != b"/" {
            joined.push(b'/');
        }
        joined.extend_from_slice(path);
        joined
    }
}

fn path_relative_to_root(absolute: &[u8], root_path: &[u8]) -> Vec<u8> {
    if root_path == b"/" {
        return absolute.to_vec();
    }
    if absolute == root_path {
        return b"/".to_vec();
    }
    if absolute.starts_with(root_path) && absolute.get(root_path.len()) == Some(&b'/') {
        return absolute[root_path.len()..].to_vec();
    }
    b"/".to_vec()
}

fn terminal_component_is_dot(path: &[u8]) -> bool {
    matches!(
        path.split(|byte| *byte == b'/')
            .rfind(|component| !component.is_empty()),
        Some(b"." | b"..")
    )
}

impl<'a> DirectoryContext<'a> {
    fn pump_mutations(&mut self) -> bool {
        let handles: Vec<(sys::Handle, Binding)> = self
            .entries
            .iter()
            .filter_map(|(&handle, entry)| match entry.binding {
                Binding::NamespaceBinding(_) | Binding::MutationTicket { .. } => {
                    Some((handle, entry.binding))
                }
                _ => None,
            })
            .collect();
        if handles.is_empty() {
            return false;
        }
        let mut progressed = false;
        let mut req_wire = vec![0_u8; 8192];
        let mut rep_wire = [0_u8; 256];
        for (handle, binding) in handles {
            let incoming = {
                let Some(entry) = self.entries.get(&handle) else {
                    continue;
                };
                match naos_idl::receive_request(&entry.endpoint, &mut req_wire) {
                    Ok(incoming) => incoming,
                    Err(CallError::Status(status)) if status == sys::STATUS_WOULD_BLOCK => {
                        continue;
                    }
                    Err(_) => {
                        if let Binding::MutationTicket { ticket } = binding {
                            self.entries.remove(&handle);
                            let _ = self.topology.abort_mutation(ticket);
                        }
                        continue;
                    }
                }
            };
            progressed = true;
            match binding {
                Binding::MutationTicket { ticket } => {
                    let _ = run_mutation_ticket(self.topology, ticket, incoming);
                }
                Binding::NamespaceBinding(state) => {
                    if let Some(backends) = self.backends.as_deref_mut() {
                        let mut local_pending = Vec::new();
                        let _ = run_namespace_binding(
                            NamespaceCtx {
                                root_fs: self.fs,
                                backends,
                                topology: self.topology,
                                pending: &mut local_pending,
                                state,
                                mint_directory: crate::mount_admin::real_directory_pair,
                                mint_ns_binding: crate::mount_admin::real_namespace_binding_pair,
                                mint_mutation_ticket:
                                    crate::mount_admin::real_mutation_ticket_pair,
                            },
                            incoming,
                            &mut rep_wire,
                        );
                        for (server, registration, _) in local_pending {
                            insert_entry(self.entries, server, registration);
                        }
                    }
                }
                _ => {}
            }
        }
        progressed
    }

    fn wait_worker_call_pumping(&mut self, invocation: &Invocation) -> Result<(), FailInvocation> {
        for _ in 0..5_000 {
            if servicekit::wait_for_completion(invocation.get(), 0) {
                return Ok(());
            }
            if self.pump_mutations() {
                continue;
            }
            if servicekit::wait_for_completion(invocation.get(), 1_000) {
                return Ok(());
            }
        }
        Err(fail(Errno::EIo))
    }

    fn mounted_system_root(&self) -> Option<u64> {
        if self.mount != crate::mount::ROOT_MOUNT_ID {
            return None;
        }
        let generation = self
            .topology
            .mount(crate::mount::ROOT_MOUNT_ID)?
            .backend_generation;
        self.topology.child_at(
            crate::mount::ROOT_MOUNT_ID,
            crate::internal::NodeKey {
                node_id: self.root,
                generation,
            },
        )
    }

    fn ensure_external_directory(
        &self,
        root_mount: u64,
        path: &[u8],
    ) -> Result<(), FailInvocation> {
        let Some((mount, relative)) = self.topology.resolve_active_mount_path(root_mount, path)
        else {
            return Err(fail(Errno::ENoent));
        };
        let anchor = self
            .root_anchors
            .get(&mount)
            .ok_or_else(|| fail(Errno::ENodev))?;
        let endpoint = worker_endpoint(anchor);
        if relative.is_empty() {
            worker_stat_directory(&endpoint)?;
        } else {
            let _directory = worker_open_directory(
                &endpoint,
                &relative,
                0,
                walk_flags::DIRECTORY,
                wait_worker_call,
            )?;
        }
        Ok(())
    }

    fn lookup_ram_submount(&self, absolute: &[u8]) -> Result<Option<(u64, Vec<u8>)>, FailInvocation> {
        let generation = self
            .topology
            .mount(crate::mount::ROOT_MOUNT_ID)
            .map(|record| record.backend_generation)
            .unwrap_or(0);
        let components: Vec<&[u8]> = absolute
            .split(|byte| *byte == b'/')
            .filter(|part| !part.is_empty())
            .collect();
        let mut cursor = self.root;
        for (index, part) in components.iter().enumerate() {
            let node = match self.fs.lookup_scoped(self.root, cursor, part, false) {
                Ok(node) => node,
                Err(Errno::ENoent) => return Ok(None),
                Err(errno) => return Err(fail(errno)),
            };
            if let Some(mount) = self.topology.child_at(
                crate::mount::ROOT_MOUNT_ID,
                crate::internal::NodeKey {
                    node_id: node,
                    generation,
                },
            ) {
                let mut relative = Vec::new();
                for (tail_index, tail) in components[index + 1..].iter().enumerate() {
                    if tail_index != 0 {
                        relative.push(b'/');
                    }
                    relative.extend_from_slice(tail);
                }
                return Ok(Some((mount, relative)));
            }
            cursor = node;
        }
        Ok(None)
    }

    fn ensure_namespace_directory(
        &self,
        root_mount: Option<u64>,
        path: &[u8],
    ) -> Result<(), FailInvocation> {
        if let Some(root_mount) = root_mount {
            return self.ensure_external_directory(root_mount, path);
        }
        if let Some((mount, relative)) = self.lookup_ram_submount(path)? {
            let anchor = self
                .root_anchors
                .get(&mount)
                .ok_or_else(|| fail(Errno::ENodev))?;
            let endpoint = worker_endpoint(anchor);
            if relative.is_empty() {
                worker_stat_directory(&endpoint)?;
            } else {
                let _directory = worker_open_directory(
                    &endpoint,
                    &relative,
                    0,
                    walk_flags::DIRECTORY,
                    wait_worker_call,
                )?;
            }
            return Ok(());
        }
        let node = self
            .fs
            .lookup_scoped(self.root, self.root, path, true)
            .map_err(fail)?;
        let meta = self.fs.metadata_of(node).map_err(fail)?;
        if meta.kind != FileKind::Directory {
            return Err(fail(Errno::ENotDir));
        }
        Ok(())
    }

    fn resolve_path_from(
        &self,
        scope: Option<&ExternalDirectoryScope>,
        path: &[u8],
    ) -> Result<ResolvedPath, FailInvocation> {
        if self.mount != crate::mount::ROOT_MOUNT_ID {
            return Ok(ResolvedPath::Local(path.to_vec()));
        }
        let path = strip_nul(path);
        let root_mount = self.mounted_system_root();
        if root_mount.is_some() || scope.is_some() {
            if path.is_empty() {
                return Err(fail(Errno::ENoent));
            }
            let root_path = scope.map(|s| s.root_path.as_slice()).unwrap_or(b"/");
            let current_path = match scope {
                Some(s) => s.current_path.clone(),
                None => self
                    .fs
                    .path_of(self.root, self.current)
                    .ok_or_else(|| fail(Errno::ENoent))?,
            };
            let mut absolute = join_namespace_path(root_path, &current_path, path);
            let has_dot_components = absolute
                .split(|byte| *byte == b'/')
                .any(|component| component == b"." || component == b"..");
            if has_dot_components || absolute.ends_with(b"/") {
                absolute = resolve_dot_components_in_root(&absolute, root_path, |prefix| {
                    self.ensure_namespace_directory(root_mount, prefix)
                })?;
            }
            if let Some(root_mount) = root_mount {
                self.error_metrics_enabled.set(false);
                let (mount, relative) = self
                    .topology
                    .resolve_active_mount_path(root_mount, &absolute)
                    .ok_or_else(|| fail(Errno::ENoent))?;
                return Ok(ResolvedPath::External {
                    mount,
                    relative,
                    absolute,
                });
            }
            if let Some((mount, relative)) = self.lookup_ram_submount(&absolute)? {
                return Ok(ResolvedPath::External {
                    mount,
                    relative,
                    absolute,
                });
            }
            return Ok(ResolvedPath::Local(absolute));
        }
        let mut components = path
            .split(|byte| *byte == b'/')
            .filter(|part| !part.is_empty());
        let Some(first) = components.next() else {
            return Ok(ResolvedPath::Local(path.to_vec()));
        };
        let node = match self.fs.lookup_scoped(self.root, self.current, first, false) {
            Ok(node) => node,
            Err(Errno::ENoent) => return Ok(ResolvedPath::Local(path.to_vec())),
            Err(errno) => return Err(fail(errno)),
        };
        let generation = self
            .topology
            .mount(crate::mount::ROOT_MOUNT_ID)
            .map(|record| record.backend_generation)
            .unwrap_or(0);
        let Some(mount) = self.topology.child_at(
            crate::mount::ROOT_MOUNT_ID,
            crate::internal::NodeKey {
                node_id: node,
                generation,
            },
        ) else {
            return Ok(ResolvedPath::Local(path.to_vec()));
        };
        let mut relative = Vec::new();
        for (index, part) in components.enumerate() {
            if index != 0 {
                relative.push(b'/');
            }
            relative.extend_from_slice(part);
        }
        let current_path = self
            .fs
            .path_of(self.root, self.current)
            .unwrap_or_else(|| b"/".to_vec());
        let absolute = join_namespace_path(b"/", &current_path, path);
        Ok(ResolvedPath::External {
            mount,
            relative,
            absolute,
        })
    }

    fn resolve_path(&self, path: &[u8]) -> Result<ResolvedPath, FailInvocation> {
        self.resolve_path_from(self.external_scope.as_ref(), path)
    }

    /// Return an external mount and its mount-relative path when this binding
    /// addresses an external mount.
    #[cfg_attr(not(test), allow(dead_code))]
    fn external_mount_path(&self, path: &[u8]) -> Result<Option<(u64, Vec<u8>)>, FailInvocation> {
        match self.resolve_path(path)? {
            ResolvedPath::External {
                mount, relative, ..
            } => Ok(Some((mount, relative))),
            ResolvedPath::Local(_) => Ok(None),
        }
    }

    fn current_external_mount(&self) -> Result<Option<(u64, Vec<u8>)>, FailInvocation> {
        if self.mount != crate::mount::ROOT_MOUNT_ID {
            return Ok(None);
        }
        if let Some(scope) = &self.external_scope {
            if let Some(root_mount) = self.mounted_system_root() {
                self.error_metrics_enabled.set(false);
                return self
                    .topology
                    .resolve_active_mount_path(root_mount, &scope.current_path)
                    .map(Some)
                    .ok_or_else(|| fail(Errno::ENoent));
            }
            return self.lookup_ram_submount(&scope.current_path);
        }
        if let Some(root_mount) = self.mounted_system_root() {
            self.error_metrics_enabled.set(false);
            let current_path = self
                .fs
                .path_of(self.root, self.current)
                .ok_or_else(|| fail(Errno::ENoent))?;
            return self
                .topology
                .resolve_active_mount_path(root_mount, &current_path)
                .map(Some)
                .ok_or_else(|| fail(Errno::ENoent));
        }
        Ok(None)
    }

    fn spawn_external_directory(
        &mut self,
        root_path: Vec<u8>,
        current_path: Vec<u8>,
    ) -> Result<(ResourceSlot, ResourceTransferBuilder<'static>), FailInvocation> {
        let scope_id = *self.next_external_directory_id;
        *self.next_external_directory_id = scope_id.wrapping_add(1).max(1);
        self.external_directories.insert(
            scope_id,
            ExternalDirectoryScope {
                root_path,
                current_path,
            },
        );
        match self.spawn_endpoint(Binding::ExternalDirectory {
            mount: self.mount,
            root: self.root,
            current: self.current,
            scope_id,
        }) {
            Ok(result) => Ok(result),
            Err(error) => {
                self.external_directories.remove(&scope_id);
                Err(error)
            }
        }
    }

    fn open_external(
        &mut self,
        mount: u64,
        relative: &[u8],
        resolved_abs: Vec<u8>,
        flags: u64,
        mode: u64,
    ) -> Result<MethodReply<'a, directory::open_response>, FailInvocation> {
        let Some(anchor) = self.root_anchors.get(&mount) else {
            return Err(fail(Errno::ENodev));
        };
        let next_root = if flags & OPEN_FLAG_CHROOT != 0 {
            resolved_abs.clone()
        } else {
            self.external_scope
                .as_ref()
                .map(|s| s.root_path.clone())
                .unwrap_or_else(|| b"/".to_vec())
        };
        if relative.is_empty() {
            if flags & walk_flags::TRUNC != 0 {
                return Err(fail(Errno::EIsDir));
            }
            let endpoint = worker_endpoint(anchor);
            worker_stat_directory(&endpoint)?;
            let (slot, resources) = self.spawn_external_directory(next_root, resolved_abs)?;
            return Ok(MethodReply::with_resources(
                directory::open_response { object: slot },
                resources,
            ));
        }
        let endpoint = worker_endpoint(anchor);
        let object = worker_open_directory(&endpoint, relative, mode, flags, |inv| {
            self.wait_worker_call_pumping(inv)
        })?;
        let is_directory = naos_idl::handle_info(object.get())
            .map(|info| info.protocol_uuid.bytes == directory::PROTOCOL_UUID)
            .unwrap_or(false);
        if is_directory {
            drop(object);
            if flags & walk_flags::TRUNC != 0 {
                return Err(fail(Errno::EIsDir));
            }
            let (slot, resources) = self.spawn_external_directory(next_root, resolved_abs)?;
            return Ok(MethodReply::with_resources(
                directory::open_response { object: slot },
                resources,
            ));
        }
        let mut resources = ResourceTransferBuilder::new();
        let slot = resources.push_move(object).map_err(|_| fail(Errno::EIo))?;
        Ok(MethodReply::with_resources(
            directory::open_response { object: slot },
            resources,
        ))
    }

    /// Register a fresh endpoint pair for `binding`; returns the client-end
    /// resource table entry.
    fn spawn_endpoint(
        &mut self,
        binding: Binding,
    ) -> Result<(ResourceSlot, ResourceTransferBuilder<'static>), FailInvocation> {
        // File and Directory are distinct protocol scopes.  They share the
        // opaque endpoint wrapper, but the kernel metadata still carries the
        // descriptor and method surface; creating a File binding with a
        // Directory descriptor makes read(2)/write(2) fail as a protocol
        // violation even though the userspace dispatcher is correct.
        let (client, server) = match binding {
            Binding::File { .. } => file::create_endpoints(None),
            _ => directory::create_endpoints(None),
        }
        .map_err(|_| FailInvocation::domain(-Errno::EIo.to_i32() as i64))?;
        let client_id = naos_idl::object_id(client.get())
            .map_err(|_| FailInvocation::domain(-Errno::EIo.to_i32() as i64))?;
        let client_raw = client.into_raw();
        let client_handle = unsafe { OwnedHandle::from_raw(client_raw) };
        let mut resources: ResourceTransferBuilder<'static> = ResourceTransferBuilder::new();
        let slot = resources
            .push_move(client_handle)
            .map_err(|_| fail(Errno::EIo))?;
        self.pending
            .push((server, binding, Some((client_raw, client_id))));
        Ok((slot, resources))
    }

    fn open_node_as_endpoint(
        &mut self,
        node: NodeId,
        kind: FileKind,
        flags: u64,
        mode: u64,
    ) -> Result<MethodReply<'a, directory::open_response>, FailInvocation> {
        if kind == FileKind::Directory {
            if flags & walk_flags::TRUNC != 0 {
                return Err(fail(Errno::EIsDir));
            }
            let root = if flags & OPEN_FLAG_CHROOT != 0 {
                node
            } else {
                self.root
            };
            let (slot, resources) = self.spawn_endpoint(Binding::Directory {
                mount: self.mount,
                root,
                current: node,
            })?;
            return Ok(MethodReply::with_resources(
                directory::open_response { object: slot },
                resources,
            ));
        }
        if flags & walk_flags::DIRECTORY != 0 {
            return Err(fail(Errno::ENotDir));
        }
        let fd = self.fs.open_node(node).map_err(fail)?;
        if flags & walk_flags::TRUNC != 0 {
            self.fs.ftruncate(fd, 0).map_err(fail)?;
        }
        let (slot, resources) = self.spawn_endpoint(Binding::File {
            mount: self.mount,
            fd,
            mode,
        })?;
        Ok(MethodReply::with_resources(
            directory::open_response { object: slot },
            resources,
        ))
    }
}

impl DirectoryHandler for DirectoryContext<'_> {
    fn on_handler_failure(&mut self) {
        if self.error_metrics_enabled.get() {
            if let Some(metrics) = self.root_metrics {
                metrics.record_error();
            }
        }
    }

    fn open<'s>(
        &'s mut self,
        request: directory::open_request<'_>,
    ) -> Result<MethodReply<'s, directory::open_response>, FailInvocation> {
        let path = strip_nul(request.path);
        let flags = request.flags;
        let mode = request.mode;
        if ((flags & walk_flags::RESOLVE_BENEATH) != 0
            || (self.scope_flags & naos_dac::DIR_SCOPE_CONFINED) != 0)
            && path_escapes_beneath(path)
        {
            return Err(fail(Errno::EXdev));
        }
        let local_path = match self.resolve_path(path)? {
            ResolvedPath::External {
                mount,
                relative,
                absolute,
            } => return self.open_external(mount, &relative, absolute, flags, mode),
            ResolvedPath::Local(local) => local,
        };
        if let Some(metrics) = self.root_metrics {
            metrics.record_open();
        }
        let no_symlinks = (flags & walk_flags::RESOLVE_NO_SYMLINKS) != 0;
        let follow_final = !no_symlinks && (flags & walk_flags::NOFOLLOW_FINAL == 0);
        let base = if self.external_scope.is_some() {
            self.root
        } else {
            self.current
        };
        if no_symlinks {
            // Check every prefix component to ensure no symlink is traversed.
            let mut prefix = Vec::new();
            for comp in local_path.split(|&b| b == b'/') {
                if comp.is_empty() || comp == b"." {
                    continue;
                }
                if !prefix.is_empty() {
                    prefix.push(b'/');
                }
                prefix.extend_from_slice(comp);
                if let Ok(mid) = self.fs.lookup_scoped(self.root, base, &prefix, false) {
                    if let Ok(mid_meta) = self.fs.metadata_of(mid) {
                        if mid_meta.kind == FileKind::Symlink {
                            return Err(fail(Errno::ELoop));
                        }
                    }
                }
            }
        }

        let node = match self
            .fs
            .lookup_scoped(self.root, base, &local_path, follow_final)
        {
            Ok(node) => node,
            Err(Errno::ENoent) if flags & walk_flags::CREATE != 0 => {
                // O_CREAT never creates directories; O_DIRECTORY|O_CREAT on a
                // missing name stays ENOENT (POSIX).
                if flags & walk_flags::DIRECTORY != 0 {
                    return Err(fail(Errno::ENoent));
                }
                let meta = self
                    .fs
                    .create_scoped(
                        self.root,
                        base,
                        &local_path,
                        mode & open_mode::EXCL != 0,
                    )
                    .map_err(fail)?;
                meta.node_id
            }
            Err(errno) => return Err(fail(errno)),
        };
        let meta = self.fs.metadata_of(node).map_err(fail)?;
        let node_perms = naos_dac::NodePerms::new(
            meta.uid,
            meta.gid,
            meta.permissions,
            meta.kind == FileKind::Directory,
        );
        let want_read = (mode & open_mode::READ) != 0;
        let want_write = (mode & open_mode::WRITE) != 0 || (flags & walk_flags::TRUNC) != 0;
        let want_exec = (mode & open_mode::EXEC) != 0;
        if let Err(err) = naos_dac::check_open(
            &self.caller_cred,
            &node_perms,
            want_read,
            want_write,
            want_exec,
            self.scope_flags,
        ) {
            return Err(FailInvocation::domain(-(err as i64)));
        }
        self.open_node_as_endpoint(node, meta.kind, flags, mode)
    }

    fn list<'s>(
        &'s mut self,
        request: directory::list_request,
        request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, directory::list_response>, FailInvocation> {
        if let Some((mount, relative)) = self.current_external_mount()? {
            let anchor = self
                .root_anchors
                .get(&mount)
                .ok_or_else(|| fail(Errno::ENodev))?;
            let buffer_handle = request_resources
                .take(request.buffer)
                .ok_or_else(|| fail(Errno::EInval))?;
            let response = if relative.is_empty() {
                let endpoint = worker_endpoint(anchor);
                worker_list(
                    &endpoint,
                    request.offset,
                    request.requested_bytes,
                    buffer_handle,
                )?
            } else {
                let endpoint = worker_endpoint(anchor);
                let dir = worker_open_directory(
                    &endpoint,
                    &relative,
                    0,
                    walk_flags::DIRECTORY,
                    wait_worker_call,
                )?;
                let dir_endpoint = worker_endpoint(&dir);
                worker_list(
                    &dir_endpoint,
                    request.offset,
                    request.requested_bytes,
                    buffer_handle,
                )?
            };
            return Ok(MethodReply::new(response));
        }
        if let Some(metrics) = self.root_metrics {
            metrics.record_getdents();
        }
        // Record budget mirrors the kernel adapter: requested_bytes == 0
        // means "fill the maximum payload".
        let budget = if request.requested_bytes == 0 {
            65536
        } else {
            (request.requested_bytes as usize).min(65536)
        };
        let (page, _next, _truncated) = self
            .fs
            .entries_page(self.current, request.offset, budget)
            .map_err(fail)?;
        // The caller's grant is a hard bound: a record whose 16-byte header
        // plus NUL-terminated name would leave the window is not written, and
        // `next` advances only past the records that fit.  A page stops early
        // rather than failing, so a small buffer still reports progress.
        let window = request.requested_bytes.min(65_536) as usize;
        let mut produced = 0usize;
        let mut count = 0u64;
        for (name, _meta) in &page {
            let record = 16 + name.len() + 1;
            if produced + record > window {
                break;
            }
            produced += record;
            count += 1;
        }
        let next = request.offset + count;
        if produced == 0 {
            return Ok(MethodReply::new(directory::list_response {
                next,
                count,
                bytes: 0,
            }));
        }
        let handle = region_handle(self.region)?;
        servicekit::memory::with_region_write(handle, 0, produced, |out| {
            let mut cursor = 0usize;
            for (name, meta) in page.iter().take(count as usize) {
                // Record shape pinned by the kernel adapter: u64 inode, u32
                // inode-type, u32 name-bytes-with-NUL, name bytes + NUL.
                out[cursor..cursor + 8].copy_from_slice(&meta.node_id.to_le_bytes());
                cursor += 8;
                let type_word: u32 = match meta.kind {
                    FileKind::Regular => 0,
                    FileKind::Directory => 1,
                    FileKind::Symlink => 2,
                };
                out[cursor..cursor + 4].copy_from_slice(&type_word.to_le_bytes());
                cursor += 4;
                out[cursor..cursor + 4].copy_from_slice(&((name.len() + 1) as u32).to_le_bytes());
                cursor += 4;
                out[cursor..cursor + name.len()].copy_from_slice(name);
                cursor += name.len();
                out[cursor] = 0;
                cursor += 1;
            }
        })
        .map_err(|_| fail(Errno::EInval))?;
        Ok(MethodReply::new(directory::list_response {
            next,
            count,
            bytes: produced as u64,
        }))
    }

    fn stat<'s>(
        &'s mut self,
        _request: directory::stat_request,
    ) -> Result<MethodReply<'s, directory::stat_response>, FailInvocation> {
        if let Some((mount, relative)) = self.current_external_mount()? {
            let anchor = self
                .root_anchors
                .get(&mount)
                .ok_or_else(|| fail(Errno::ENodev))?;
            let endpoint = worker_endpoint(anchor);
            let value = if relative.is_empty() {
                worker_stat_directory(&endpoint)?
            } else {
                worker_stat_node(&endpoint, &relative, 0)?
            };
            return Ok(MethodReply::new(directory::stat_response { value }));
        }
        if let Some(metrics) = self.root_metrics {
            metrics.record_stat();
        }
        let meta = self.fs.metadata_of(self.current).map_err(fail)?;
        Ok(MethodReply::new(directory::stat_response {
            value: directory_stat(meta),
        }))
    }

    fn create<'s>(
        &'s mut self,
        request: directory::create_request<'_>,
    ) -> Result<MethodReply<'s, directory::create_response>, FailInvocation> {
        let path = strip_nul(request.path);
        let local_path = match self.resolve_path(path)? {
            ResolvedPath::External {
                mount, relative, ..
            } => {
                if relative.is_empty() {
                    return Err(fail(Errno::EExist));
                }
                let anchor = self
                    .root_anchors
                    .get(&mount)
                    .ok_or_else(|| fail(Errno::ENodev))?;
                let cloned = worker_clone_directory(anchor)?;
                let endpoint = worker_endpoint(&cloned);
                worker_create(&endpoint, &relative, request.mode, request.flags, |inv| {
                    self.wait_worker_call_pumping(inv)
                })?;
                return Ok(MethodReply::new(directory::create_response {}));
            }
            ResolvedPath::Local(local) => local,
        };
        let base = if self.external_scope.is_some() {
            self.root
        } else {
            self.current
        };
        let parent_meta = self.fs.metadata_of(base).map_err(fail)?;
        let parent_perms = naos_dac::NodePerms::new(
            parent_meta.uid,
            parent_meta.gid,
            parent_meta.permissions,
            true,
        );
        if let Err(err) = naos_dac::check_create(&self.caller_cred, &parent_perms, self.scope_flags) {
            return Err(FailInvocation::domain(-(err as i64)));
        }
        let created_id = if request.flags & CREATE_FLAG_DIRECTORY != 0 {
            self.fs
                .mkdir_scoped(self.root, base, &local_path)
                .map_err(fail)?
                .node_id
        } else {
            self.fs
                .create_scoped(self.root, base, &local_path, false)
                .map_err(fail)?
                .node_id
        };
        if self.caller_cred.euid != 0 || self.caller_cred.egid != 0 {
            let (uid, gid, mode) = naos_dac::new_node_ownership(
                &self.caller_cred,
                &parent_perms,
                request.mode as u32,
                request.flags & CREATE_FLAG_DIRECTORY != 0,
            );
            let _ = self.fs.set_metadata(
                created_id,
                1 | 8 | 16,
                mode & naos_dac::S_PERM_MASK,
                (0, 0),
                (0, 0),
                uid,
                gid,
            );
        }
        Ok(MethodReply::new(directory::create_response {}))
    }

    fn remove<'s>(
        &'s mut self,
        request: directory::remove_request<'_>,
    ) -> Result<MethodReply<'s, directory::remove_response>, FailInvocation> {
        let path = strip_nul(request.path);
        if terminal_component_is_dot(path) {
            return Err(fail(Errno::EInval));
        }
        let local_path = match self.resolve_path(path)? {
            ResolvedPath::External {
                mount, relative, ..
            } => {
                if relative.is_empty() {
                    return Err(fail(Errno::EBusy));
                }
                let anchor = self
                    .root_anchors
                    .get(&mount)
                    .ok_or_else(|| fail(Errno::ENodev))?;
                let cloned = worker_clone_directory(anchor)?;
                let endpoint = worker_endpoint(&cloned);
                worker_remove(&endpoint, &relative, request.mode, request.flags, |inv| {
                    self.wait_worker_call_pumping(inv)
                })?;
                return Ok(MethodReply::new(directory::remove_response {}));
            }
            ResolvedPath::Local(local) => local,
        };
        let base = if self.external_scope.is_some() {
            self.root
        } else {
            self.current
        };
        let parent_meta = self.fs.metadata_of(base).map_err(fail)?;
        let parent_perms = naos_dac::NodePerms::new(
            parent_meta.uid,
            parent_meta.gid,
            parent_meta.permissions,
            true,
        );
        if let Ok(target_node) = self.fs.lookup_scoped(self.root, base, &local_path, false) {
            if let Ok(target_meta) = self.fs.metadata_of(target_node) {
                let target_perms = naos_dac::NodePerms::new(
                    target_meta.uid,
                    target_meta.gid,
                    target_meta.permissions,
                    target_meta.kind == FileKind::Directory,
                );
                if let Err(err) = naos_dac::check_remove(
                    &self.caller_cred,
                    &parent_perms,
                    &target_perms,
                    self.scope_flags,
                ) {
                    return Err(FailInvocation::domain(-(err as i64)));
                }
            }
        }
        if request.flags & CREATE_FLAG_DIRECTORY != 0 {
            self.fs
                .rmdir_scoped(self.root, base, &local_path)
                .map_err(fail)?;
        } else {
            self.fs
                .unlink_scoped(self.root, base, &local_path)
                .map_err(fail)?;
        }
        Ok(MethodReply::new(directory::remove_response {}))
    }

    fn path<'s>(
        &'s mut self,
        _request: directory::path_request,
    ) -> Result<MethodReply<'s, directory::path_response<'s>>, FailInvocation> {
        let path = if let Some(scope) = &self.external_scope {
            path_relative_to_root(&scope.current_path, &scope.root_path)
        } else {
            self.fs
                .path_of(self.root, self.current)
                .unwrap_or_else(|| b"/".to_vec())
        };
        self.scratch = path;
        Ok(MethodReply::new(directory::path_response {
            path: &self.scratch,
        }))
    }

    fn access<'s>(
        &'s mut self,
        request: directory::access_request<'_>,
    ) -> Result<MethodReply<'s, directory::access_response>, FailInvocation> {
        let path = strip_nul(request.path);
        let local_path = match self.resolve_path(path)? {
            ResolvedPath::External {
                mount, relative, ..
            } => {
                let anchor = self
                    .root_anchors
                    .get(&mount)
                    .ok_or_else(|| fail(Errno::ENodev))?;
                let cloned = worker_clone_directory(anchor)?;
                let endpoint = worker_endpoint(&cloned);
                worker_access(&endpoint, &relative, request.mode)?;
                return Ok(MethodReply::new(directory::access_response {}));
            }
            ResolvedPath::Local(local) => local,
        };
        let base = if self.external_scope.is_some() {
            self.root
        } else {
            self.current
        };
        match self.fs.lookup_scoped(self.root, base, &local_path, true) {
            Ok(node) => {
                let meta = self.fs.metadata_of(node).map_err(fail)?;
                let node_perms = naos_dac::NodePerms::new(
                    meta.uid,
                    meta.gid,
                    meta.permissions,
                    meta.kind == FileKind::Directory,
                );
                if let Err(err) = naos_dac::check_access(
                    &self.caller_cred,
                    &node_perms,
                    request.mode as u32,
                    true,
                ) {
                    return Err(FailInvocation::domain(-(err as i64)));
                }
                Ok(MethodReply::new(directory::access_response {}))
            }
            Err(_) => Err(FailInvocation::domain(-Errno::EAccess.to_i32() as i64)),
        }
    }

    fn rename<'s>(
        &'s mut self,
        request: directory::rename_request<'_>,
    ) -> Result<MethodReply<'s, directory::rename_response>, FailInvocation> {
        let first = strip_nul(request.first);
        let second = strip_nul(request.second);
        let first_resolved = self.resolve_path(first)?;
        let second_resolved = self.resolve_path(second)?;
        match (first_resolved, second_resolved) {
            (
                ResolvedPath::External {
                    mount: first_mount,
                    relative: first_relative,
                    ..
                },
                ResolvedPath::External {
                    mount: second_mount,
                    relative: second_relative,
                    ..
                },
            ) => {
                if first_mount != second_mount
                    || first_relative.is_empty()
                    || second_relative.is_empty()
                {
                    return Err(fail(Errno::EXdev));
                }
                let anchor = self
                    .root_anchors
                    .get(&first_mount)
                    .ok_or_else(|| fail(Errno::ENodev))?;
                let cloned = worker_clone_directory(anchor)?;
                let endpoint = worker_endpoint(&cloned);
                worker_rename(&endpoint, &first_relative, &second_relative, |inv| {
                    self.wait_worker_call_pumping(inv)
                })?;
                return Ok(MethodReply::new(directory::rename_response {}));
            }
            (ResolvedPath::External { .. }, ResolvedPath::Local(_))
            | (ResolvedPath::Local(_), ResolvedPath::External { .. }) => {
                return Err(fail(Errno::EXdev));
            }
            (ResolvedPath::Local(first_local), ResolvedPath::Local(second_local)) => {
                let base = if self.external_scope.is_some() {
                    self.root
                } else {
                    self.current
                };
                self.fs
                    .rename_scoped(
                        self.root,
                        base,
                        &first_local,
                        self.root,
                        base,
                        &second_local,
                    )
                    .map_err(fail)?;
                Ok(MethodReply::new(directory::rename_response {}))
            }
        }
    }

    fn link<'s>(
        &'s mut self,
        request: directory::link_request<'_>,
    ) -> Result<MethodReply<'s, directory::link_response>, FailInvocation> {
        if self.mounted_system_root().is_some() {
            return Err(fail(Errno::EOpNotSupp));
        }
        let first = strip_nul(request.first);
        let second = strip_nul(request.second);
        self.fs
            .link_scoped(
                self.root,
                self.current,
                first,
                self.root,
                self.current,
                second,
            )
            .map_err(fail)?;
        Ok(MethodReply::new(directory::link_response {}))
    }

    fn symlink<'s>(
        &'s mut self,
        request: directory::symlink_request<'_>,
    ) -> Result<MethodReply<'s, directory::symlink_response>, FailInvocation> {
        // Wire order pinned by the kernel adapter: first = link content,
        // second = path of the new link.
        let target = strip_nul(request.first);
        let link_path = strip_nul(request.second);
        let local_path = match self.resolve_path(link_path)? {
            ResolvedPath::External { mount, relative, .. } => {
                if relative.is_empty() {
                    return Err(fail(Errno::EExist));
                }
                let anchor = self
                    .root_anchors
                    .get(&mount)
                    .ok_or_else(|| fail(Errno::ENodev))?;
                let endpoint = worker_endpoint(anchor);
                worker_symlink(&endpoint, target, &relative, |inv| {
                    self.wait_worker_call_pumping(inv)
                })?;
                return Ok(MethodReply::new(directory::symlink_response {}));
            }
            ResolvedPath::Local(local) => local,
        };
        self.fs
            .symlink_scoped(self.root, self.current, target, &local_path)
            .map_err(fail)?;
        Ok(MethodReply::new(directory::symlink_response {}))
    }

    fn readlink<'s>(
        &'s mut self,
        request: directory::readlink_request<'_>,
    ) -> Result<MethodReply<'s, directory::readlink_response<'s>>, FailInvocation> {
        let path = strip_nul(request.path);
        match self.resolve_path(path)? {
            ResolvedPath::External { mount, relative, .. } => {
                let anchor = self
                    .root_anchors
                    .get(&mount)
                    .ok_or_else(|| fail(Errno::ENodev))?;
                let endpoint = worker_endpoint(anchor);
                self.scratch = worker_readlink(&endpoint, &relative)?;
                return Ok(MethodReply::new(directory::readlink_response {
                    target: &self.scratch,
                }));
            }
            ResolvedPath::Local(path) => {
                let node = self
                    .fs
                    .lookup_scoped(self.root, self.current, &path, false)
                    .map_err(fail)?;
                self.scratch.resize(crate::backend::MAX_PATH_BYTES + 1, 0);
                let len = self.fs.read_target(node, &mut self.scratch).map_err(fail)?;
                self.scratch.truncate(len);
                Ok(MethodReply::new(directory::readlink_response {
                    target: &self.scratch,
                }))
            }
        }
    }

    fn set_current<'s>(
        &'s mut self,
        _request: directory::set_current_request,
    ) -> Result<MethodReply<'s, directory::set_current_response>, FailInvocation> {
        // Frozen compatibility no-op (USERSPACE_FILESYSTEM_ADR §5.3.4):
        // mlibc owns cwd state in userland.
        Err(FailInvocation::domain(-95)) // -ENOTSUP
    }

    fn set_root<'s>(
        &'s mut self,
        _request: directory::set_root_request,
    ) -> Result<MethodReply<'s, directory::set_root_response>, FailInvocation> {
        Err(FailInvocation::domain(-95)) // -ENOTSUP
    }

    fn clone_binding<'s>(
        &'s mut self,
        _request: directory::clone_binding_request,
    ) -> Result<MethodReply<'s, directory::clone_binding_response>, FailInvocation> {
        let (slot, resources) = if let Some(scope) = self.external_scope.clone() {
            self.spawn_external_directory(scope.root_path, scope.current_path)?
        } else {
            self.spawn_endpoint(Binding::Directory {
                mount: self.mount,
                root: self.root,
                current: self.current,
            })?
        };
        Ok(MethodReply::with_resources(
            directory::clone_binding_response { directory: slot },
            resources,
        ))
    }

    fn clone_scoped<'s>(
        &'s mut self,
        request: directory::clone_scoped_request,
    ) -> Result<MethodReply<'s, directory::clone_scoped_response>, FailInvocation> {
        if request.scope_flags & !7 != 0 {
            return Err(fail(Errno::EInval));
        }
        let confined = (request.scope_flags & naos_dac::DIR_SCOPE_CONFINED) != 0;
        let (slot, resources) = if let Some(scope) = self.external_scope.clone() {
            let new_root = if confined {
                scope.current_path.clone()
            } else {
                scope.root_path
            };
            self.spawn_external_directory(new_root, scope.current_path)?
        } else {
            let new_root = if confined { self.current } else { self.root };
            self.spawn_endpoint(Binding::Directory {
                mount: self.mount,
                root: new_root,
                current: self.current,
            })?
        };
        Ok(MethodReply::with_resources(
            directory::clone_scoped_response { directory: slot },
            resources,
        ))
    }

    fn stat_node<'s>(
        &'s mut self,
        request: directory::stat_node_request<'_>,
    ) -> Result<MethodReply<'s, directory::stat_node_response>, FailInvocation> {
        if request.flags & !LOOKUP_NOFOLLOW != 0 {
            return Err(fail(Errno::EInval));
        }
        let path = strip_nul(request.path);
        let local_path = match self.resolve_path(path)? {
            ResolvedPath::External {
                mount, relative, ..
            } => {
                let anchor = self
                    .root_anchors
                    .get(&mount)
                    .ok_or_else(|| fail(Errno::ENodev))?;
                let endpoint = worker_endpoint(anchor);
                let value = if relative.is_empty() {
                    worker_stat_directory(&endpoint)?
                } else {
                    worker_stat_node(&endpoint, &relative, request.flags)?
                };
                return Ok(MethodReply::new(directory::stat_node_response { value }));
            }
            ResolvedPath::Local(local) => local,
        };
        if let Some(metrics) = self.root_metrics {
            metrics.record_stat();
        }
        let follow_final = request.flags & LOOKUP_NOFOLLOW == 0;
        let base = if self.external_scope.is_some() {
            self.root
        } else {
            self.current
        };
        // Dangling symlinks report themselves under NOFOLLOW because the
        // final component resolves without following it.
        let node = self
            .fs
            .lookup_scoped(self.root, base, &local_path, follow_final)
            .map_err(fail)?;
        let meta = self.fs.metadata_of(node).map_err(fail)?;
        Ok(MethodReply::new(directory::stat_node_response {
            value: directory_stat(meta),
        }))
    }

    fn set_metadata<'s>(
        &'s mut self,
        request: directory::set_metadata_request<'_>,
    ) -> Result<MethodReply<'s, directory::set_metadata_response>, FailInvocation> {
        if request.flags & !LOOKUP_NOFOLLOW != 0 {
            return Err(fail(Errno::EInval));
        }
        let path = strip_nul(request.path);
        match self.resolve_path(path)? {
            ResolvedPath::External {
                mount, relative, ..
            } => {
                let anchor = self
                    .root_anchors
                    .get(&mount)
                    .ok_or_else(|| fail(Errno::ENodev))?;
                let endpoint = worker_endpoint(anchor);
                let mut wire = [0u8; 8192];
                let path = if relative.is_empty() {
                    b".".as_slice()
                } else {
                    &relative
                };
                let value = directory::set_metadata_request {
                    flags: request.flags,
                    update: request.update,
                    path_size: path.len() as u64,
                    path,
                };
                let mut invocation = directory::submit_set_metadata(
                    &endpoint,
                    &value,
                    ResourceTransferBuilder::new(),
                    &mut wire,
                    0,
                )
                .map_err(worker_call_failure)?;
                wait_worker_call(&invocation)?;
                directory::take_set_metadata(&mut invocation, &mut [0u8; 64])
                    .map_err(worker_call_failure)?;
            }
            ResolvedPath::Local(local_path) => {
                let base = if self.external_scope.is_some() {
                    self.root
                } else {
                    self.current
                };
                let node = self
                    .fs
                    .lookup_scoped(
                        self.root,
                        base,
                        &local_path,
                        request.flags & LOOKUP_NOFOLLOW == 0,
                    )
                    .map_err(fail)?;
                let u = request.update;
                let meta = self.fs.metadata_of(node).map_err(fail)?;
                let node_perms = naos_dac::NodePerms::new(
                    meta.uid,
                    meta.gid,
                    meta.permissions,
                    meta.kind == FileKind::Directory,
                );
                let mut eff_mode = u.mode;
                let mut eff_uid = u.uid;
                let mut eff_gid = u.gid;
                if u.mask & 1 != 0 {
                    eff_mode = naos_dac::check_chmod(
                        &self.caller_cred,
                        &node_perms,
                        u.mode,
                        self.scope_flags,
                    )
                    .map_err(|e| FailInvocation::domain(-(e as i64)))?
                        & naos_dac::S_PERM_MASK;
                }
                if u.mask & 24 != 0 {
                    let (nu, ng, nm) = naos_dac::check_chown(
                        &self.caller_cred,
                        &node_perms,
                        if u.mask & 8 != 0 { Some(u.uid) } else { None },
                        if u.mask & 16 != 0 { Some(u.gid) } else { None },
                        self.scope_flags,
                    )
                    .map_err(|e| FailInvocation::domain(-(e as i64)))?;
                    eff_uid = nu;
                    eff_gid = ng;
                    if u.mask & 1 == 0 {
                        eff_mode = nm & naos_dac::S_PERM_MASK;
                    }
                }
                self.fs
                    .set_metadata(
                        node,
                        u.mask,
                        eff_mode,
                        (u.access_seconds, u.access_nanoseconds),
                        (u.modify_seconds, u.modify_nanoseconds),
                        eff_uid,
                        eff_gid,
                    )
                    .map_err(fail)?;
            }
        }
        Ok(MethodReply::new(directory::set_metadata_response {}))
    }

    fn sync<'s>(
        &'s mut self,
        _request: directory::sync_request,
    ) -> Result<MethodReply<'s, directory::sync_response>, FailInvocation> {
        if let Some((mount, _)) = self.current_external_mount()? {
            let anchor = self
                .root_anchors
                .get(&mount)
                .ok_or_else(|| fail(Errno::ENodev))?;
            let endpoint = worker_endpoint(anchor);
            worker_sync(&endpoint)?;
            return Ok(MethodReply::new(directory::sync_response {}));
        }
        // RAM backend: success without durability (documented §5.3.6).
        Ok(MethodReply::new(directory::sync_response {}))
    }

    fn rename_at<'s>(
        &'s mut self,
        request: directory::rename_at_request<'_>,
        request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, directory::rename_at_response>, FailInvocation> {
        if request.flags != 0 {
            return Err(fail(Errno::EInval));
        }
        if self.mounted_system_root().is_some() || self.external_scope.is_some() {
            self.error_metrics_enabled.set(false);
            let first = strip_nul(request.first);
            let second = strip_nul(request.second);
            let new_parent_raw = request_resources
                .get(request.new_parent)
                .ok_or_else(|| fail(Errno::EInval))?
                .get();
            let new_parent_scope = if let Some(Entry {
                binding: Binding::ExternalDirectory { scope_id, .. },
                ..
            }) = self.entries.get(&new_parent_raw)
            {
                self.external_directories.get(scope_id).cloned()
            } else if let Ok(object_id) = naos_idl::object_id(new_parent_raw) {
                self.external_clients.get(&object_id).cloned()
            } else {
                None
            };
            let first_resolved = self.resolve_path(first)?;
            let second_resolved = self.resolve_path_from(new_parent_scope.as_ref(), second)?;
            match (first_resolved, second_resolved) {
                (
                    ResolvedPath::External {
                        mount: first_mount,
                        relative: first_relative,
                        ..
                    },
                    ResolvedPath::External {
                        mount: second_mount,
                        relative: second_relative,
                        ..
                    },
                ) => {
                    if first_mount != second_mount
                        || first_relative.is_empty()
                        || second_relative.is_empty()
                    {
                        return Err(fail(Errno::EXdev));
                    }
                    let anchor = self
                        .root_anchors
                        .get(&first_mount)
                        .ok_or_else(|| fail(Errno::ENodev))?;
                    let cloned = worker_clone_directory(anchor)?;
                    let endpoint = worker_endpoint(&cloned);
                    worker_rename(&endpoint, &first_relative, &second_relative, |inv| {
                        self.wait_worker_call_pumping(inv)
                    })?;
                    return Ok(MethodReply::new(directory::rename_at_response {}));
                }
                (ResolvedPath::External { .. }, ResolvedPath::Local(_))
                | (ResolvedPath::Local(_), ResolvedPath::External { .. }) => {
                    return Err(fail(Errno::EXdev));
                }
                (ResolvedPath::Local(_), ResolvedPath::Local(_)) => {}
            }
        }
        run_pair_method(
            self.fs,
            self.topology,
            self.entries,
            self.clients,
            (self.mount, self.root, self.current),
            PairOperation::Rename,
            strip_nul(request.first),
            strip_nul(request.second),
            request.flags,
            request.new_parent,
            request_resources,
        )?;
        Ok(MethodReply::new(directory::rename_at_response {}))
    }

    fn link_at<'s>(
        &'s mut self,
        request: directory::link_at_request<'_>,
        request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, directory::link_at_response>, FailInvocation> {
        if self.mounted_system_root().is_some() || self.external_scope.is_some() {
            self.error_metrics_enabled.set(false);
            let first = strip_nul(request.first);
            let second = strip_nul(request.second);
            let new_parent_raw = request_resources
                .get(request.new_parent)
                .ok_or_else(|| fail(Errno::EInval))?
                .get();
            let new_parent_scope = if let Some(Entry {
                binding: Binding::ExternalDirectory { scope_id, .. },
                ..
            }) = self.entries.get(&new_parent_raw)
            {
                self.external_directories.get(scope_id).cloned()
            } else if let Ok(object_id) = naos_idl::object_id(new_parent_raw) {
                self.external_clients.get(&object_id).cloned()
            } else {
                None
            };
            let first_resolved = self.resolve_path(first)?;
            let second_resolved = self.resolve_path_from(new_parent_scope.as_ref(), second)?;
            match (first_resolved, second_resolved) {
                (
                    ResolvedPath::External {
                        mount: first_mount,
                        relative: first_relative,
                        ..
                    },
                    ResolvedPath::External {
                        mount: second_mount,
                        relative: second_relative,
                        ..
                    },
                ) => {
                    if first_mount != second_mount
                        || first_relative.is_empty()
                        || second_relative.is_empty()
                    {
                        return Err(fail(Errno::EXdev));
                    }
                    let anchor = self
                        .root_anchors
                        .get(&first_mount)
                        .ok_or_else(|| fail(Errno::ENodev))?;
                    let cloned = worker_clone_directory(anchor)?;
                    let endpoint = worker_endpoint(&cloned);
                    worker_link(&endpoint, &first_relative, &second_relative, |inv| {
                        self.wait_worker_call_pumping(inv)
                    })?;
                    return Ok(MethodReply::new(directory::link_at_response {}));
                }
                (ResolvedPath::External { .. }, ResolvedPath::Local(_))
                | (ResolvedPath::Local(_), ResolvedPath::External { .. }) => {
                    return Err(fail(Errno::EXdev));
                }
                (ResolvedPath::Local(_), ResolvedPath::Local(_)) => {}
            }
        }
        run_pair_method(
            self.fs,
            self.topology,
            self.entries,
            self.clients,
            (self.mount, self.root, self.current),
            PairOperation::Link,
            strip_nul(request.first),
            strip_nul(request.second),
            request.flags,
            request.new_parent,
            request_resources,
        )?;
        Ok(MethodReply::new(directory::link_at_response {}))
    }
}

// ---------------------------------------------------------------------------
// File handler
// ---------------------------------------------------------------------------
struct FileContext<'a> {
    fs: &'a mut RamFs,
    mount: u64,
    fd: u64,
    mode: u64,
    locks: &'a mut LockTable,
    pending_lock_grants: &'a mut Vec<Grant>,
    regions: &'a mut servicekit::session_region::RegisteredRegionTable,
    region: Option<sys::Handle>,
    caller_pid: u64,
    caller_cred: naos_dac::Credentials,
    process_io: &'a mut ProcessIoTable,
    root_metrics: Option<&'a RootMountMetrics>,
}

impl FileContext<'_> {
    fn record_read(&mut self, bytes: usize) {
        self.process_io.record_read(self.caller_pid, bytes as u64);
        if let Some(metrics) = self.root_metrics {
            metrics.record_read_bytes(bytes);
        }
    }

    fn record_write(&mut self, bytes: usize) {
        self.process_io.record_write(self.caller_pid, bytes as u64);
        if let Some(metrics) = self.root_metrics {
            metrics.record_write_bytes(bytes);
        }
    }

    fn require_readable(&self) -> Result<(), FailInvocation> {
        if self.mode & open_mode::READ != 0 {
            Ok(())
        } else {
            Err(FailInvocation::domain(-Errno::EBadf.to_i32() as i64))
        }
    }

    fn require_writable(&self) -> Result<(), FailInvocation> {
        if self.mode & open_mode::WRITE != 0 {
            Ok(())
        } else {
            Err(FailInvocation::domain(-Errno::EBadf.to_i32() as i64))
        }
    }
}

impl FileHandler for FileContext<'_> {
    fn on_handler_failure(&mut self) {
        if let Some(metrics) = self.root_metrics {
            metrics.record_error();
        }
    }

    fn set_metadata<'s>(
        &'s mut self,
        request: file::set_metadata_request,
    ) -> Result<MethodReply<'s, file::set_metadata_response>, FailInvocation> {
        let meta = self.fs.fstat(self.fd).map_err(fail)?;
        let id = meta.node_id;
        let u = request.update;
        let node_perms = naos_dac::NodePerms::new(
            meta.uid,
            meta.gid,
            meta.permissions,
            meta.kind == FileKind::Directory,
        );
        let mut eff_mode = u.mode;
        let mut eff_uid = u.uid;
        let mut eff_gid = u.gid;
        if u.mask & 1 != 0 {
            eff_mode = naos_dac::check_chmod(&self.caller_cred, &node_perms, u.mode, 0)
                .map_err(|e| FailInvocation::domain(-(e as i64)))?
                & naos_dac::S_PERM_MASK;
        }
        if u.mask & 24 != 0 {
            let (nu, ng, _) = naos_dac::check_chown(
                &self.caller_cred,
                &node_perms,
                if u.mask & 8 != 0 { Some(u.uid) } else { None },
                if u.mask & 16 != 0 { Some(u.gid) } else { None },
                0,
            )
            .map_err(|e| FailInvocation::domain(-(e as i64)))?;
            eff_uid = nu;
            eff_gid = ng;
        }
        self.fs
            .set_metadata(
                id,
                u.mask,
                eff_mode,
                (u.access_seconds, u.access_nanoseconds),
                (u.modify_seconds, u.modify_nanoseconds),
                eff_uid,
                eff_gid,
            )
            .map_err(fail)?;
        Ok(MethodReply::new(file::set_metadata_response {}))
    }

    fn flock<'s>(
        &'s mut self,
        request: file::flock_request,
    ) -> Result<MethodReply<'s, file::flock_response>, FailInvocation> {
        if request.flags & !1 != 0 || !matches!(request.operation, 1..=3) {
            return Err(fail(Errno::EInval));
        }
        let metadata = self.fs.fstat(self.fd).map_err(fail)?;
        let key = LockKey::new(self.mount, metadata.node_id);
        let session = file_lock_session(self.mount, self.fd);
        let nonblock = request.flags & 1 != 0;
        let outcome = match request.operation {
            1 => Some(self.locks.acquire(
                key,
                session,
                LockMode::Shared,
                nonblock,
                0,
            )),
            2 => Some(self.locks.acquire(
                key,
                session,
                LockMode::Exclusive,
                nonblock,
                0,
            )),
            3 => {
                self.pending_lock_grants
                    .extend(self.locks.unlock(key, session));
                None
            }
            _ => return Err(fail(Errno::EInval)),
        };
        self.pending_lock_grants.extend(self.locks.take_grants());
        match outcome {
            None | Some(AcquireOutcome::Acquired) => {
                Ok(MethodReply::new(file::flock_response {}))
            }
            Some(AcquireOutcome::WouldBlock | AcquireOutcome::Queued { .. }) => {
                Err(FailInvocation::domain(-11))
            }
        }
    }

    fn pread<'s>(
        &'s mut self,
        request: file::pread_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::pread_response>, FailInvocation> {
        if let Some(metrics) = self.root_metrics {
            metrics.record_read_request();
        }
        self.require_readable()?;
        let bytes = bulk_transfer_bytes(request.size)?;
        if bytes == 0 {
            return Ok(MethodReply::new(file::pread_response { count: 0 }));
        }
        let handle = match region_handle(self.region) {
            Ok(handle) => handle,
            Err(error) => {
                log::warn!("pread request missing its transferred memory region");
                return Err(error);
            }
        };
        let count = match servicekit::memory::with_region_write(handle, 0, bytes, |out| {
            self.fs.pread(self.fd, request.offset.max(0) as u64, out)
        }) {
            Ok(Ok(count)) => count,
            Ok(Err(error)) => {
                log::warn!(
                    "pread backend failed fd={} offset={} bytes={} error={:?}",
                    self.fd,
                    request.offset,
                    bytes,
                    error
                );
                return Err(fail(error));
            }
            Err(error) => {
                log::warn!(
                    "pread could not map transferred memory region fd={} offset={} bytes={} error={:?}",
                    self.fd,
                    request.offset,
                    bytes,
                    error
                );
                return Err(fail(Errno::EInval));
            }
        };
        self.record_read(count);
        Ok(MethodReply::new(file::pread_response {
            count: count as u64,
        }))
    }

    fn pwrite<'s>(
        &'s mut self,
        request: file::pwrite_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::pwrite_response>, FailInvocation> {
        if let Some(metrics) = self.root_metrics {
            metrics.record_write_request();
        }
        self.require_writable()?;
        let bytes = bulk_transfer_bytes(request.size)?;
        if bytes == 0 {
            return Ok(MethodReply::new(file::pwrite_response { count: 0 }));
        }
        let handle = region_handle(self.region)?;
        let count = servicekit::memory::with_region_read(handle, 0, bytes, |data| {
            self.fs.pwrite(self.fd, request.offset.max(0) as u64, data)
        })
        .map_err(|_| fail(Errno::EInval))?
        .map_err(fail)?;
        self.record_write(count);
        Ok(MethodReply::new(file::pwrite_response {
            count: count as u64,
        }))
    }

    fn register_region<'s>(
        &'s mut self,
        request: file::register_region_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::register_region_response>, FailInvocation> {
        let size = usize::try_from(request.size).map_err(|_| fail(Errno::EInval))?;
        let handle = region_handle(self.region)?;
        let region_id = self
            .regions
            .register_from_raw_handle(handle, size, request.rights)
            .map_err(|err| {
                use servicekit::session_region::RegionError;
                match err {
                    RegionError::InvalidArgument | RegionError::Memory(_) => fail(Errno::EInval),
                    RegionError::AccessDenied => fail(Errno::EAccess),
                    RegionError::NotFound => fail(Errno::ENoent),
                    RegionError::QuotaExceeded => fail(Errno::ENomem),
                }
            })?;
        Ok(MethodReply::new(file::register_region_response { region_id }))
    }

    fn unregister_region<'s>(
        &'s mut self,
        request: file::unregister_region_request,
    ) -> Result<MethodReply<'s, file::unregister_region_response>, FailInvocation> {
        self.regions
            .unregister(request.region_id)
            .map_err(|_| fail(Errno::ENoent))?;
        Ok(MethodReply::new(file::unregister_region_response {}))
    }

    fn pread_registered<'s>(
        &'s mut self,
        request: file::pread_registered_request,
    ) -> Result<MethodReply<'s, file::pread_registered_response>, FailInvocation> {
        if let Some(metrics) = self.root_metrics {
            metrics.record_read_request();
        }
        self.require_readable()?;
        let bytes = bulk_transfer_bytes(request.size)?;
        if bytes == 0 {
            return Ok(MethodReply::new(file::pread_registered_response { count: 0 }));
        }
        const FILE_REGISTERED_USE_CURSOR: u64 = 1 << 1;
        let use_cursor = (request.flags & FILE_REGISTERED_USE_CURSOR) != 0;
        let region = self
            .regions
            .get(request.region_id)
            .map_err(|_| fail(Errno::ENoent))?;
        let count = region
            .with_write_slice(request.region_offset, bytes, |out| {
                if use_cursor {
                    self.fs.read(self.fd, out)
                } else {
                    self.fs.pread(self.fd, request.offset.max(0) as u64, out)
                }
            })
            .map_err(|err| {
                use servicekit::session_region::RegionError;
                match err {
                    RegionError::AccessDenied => fail(Errno::EAccess),
                    _ => fail(Errno::EInval),
                }
            })?
            .map_err(fail)?;
        self.record_read(count);
        Ok(MethodReply::new(file::pread_registered_response {
            count: count as u64,
        }))
    }

    fn pwrite_registered<'s>(
        &'s mut self,
        request: file::pwrite_registered_request,
    ) -> Result<MethodReply<'s, file::pwrite_registered_response>, FailInvocation> {
        if let Some(metrics) = self.root_metrics {
            metrics.record_write_request();
        }
        self.require_writable()?;
        let bytes = bulk_transfer_bytes(request.size)?;
        if bytes == 0 {
            return Ok(MethodReply::new(file::pwrite_registered_response { count: 0 }));
        }
        const FILE_REGISTERED_USE_CURSOR: u64 = 1 << 1;
        let use_cursor = (request.flags & FILE_REGISTERED_USE_CURSOR) != 0;
        let region = self
            .regions
            .get(request.region_id)
            .map_err(|_| fail(Errno::ENoent))?;
        let count = region
            .with_read_slice(request.region_offset, bytes, |data| {
                if use_cursor {
                    self.fs.write(self.fd, data)
                } else {
                    self.fs.pwrite(self.fd, request.offset.max(0) as u64, data)
                }
            })
            .map_err(|err| {
                use servicekit::session_region::RegionError;
                match err {
                    RegionError::AccessDenied => fail(Errno::EAccess),
                    _ => fail(Errno::EInval),
                }
            })?
            .map_err(fail)?;
        self.record_write(count);
        Ok(MethodReply::new(file::pwrite_registered_response {
            count: count as u64,
        }))
    }

    fn seek<'s>(
        &'s mut self,
        request: file::seek_request,
    ) -> Result<MethodReply<'s, file::seek_response>, FailInvocation> {
        // Wire codes follow mlibc/Rust NaOS protocol constants: 0=current,
        // 1=begin, 2=end (not the libc SEEK_* values themselves).
        let position = match request.whence {
            0 => crate::backend::SeekFrom::Current(request.offset),
            1 => crate::backend::SeekFrom::Set(request.offset),
            2 => crate::backend::SeekFrom::End(request.offset),
            _ => return Err(fail(Errno::EInval)),
        };
        let offset = self.fs.seek(self.fd, position).map_err(fail)?;
        Ok(MethodReply::new(file::seek_response {
            offset: offset as i64,
        }))
    }

    fn stat<'s>(
        &'s mut self,
        _request: file::stat_request,
    ) -> Result<MethodReply<'s, file::stat_response>, FailInvocation> {
        if let Some(metrics) = self.root_metrics {
            metrics.record_stat();
        }
        let meta = self.fs.fstat(self.fd).map_err(fail)?;
        Ok(MethodReply::new(file::stat_response {
            value: file_stat(meta),
        }))
    }

    fn sync<'s>(
        &'s mut self,
        _request: file::sync_request,
    ) -> Result<MethodReply<'s, file::sync_response>, FailInvocation> {
        Ok(MethodReply::new(file::sync_response {}))
    }

    fn truncate<'s>(
        &'s mut self,
        request: file::truncate_request,
    ) -> Result<MethodReply<'s, file::truncate_response>, FailInvocation> {
        self.require_writable()?;
        self.fs.ftruncate(self.fd, request.length).map_err(fail)?;
        Ok(MethodReply::new(file::truncate_response {}))
    }

    fn allocate<'s>(
        &'s mut self,
        _request: file::allocate_request,
    ) -> Result<MethodReply<'s, file::allocate_response>, FailInvocation> {
        // Storage is already materialized in RAM; nothing to reserve.
        Ok(MethodReply::new(file::allocate_response {}))
    }

    fn get_flags<'s>(
        &'s mut self,
        _request: file::get_flags_request,
    ) -> Result<MethodReply<'s, file::get_flags_response>, FailInvocation> {
        Ok(MethodReply::new(file::get_flags_response {
            flags: self.mode,
        }))
    }

    fn set_flags<'s>(
        &'s mut self,
        request: file::set_flags_request,
    ) -> Result<MethodReply<'s, file::set_flags_response>, FailInvocation> {
        self.mode = request.flags;
        Ok(MethodReply::new(file::set_flags_response {}))
    }

    fn device_control<'s>(
        &'s mut self,
        _request: file::device_control_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::device_control_response>, FailInvocation> {
        Err(FailInvocation::domain(-25)) // -ENOTTY
    }

    fn read<'s>(
        &'s mut self,
        request: file::read_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::read_response>, FailInvocation> {
        if let Some(metrics) = self.root_metrics {
            metrics.record_read_request();
        }
        self.require_readable()?;
        let bytes = bulk_transfer_bytes(request.size)?;
        if bytes == 0 {
            return Ok(MethodReply::new(file::read_response { count: 0 }));
        }
        let handle = region_handle(self.region)?;
        let count = servicekit::memory::with_region_write(handle, 0, bytes, |out| {
            self.fs.read(self.fd, out)
        })
        .map_err(|_| fail(Errno::EInval))?
        .map_err(fail)?;
        self.record_read(count);
        Ok(MethodReply::new(file::read_response {
            count: count as u64,
        }))
    }

    fn write<'s>(
        &'s mut self,
        request: file::write_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::write_response>, FailInvocation> {
        if let Some(metrics) = self.root_metrics {
            metrics.record_write_request();
        }
        self.require_writable()?;
        let bytes = bulk_transfer_bytes(request.size)?;
        if bytes == 0 {
            return Ok(MethodReply::new(file::write_response { count: 0 }));
        }
        let handle = region_handle(self.region)?;
        let append = self.mode & open_mode::APPEND != 0;
        let count = servicekit::memory::with_region_read(handle, 0, bytes, |data| {
            if append {
                let size = self.fs.fstat(self.fd)?.size;
                let count = self.fs.pwrite(self.fd, size, data)?;
                let _ = self.fs.seek(
                    self.fd,
                    crate::backend::SeekFrom::Set((size + count as u64) as i64),
                );
                return Ok(count);
            }
            self.fs.write(self.fd, data)
        })
        .map_err(|_| fail(Errno::EInval))?
        .map_err(fail)?;
        self.record_write(count);
        Ok(MethodReply::new(file::write_response {
            count: count as u64,
        }))
    }

    fn preadv<'s>(
        &'s mut self,
        request: file::preadv_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::preadv_response>, FailInvocation> {
        if let Some(metrics) = self.root_metrics {
            metrics.record_read_request();
        }
        self.require_readable()?;
        let bytes = bulk_transfer_bytes(request.size)?;
        if bytes == 0 {
            return Ok(MethodReply::new(file::preadv_response { count: 0 }));
        }
        let handle = region_handle(self.region)?;
        let segments = request.layout.segment_count as usize;
        let count = servicekit::memory::with_region_write(handle, 0, bytes, |out| {
            let mut offset = request.offset.max(0) as u64;
            let mut total = 0usize;
            let mut cursor = 0usize;
            for length in request.layout.lengths.iter().take(segments) {
                let length = *length as usize;
                let remaining = out.len() - cursor;
                if remaining == 0 || length > remaining {
                    break;
                }
                let read = self
                    .fs
                    .pread(self.fd, offset, &mut out[cursor..cursor + length])?;
                if read == 0 {
                    break;
                }
                total += read;
                offset += read as u64;
                cursor += length;
            }
            Ok::<usize, Errno>(total)
        })
        .map_err(|_| fail(Errno::EInval))?
        .map_err(fail)?;
        self.record_read(count);
        Ok(MethodReply::new(file::preadv_response {
            count: count as u64,
        }))
    }

    fn pwritev<'s>(
        &'s mut self,
        request: file::pwritev_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::pwritev_response>, FailInvocation> {
        if let Some(metrics) = self.root_metrics {
            metrics.record_write_request();
        }
        self.require_writable()?;
        let bytes = bulk_transfer_bytes(request.size)?;
        if bytes == 0 {
            return Ok(MethodReply::new(file::pwritev_response { count: 0 }));
        }
        let handle = region_handle(self.region)?;
        let segments = request.layout.segment_count as usize;
        let count = servicekit::memory::with_region_read(handle, 0, bytes, |data| {
            let mut offset = request.offset.max(0) as u64;
            let mut total = 0usize;
            let mut cursor = 0usize;
            for length in request.layout.lengths.iter().take(segments) {
                let end = cursor.saturating_add(*length as usize).min(data.len());
                if cursor >= end {
                    break;
                }
                let written = self.fs.pwrite(self.fd, offset, &data[cursor..end])?;
                total += written;
                offset += written as u64;
                cursor = end;
            }
            Ok::<usize, Errno>(total)
        })
        .map_err(|_| fail(Errno::EInval))?
        .map_err(fail)?;
        self.record_write(count);
        Ok(MethodReply::new(file::pwritev_response {
            count: count as u64,
        }))
    }

    fn readv<'s>(
        &'s mut self,
        request: file::readv_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::readv_response>, FailInvocation> {
        if let Some(metrics) = self.root_metrics {
            metrics.record_read_request();
        }
        self.require_readable()?;
        let bytes = bulk_transfer_bytes(request.size)?;
        if bytes == 0 {
            return Ok(MethodReply::new(file::readv_response { count: 0 }));
        }
        let handle = region_handle(self.region)?;
        let segments = request.layout.segment_count as usize;
        let count = servicekit::memory::with_region_write(handle, 0, bytes, |out| {
            let mut total = 0usize;
            let mut cursor = 0usize;
            for length in request.layout.lengths.iter().take(segments) {
                let length = *length as usize;
                let remaining = out.len() - cursor;
                if remaining == 0 || length > remaining {
                    break;
                }
                let read = self.fs.read(self.fd, &mut out[cursor..cursor + length])?;
                if read == 0 {
                    break;
                }
                total += read;
                cursor += length;
            }
            Ok::<usize, Errno>(total)
        })
        .map_err(|_| fail(Errno::EInval))?
        .map_err(fail)?;
        self.record_read(count);
        Ok(MethodReply::new(file::readv_response {
            count: count as u64,
        }))
    }

    fn writev<'s>(
        &'s mut self,
        request: file::writev_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::writev_response>, FailInvocation> {
        if let Some(metrics) = self.root_metrics {
            metrics.record_write_request();
        }
        self.require_writable()?;
        let bytes = bulk_transfer_bytes(request.size)?;
        if bytes == 0 {
            return Ok(MethodReply::new(file::writev_response { count: 0 }));
        }
        let handle = region_handle(self.region)?;
        let segments = request.layout.segment_count as usize;
        let count = servicekit::memory::with_region_read(handle, 0, bytes, |data| {
            let mut total = 0usize;
            let mut cursor = 0usize;
            for length in request.layout.lengths.iter().take(segments) {
                let end = cursor.saturating_add(*length as usize).min(data.len());
                if cursor >= end {
                    break;
                }
                let written = self.fs.write(self.fd, &data[cursor..end])?;
                total += written;
                cursor = end;
            }
            Ok::<usize, Errno>(total)
        })
        .map_err(|_| fail(Errno::EInval))?
        .map_err(fail)?;
        self.record_write(count);
        Ok(MethodReply::new(file::writev_response {
            count: count as u64,
        }))
    }

    fn materialize<'s>(
        &'s mut self,
        _request: file::materialize_request,
    ) -> Result<MethodReply<'s, file::materialize_response>, FailInvocation> {
        // Admission linearization point: the snapshot is immutable from here
        // on (USERSPACE_FILESYSTEM_ADR §5.4).
        let metadata = self.fs.fstat(self.fd).map_err(fail)?;
        if metadata.size == 0 {
            // Zero-length MemoryObjects are unrepresentable in the kernel
            // contract (memory_create rejects size 0); surface that instead
            // of pretending success.
            return Err(fail(Errno::EInval));
        }
        if metadata.size > sys::MEMORY_OBJECT_MAX_BYTES {
            return Err(FailInvocation::domain(-Errno::EFbig.to_i32() as i64));
        }
        let (snapshot, generation) = self.fs.snapshot_with_generation(self.fd).map_err(fail)?;
        if snapshot.len() as u64 != metadata.size {
            return Err(fail(Errno::EIo));
        }
        let length = snapshot.len() as u64;
        let object =
            crate::mobj::create_and_fill_read_only(&snapshot).map_err(|_| fail(Errno::EIo))?;
        let mut resources: ResourceTransferBuilder<'static> = ResourceTransferBuilder::new();
        let slot = resources.push_move(object).map_err(|_| fail(Errno::EIo))?;
        Ok(MethodReply::with_resources(
            file::materialize_response {
                object: slot,
                length,
                generation,
                device: PSEUDO_DEVICE,
                inode: metadata.node_id,
            },
            resources,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;
    use naos_idl::loopback::{self, install};
    use naos_idl::{Invocation, ProtocolClientEndpoint, ResourceTransferBuilder};

    const CAP: u64 = 1 << 20;

    #[test]
    fn root_mount_metrics_report_owner_counts_and_backend_generation() {
        let metrics = RootMountMetrics::default();
        metrics.record_open();
        metrics.record_read_request();
        metrics.record_read_bytes(17);
        metrics.record_write_request();
        metrics.record_write_bytes(23);
        metrics.record_stat();
        metrics.record_getdents();
        metrics.record_error();

        let first = metrics.snapshot(7);
        assert_eq!(first.backend_generation, 7);
        assert_eq!(first.sample_sequence, 1);
        assert_eq!(first.open_ops, 1);
        assert_eq!(first.read_ops, 1);
        assert_eq!(first.read_bytes, 17);
        assert_eq!(first.write_ops, 1);
        assert_eq!(first.write_bytes, 23);
        assert_eq!(first.stat_ops, 1);
        assert_eq!(first.getdents_ops, 1);
        assert_eq!(first.errors, 1);

        // Root RAM has no cache or block backend. Those values must remain
        // zero while the owner counters and generation are reported.
        assert_eq!(first.cache_hits, 0);
        assert_eq!(first.cache_misses, 0);
        assert_eq!(first.backend_read_ops, 0);
        assert_eq!(first.backend_read_bytes, 0);
        assert_eq!(first.backend_write_ops, 0);
        assert_eq!(first.backend_write_bytes, 0);
        assert_eq!(first.backend_flush_ops, 0);

        let second = metrics.snapshot(8);
        assert_eq!(second.backend_generation, 8);
        assert_eq!(second.sample_sequence, 2);
        assert_eq!(second.read_bytes, 17);
        assert_eq!(second.write_bytes, 23);
    }

    #[test]
    fn process_io_staging_preserves_counters_until_finish() {
        let pid = 41;
        let mut table = ProcessIoTable::default();
        table.record_read(pid, 12);
        table.record_write(pid, 20);

        let first_attempt = table.take(pid);
        assert_eq!(first_attempt.read_bytes, 12);
        assert_eq!(first_attempt.write_bytes, 20);

        table.record_read(pid, 3);
        table.record_write(pid, 5);
        let retry = table.take(pid);
        assert_eq!(retry.read_bytes, 15);
        assert_eq!(retry.write_bytes, 25);

        let visible = table.get(pid);
        assert_eq!(visible.read_bytes, 15);
        assert_eq!(visible.write_bytes, 25);

        table.finish(pid);
        let retired = table.get(pid);
        assert_eq!(retired.read_bytes, 0);
        assert_eq!(retired.write_bytes, 0);
    }

    fn seeded_fs() -> RamFs {
        let mut fs = RamFs::new(CAP);
        fs.create_file(fs.root(), b"/hello", false, b"hello world")
            .unwrap();
        fs.mkdir(fs.root(), b"/sub").unwrap();
        fs.create_file(fs.root(), b"/sub/inner", false, b"inner")
            .unwrap();
        fs.create_file(fs.root(), b"/empty", false, b"").unwrap();
        fs
    }

    fn topology_with_mounted_root(root: NodeId) -> crate::mount::Topology {
        let mut topology = crate::mount::Topology::new(1);
        let ticket = topology
            .prepare(
                crate::mount::TargetResolution {
                    owner_mount: crate::mount::ROOT_MOUNT_ID,
                    parent_dir: crate::internal::NodeKey {
                        node_id: root,
                        generation: 1,
                    },
                    node: crate::internal::NodeKey {
                        node_id: root,
                        generation: 1,
                    },
                    name: Vec::new(),
                },
                0,
                0,
            )
            .unwrap();
        topology
            .commit_mount(
                ticket,
                crate::internal::NodeKey {
                    node_id: 99,
                    generation: 2,
                },
                2,
            )
            .unwrap();
        topology
    }

    #[test]
    fn dotdot_routing_validates_each_prefix_before_collapsing() {
        let mut checked = Vec::new();
        let result = resolve_dot_components(b"/var/../etc/hostname", |prefix| {
            checked.push(prefix.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(result, b"/etc/hostname");
        assert_eq!(checked, [b"/var".to_vec(), b"/etc".to_vec()]);

        // Pure `.` inside a non-terminal path does not trigger extra directory
        // probes; the downstream lookup validates every remaining prefix.
        let mut dot_checked = Vec::new();
        let dot_result = resolve_dot_components(b"/bin/./ls", |prefix| {
            dot_checked.push(prefix.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(dot_result, b"/bin/ls");
        assert!(dot_checked.is_empty());

        // Terminal `.` still validates that the target itself is a directory.
        let mut terminal_checked = Vec::new();
        let terminal_result = resolve_dot_components(b"/bin/.", |prefix| {
            terminal_checked.push(prefix.to_vec());
            Ok(())
        })
        .unwrap();
        assert_eq!(terminal_result, b"/bin");
        assert_eq!(terminal_checked, [b"/bin".to_vec()]);
    }

    #[test]
    fn dotdot_routing_preserves_missing_and_non_directory_errors() {
        let mut observed = None;
        let missing = resolve_dot_components(b"/missing/../etc/hostname", |prefix| {
            if prefix == b"/missing" {
                observed = Some(Errno::ENoent);
                Err(fail(Errno::ENoent))
            } else {
                Ok(())
            }
        });
        assert!(missing.is_err());
        assert_eq!(observed, Some(Errno::ENoent));

        observed = None;
        let not_directory = resolve_dot_components(b"/regular-file/../etc", |prefix| {
            if prefix == b"/regular-file" {
                observed = Some(Errno::ENotDir);
                Err(fail(Errno::ENotDir))
            } else {
                Ok(())
            }
        });
        assert!(not_directory.is_err());
        assert_eq!(observed, Some(Errno::ENotDir));
    }

    #[test]
    fn relative_external_root_paths_use_the_directory_binding_current() {
        let mut fs = seeded_fs();
        let root = fs.root();
        let current = fs
            .lookup_scoped(root, root, b"/sub", true)
            .expect("seeded current directory");
        let mut topology = topology_with_mounted_root(root);
        let root_anchors = BTreeMap::new();
        let mut pending = Vec::new();
        let mut entries = BTreeMap::new();
        let clients = BTreeMap::new();
        let mut external_directories = BTreeMap::new();
        let external_clients = BTreeMap::new();
        let mut next_external_directory_id = 1;
        let context = DirectoryContext {
            fs: &mut fs,
            backends: None,
            topology: &mut topology,
            root_anchors: &root_anchors,
            pending: &mut pending,
            entries: &mut entries,
            clients: &clients,
            external_directories: &mut external_directories,
            external_clients: &external_clients,
            next_external_directory_id: &mut next_external_directory_id,
            external_scope: None,
            mount: crate::mount::ROOT_MOUNT_ID,
            root,
            current,
            root_metrics: None,
            error_metrics_enabled: Cell::new(true),
            region: None,
            caller_cred: naos_dac::Credentials::root(),
            scope_flags: 0,
            scratch: Vec::new(),
        };

        let (_, relative) = context
            .external_mount_path(b"child")
            .unwrap()
            .expect("route to mounted system root");
        assert_eq!(relative, b"sub/child");
    }

    #[test]
    fn external_root_rejects_empty_and_nul_only_paths() {
        let mut fs = seeded_fs();
        let root = fs.root();
        let mut topology = topology_with_mounted_root(root);
        let root_anchors = BTreeMap::new();
        let mut pending = Vec::new();
        let mut entries = BTreeMap::new();
        let clients = BTreeMap::new();
        let mut external_directories = BTreeMap::new();
        let external_clients = BTreeMap::new();
        let mut next_external_directory_id = 1;
        let context = DirectoryContext {
            fs: &mut fs,
            backends: None,
            topology: &mut topology,
            root_anchors: &root_anchors,
            pending: &mut pending,
            entries: &mut entries,
            clients: &clients,
            external_directories: &mut external_directories,
            external_clients: &external_clients,
            next_external_directory_id: &mut next_external_directory_id,
            external_scope: None,
            mount: crate::mount::ROOT_MOUNT_ID,
            root,
            current: root,
            root_metrics: None,
            error_metrics_enabled: Cell::new(true),
            region: None,
            caller_cred: naos_dac::Credentials::root(),
            scope_flags: 0,
            scratch: Vec::new(),
        };

        assert_eq!(
            context.external_mount_path(b"").unwrap_err(),
            fail(Errno::ENoent)
        );
        assert_eq!(
            context.external_mount_path(b"\0").unwrap_err(),
            fail(Errno::ENoent)
        );
    }

    #[test]
    fn external_directory_scope_resolves_dotdot_and_crosses_mounts() {
        let mut fs = seeded_fs();
        let root = fs.root();
        let sub = fs.lookup_scoped(root, root, b"/sub", true).unwrap();
        let mut topology = crate::mount::Topology::new(1);
        let ticket = topology
            .prepare(
                crate::mount::TargetResolution {
                    owner_mount: crate::mount::ROOT_MOUNT_ID,
                    parent_dir: crate::internal::NodeKey {
                        node_id: root,
                        generation: 1,
                    },
                    node: crate::internal::NodeKey {
                        node_id: sub,
                        generation: 1,
                    },
                    name: b"sub".to_vec(),
                },
                0,
                0,
            )
            .unwrap();
        topology
            .commit_mount(
                ticket,
                crate::internal::NodeKey {
                    node_id: 99,
                    generation: 2,
                },
                2,
            )
            .unwrap();

        // Crossing out of a sub-mount `/sub` via `..` lands back on local RAM `/`.
        let resolved = resolve_dot_components_in_root(b"/sub/..", b"/", |_| Ok(())).unwrap();
        assert_eq!(resolved, b"/");
        assert_eq!(path_relative_to_root(b"/srv/sub", b"/srv"), b"/sub");
        assert_eq!(path_relative_to_root(b"/srv", b"/srv"), b"/");
        // Chroot confinement keeps `..` inside `/srv`.
        let confined = resolve_dot_components_in_root(b"/srv/sub/../..", b"/srv", |_| Ok(())).unwrap();
        assert_eq!(confined, b"/srv");

        let root_anchors = BTreeMap::new();
        let mut pending = Vec::new();
        let mut entries = BTreeMap::new();
        let clients = BTreeMap::new();
        let mut external_directories = BTreeMap::new();
        let external_clients = BTreeMap::new();
        let mut next_external_directory_id = 1;
        let context = DirectoryContext {
            fs: &mut fs,
            backends: None,
            topology: &mut topology,
            root_anchors: &root_anchors,
            pending: &mut pending,
            entries: &mut entries,
            clients: &clients,
            external_directories: &mut external_directories,
            external_clients: &external_clients,
            next_external_directory_id: &mut next_external_directory_id,
            external_scope: Some(ExternalDirectoryScope {
                root_path: b"/".to_vec(),
                current_path: b"/sub".to_vec(),
            }),
            mount: crate::mount::ROOT_MOUNT_ID,
            root,
            current: root,
            root_metrics: None,
            error_metrics_enabled: Cell::new(true),
            region: None,
            caller_cred: naos_dac::Credentials::root(),
            scope_flags: 0,
            scratch: Vec::new(),
        };
        match context.resolve_path(b"/").unwrap() {
            ResolvedPath::Local(path) => assert_eq!(path, b"/"),
            ResolvedPath::External { .. } => {
                panic!("expected / from /sub mount to cross back to RAM /")
            }
        }
        match context.resolve_path(b"child").unwrap() {
            ResolvedPath::External {
                relative, absolute, ..
            } => {
                assert_eq!(relative, b"child");
                assert_eq!(absolute, b"/sub/child");
            }
            ResolvedPath::Local(_) => panic!("expected relative path under /sub to stay external"),
        }
    }

    #[test]
    fn symlink_and_link_operations_do_not_mutate_a_hidden_root_backend() {
        let mut fs = seeded_fs();
        let root = fs.root();
        let mut topology = crate::mount::Topology::new(1);
        let ticket = topology
            .prepare(
                crate::mount::TargetResolution {
                    owner_mount: crate::mount::ROOT_MOUNT_ID,
                    parent_dir: crate::internal::NodeKey {
                        node_id: root,
                        generation: 1,
                    },
                    node: crate::internal::NodeKey {
                        node_id: root,
                        generation: 1,
                    },
                    name: Vec::new(),
                },
                0,
                0,
            )
            .unwrap();
        topology
            .commit_mount(
                ticket,
                crate::internal::NodeKey {
                    node_id: 99,
                    generation: 2,
                },
                2,
            )
            .unwrap();

        let root_anchors = BTreeMap::new();
        let mut pending = Vec::new();
        let mut entries = BTreeMap::new();
        let clients = BTreeMap::new();
        let mut external_directories = BTreeMap::new();
        let external_clients = BTreeMap::new();
        let mut next_external_directory_id = 1;
        let mut context = DirectoryContext {
            fs: &mut fs,
            backends: None,
            topology: &mut topology,
            root_anchors: &root_anchors,
            pending: &mut pending,
            entries: &mut entries,
            clients: &clients,
            external_directories: &mut external_directories,
            external_clients: &external_clients,
            next_external_directory_id: &mut next_external_directory_id,
            external_scope: None,
            mount: crate::mount::ROOT_MOUNT_ID,
            root,
            current: root,
            root_metrics: None,
            error_metrics_enabled: Cell::new(true),
            region: None,
            caller_cred: naos_dac::Credentials::root(),
            scope_flags: 0,
            scratch: Vec::new(),
        };
        assert!(
            DirectoryHandler::symlink(
                &mut context,
                directory::symlink_request {
                    first_size: 6,
                    second_size: 2,
                    first: b"target",
                    second: b"/x",
                },
            )
            .is_err()
        );
        assert!(
            DirectoryHandler::link(
                &mut context,
                directory::link_request {
                    first_size: 6,
                    second_size: 7,
                    first: b"/hello",
                    second: b"/linked",
                },
            )
            .is_err()
        );
        assert!(
            DirectoryHandler::readlink(
                &mut context,
                directory::readlink_request {
                    size: 2,
                    path: b"/x"
                },
            )
            .is_err()
        );
        drop(context);
        assert_eq!(
            fs.lookup_scoped(root, root, b"/x", false),
            Err(Errno::ENoent)
        );
        assert_eq!(
            fs.lookup_scoped(root, root, b"/linked", false),
            Err(Errno::ENoent)
        );
    }

    /// Bind a fresh Directory endpoint pair directly (no wire transfer);
    /// returns the client end plus the registered server-end pump key.
    fn bind(
        server: &mut VfsServer,
        root: NodeId,
        current: NodeId,
    ) -> (ProtocolClientEndpoint, sys::Handle) {
        let owned = server.new_directory_binding(root, current).unwrap();
        let raw = owned.get();
        core::mem::forget(owned);
        // SAFETY: leaked above so it lives for the whole test.
        let client = unsafe { ProtocolClientEndpoint::from_raw(raw) };
        let key = *server.entries.keys().next().expect("server end registered");
        (client, key)
    }

    /// Serve every request queued on `key` until the endpoint goes idle.
    fn pump(server: &mut VfsServer, key: sys::Handle, wire: &mut [u8], reply_wire: &mut [u8]) {
        server.service_endpoint(key, wire, reply_wire);
    }

    fn newest_key(server: &VfsServer, before: &[sys::Handle]) -> sys::Handle {
        *server
            .entries
            .keys()
            .find(|key| !before.contains(key))
            .expect("new endpoint registered")
    }

    fn raw_error(invocation: &Invocation) -> i64 {
        loopback::raw_take_result(invocation.get())
            .expect("completed")
            .protocol_error
    }

    #[test]
    fn peer_close_releases_mount_ticket_reservation_and_backend() {
        let mut topology = crate::mount::Topology::new(1);
        let ticket = topology
            .prepare(
                crate::mount::TargetResolution {
                    owner_mount: crate::mount::ROOT_MOUNT_ID,
                    parent_dir: crate::internal::NodeKey {
                        node_id: 1,
                        generation: 1,
                    },
                    node: crate::internal::NodeKey {
                        node_id: 2,
                        generation: 1,
                    },
                    name: b"mnt".to_vec(),
                },
                0,
                0,
            )
            .unwrap();
        let mut pending = BTreeMap::new();
        pending.insert(ticket, RamFs::new(1024));

        cleanup_peer_binding(Binding::MountTicket { ticket }, &mut topology, &mut pending);

        assert_eq!(
            topology.mount_status(ticket),
            Ok(crate::mount::TicketState::Expired)
        );
        assert!(pending.is_empty());
        // The reservation is reusable immediately after the peer close.
        topology
            .prepare(
                crate::mount::TargetResolution {
                    owner_mount: crate::mount::ROOT_MOUNT_ID,
                    parent_dir: crate::internal::NodeKey {
                        node_id: 1,
                        generation: 1,
                    },
                    node: crate::internal::NodeKey {
                        node_id: 2,
                        generation: 1,
                    },
                    name: b"mnt".to_vec(),
                },
                0,
                1,
            )
            .expect("reservation released");
    }

    #[test]
    fn peer_close_mount_ticket_drops_worker_control_authority() {
        install();
        let mut topology = crate::mount::Topology::new(1);
        let ticket = topology
            .prepare(
                crate::mount::TargetResolution {
                    owner_mount: crate::mount::ROOT_MOUNT_ID,
                    parent_dir: crate::internal::NodeKey {
                        node_id: 1,
                        generation: 1,
                    },
                    node: crate::internal::NodeKey {
                        node_id: 2,
                        generation: 1,
                    },
                    name: b"mnt".to_vec(),
                },
                0,
                0,
            )
            .unwrap();
        let mut pending = BTreeMap::new();
        pending.insert(ticket, RamFs::new(1024));
        let (client, server) = naos_idl::directory::create_endpoints(None).unwrap();
        drop(server);
        let mut controls = BTreeMap::new();
        controls.insert(ticket, unsafe { OwnedHandle::from_raw(client.into_raw()) });

        cleanup_peer_binding_with_controls(
            Binding::MountTicket { ticket },
            &mut topology,
            &mut pending,
            Some(&mut controls),
        );

        assert!(controls.is_empty());
        assert!(pending.is_empty());
        assert_eq!(
            topology.mount_status(ticket),
            Ok(crate::mount::TicketState::Expired)
        );
    }

    #[test]
    fn peer_close_removes_minted_client_registry_entries() {
        install();
        let mut server = VfsServer::new(seeded_fs());
        let root = server.backend().root();
        let (client, _server_key) = bind(&mut server, root, root);
        let client_raw = client.get();
        let client_id = naos_idl::object_id(client_raw).unwrap();
        drop(client);

        let entry = server
            .entries
            .remove(&_server_key)
            .expect("server endpoint");
        cleanup_peer_binding(
            entry.binding,
            &mut server.topology,
            &mut server.pending_backends,
        );
        if let Some(client) = server.client_by_server.remove(&_server_key) {
            server.clients.remove(&client);
            server.binding_clients.remove(&client);
        }
        assert!(!server.clients.contains_key(&client_id));
        assert!(!server.binding_clients.contains_key(&client_id));
        assert_eq!(server.endpoint_count(), 0);
    }

    #[test]
    fn namespace_binding_peer_close_does_not_expire_mount_tickets() {
        let mut topology = crate::mount::Topology::new(1);
        let ticket = topology
            .prepare(
                crate::mount::TargetResolution {
                    owner_mount: crate::mount::ROOT_MOUNT_ID,
                    parent_dir: crate::internal::NodeKey {
                        node_id: 1,
                        generation: 1,
                    },
                    node: crate::internal::NodeKey {
                        node_id: 2,
                        generation: 1,
                    },
                    name: b"mnt".to_vec(),
                },
                0,
                0,
            )
            .unwrap();
        let mut pending = BTreeMap::new();
        cleanup_peer_binding(
            Binding::NamespaceBinding(NsBindingState {
                visible_root_mount: crate::mount::ROOT_MOUNT_ID,
                visible_root: 1,
                current_mount: crate::mount::ROOT_MOUNT_ID,
                current: 1,
                mount_stack: 0,
            }),
            &mut topology,
            &mut pending,
        );
        assert_eq!(
            topology.mount_status(ticket),
            Ok(crate::mount::TicketState::Prepared)
        );
    }

    #[test]
    fn stat_node_nofollow_reports_the_link_itself() {
        install();
        let mut server = VfsServer::new(seeded_fs());
        let mut wire = vec![0u8; 4096];
        let mut reply_wire = vec![0u8; 4096];
        let mut result_wire = vec![0u8; 4096];
        let root = server.backend().root();
        let (dir, key) = bind(&mut server, root, root);

        let link = directory::symlink_request {
            first_size: 6,
            second_size: 5,
            first: b"/hello",
            second: b"/link",
        };
        let mut invocation =
            directory::submit_symlink(&dir, &link, ResourceTransferBuilder::new(), &mut wire, 1024)
                .unwrap();
        pump(&mut server, key, &mut wire, &mut reply_wire);
        directory::take_symlink(&mut invocation, &mut result_wire).unwrap();

        // NOFOLLOW surfaces the symlink itself.
        let request = directory::stat_node_request {
            flags: LOOKUP_NOFOLLOW,
            path_size: 5,
            path: b"/link",
        };
        let mut invocation = directory::submit_stat_node(
            &dir,
            &request,
            ResourceTransferBuilder::new(),
            &mut wire,
            1024,
        )
        .unwrap();
        pump(&mut server, key, &mut wire, &mut reply_wire);
        let response = directory::take_stat_node(&mut invocation, &mut result_wire).unwrap();
        assert_eq!(response.value.mode & 0o170000, 0o120000);

        // Default lookup resolves through it to the regular file.
        let request = directory::stat_node_request {
            flags: 0,
            path_size: 5,
            path: b"/link",
        };
        let mut invocation = directory::submit_stat_node(
            &dir,
            &request,
            ResourceTransferBuilder::new(),
            &mut wire,
            1024,
        )
        .unwrap();
        pump(&mut server, key, &mut wire, &mut reply_wire);
        let response = directory::take_stat_node(&mut invocation, &mut result_wire).unwrap();
        assert_eq!(response.value.mode & 0o170000, 0o100000);
        assert_eq!(response.value.size, 11);

        // Missing paths report ENOENT.
        let absent = directory::stat_node_request {
            flags: 0,
            path_size: 7,
            path: b"/absent",
        };
        let invocation = directory::submit_stat_node(
            &dir,
            &absent,
            ResourceTransferBuilder::new(),
            &mut wire,
            1024,
        )
        .unwrap();
        pump(&mut server, key, &mut wire, &mut reply_wire);
        assert_eq!(raw_error(&invocation), -(Errno::ENoent.to_i32() as i64));
    }

    #[test]
    fn remove_unlinks_files() {
        install();
        let mut server = VfsServer::new(seeded_fs());
        let mut wire = vec![0u8; 4096];
        let mut reply_wire = vec![0u8; 4096];
        let mut result_wire = vec![0u8; 4096];
        let root = server.backend().root();
        let (dir, key) = bind(&mut server, root, root);

        let request = directory::remove_request {
            mode: 0,
            flags: 0,
            path: b"/hello",
        };
        let mut invocation = directory::submit_remove(
            &dir,
            &request,
            ResourceTransferBuilder::new(),
            &mut wire,
            1024,
        )
        .unwrap();
        pump(&mut server, key, &mut wire, &mut reply_wire);
        directory::take_remove(&mut invocation, &mut result_wire).unwrap();

        let gone = directory::stat_node_request {
            flags: 0,
            path_size: 6,
            path: b"/hello",
        };
        let invocation = directory::submit_stat_node(
            &dir,
            &gone,
            ResourceTransferBuilder::new(),
            &mut wire,
            1024,
        )
        .unwrap();
        pump(&mut server, key, &mut wire, &mut reply_wire);
        assert_eq!(raw_error(&invocation), -(Errno::ENoent.to_i32() as i64));
    }

    #[test]
    fn clone_binding_hands_out_another_usable_endpoint() {
        install();
        let mut server = VfsServer::new(seeded_fs());
        let mut wire = vec![0u8; 4096];
        let mut reply_wire = vec![0u8; 4096];
        let mut result_wire = vec![0u8; 4096];
        let root = server.backend().root();
        let (dir, key) = bind(&mut server, root, root);

        let before: Vec<sys::Handle> = server.entries.keys().copied().collect();
        let mut invocation = directory::submit_clone_binding(
            &dir,
            &directory::clone_binding_request {},
            ResourceTransferBuilder::new(),
            &mut wire,
            1024,
        )
        .unwrap();
        pump(&mut server, key, &mut wire, &mut reply_wire);
        let (response, mut resources) =
            directory::take_clone_binding(&mut invocation, &mut result_wire).unwrap();
        let raw = resources.take(response.directory).unwrap().into_raw();
        // SAFETY: leaked above via into_raw; lives for the whole test.
        let clone = unsafe { ProtocolClientEndpoint::from_raw(raw) };
        assert_eq!(server.entries.len(), before.len() + 1);

        // The clone sees the same filesystem content.
        let request = directory::stat_node_request {
            flags: 0,
            path_size: 6,
            path: b"/hello",
        };
        let mut invocation = directory::submit_stat_node(
            &clone,
            &request,
            ResourceTransferBuilder::new(),
            &mut wire,
            1024,
        )
        .unwrap();
        let clone_key = newest_key(&server, &before);
        pump(&mut server, clone_key, &mut wire, &mut reply_wire);
        let response = directory::take_stat_node(&mut invocation, &mut result_wire).unwrap();
        assert_eq!(response.value.size, 11);
    }

    #[test]
    fn sync_succeeds_and_set_current_is_enotsup() {
        install();
        let mut server = VfsServer::new(seeded_fs());
        let mut wire = vec![0u8; 4096];
        let mut reply_wire = vec![0u8; 4096];
        let root = server.backend().root();
        let (dir, key) = bind(&mut server, root, root);

        let mut invocation = directory::submit_sync(
            &dir,
            &directory::sync_request {},
            ResourceTransferBuilder::new(),
            &mut wire,
            1024,
        )
        .unwrap();
        pump(&mut server, key, &mut wire, &mut reply_wire);
        assert_eq!(raw_error(&invocation), 0);

        let invocation = directory::submit_set_current(
            &dir,
            &directory::set_current_request {},
            ResourceTransferBuilder::new(),
            &mut wire,
            1024,
        )
        .unwrap();
        pump(&mut server, key, &mut wire, &mut reply_wire);
        assert_eq!(raw_error(&invocation), -95);
    }

    #[test]
    fn materialize_refuses_empty_files() {
        install();
        let mut server = VfsServer::new(seeded_fs());
        let mut wire = vec![0u8; 4096];
        let mut reply_wire = vec![0u8; 4096];
        let mut result_wire = vec![0u8; 4096];
        let root = server.backend().root();
        let (dir, key) = bind(&mut server, root, root);

        let open = directory::open_request {
            mode: open_mode::READ,
            flags: 0,
            path: b"/empty",
        };
        let before: Vec<sys::Handle> = server.entries.keys().copied().collect();
        let mut invocation =
            directory::submit_open(&dir, &open, ResourceTransferBuilder::new(), &mut wire, 1024)
                .unwrap();
        pump(&mut server, key, &mut wire, &mut reply_wire);
        let (response, mut resources) =
            directory::take_open(&mut invocation, &mut result_wire).unwrap();
        let raw = resources.take(response.object).unwrap().into_raw();
        // SAFETY: leaked above via into_raw; lives for the whole test.
        let empty_file = unsafe { ProtocolClientEndpoint::from_raw(raw) };

        let invocation = file::submit_materialize(
            &empty_file,
            &file::materialize_request {},
            ResourceTransferBuilder::new(),
            &mut wire,
            1024,
        )
        .unwrap();
        let file_key = newest_key(&server, &before);
        pump(&mut server, file_key, &mut wire, &mut reply_wire);
        assert_eq!(raw_error(&invocation), -(Errno::EInval.to_i32() as i64));
    }

    /// Region capability for one bulk File request over the loopback kernel.
    ///
    /// The fake kernel has no MemoryObject mapping syscall, so the bytes a
    /// service reaches through the received capability handle are registered
    /// with servicekit's host-test registry.  The capability carries the
    /// metadata the generated receive validation checks: a memory object at
    /// its protocol scope, transferable, with MAP plus the direction right
    /// (WRITE when the service produces the bytes, READ when it consumes them).
    fn memory_region(bytes: &[u8], service_writes: bool) -> naos_idl::OwnedHandle {
        let direction = if service_writes {
            sys::MEMORY_RIGHT_WRITE
        } else {
            sys::MEMORY_RIGHT_READ
        };
        let handle = loopback::add_capability_with_rights(
            sys::BINDING_MEMORY_OBJECT,
            naos_idl::memory_object::PROTOCOL_SCOPE,
            sys::RIGHT_DUPLICATE | sys::RIGHT_TRANSFER,
            sys::MEMORY_RIGHT_MAP | direction,
        );
        servicekit::memory::register_loopback_region(handle.get(), bytes.to_vec());
        handle
    }

    /// Bytes a loopback-backed region currently holds.
    fn region_bytes(region: &naos_idl::OwnedHandle) -> Vec<u8> {
        servicekit::memory::with_loopback_region(region.get(), |bytes| bytes.to_vec())
            .expect("registered loopback region")
    }

    /// Open `/hello` through the served Directory endpoint and return the File
    /// client end plus its registry key.
    fn open_file(
        server: &mut VfsServer,
        dir: &ProtocolClientEndpoint,
        dir_key: sys::Handle,
        path: &[u8],
        mode: u64,
        wire: &mut [u8],
        reply_wire: &mut [u8],
        result_wire: &mut [u8],
    ) -> (ProtocolClientEndpoint, sys::Handle) {
        let before: Vec<sys::Handle> = server.entries.keys().copied().collect();
        let open = directory::open_request {
            mode,
            flags: 0,
            path,
        };
        let mut invocation =
            directory::submit_open(dir, &open, ResourceTransferBuilder::new(), wire, 1024).unwrap();
        pump(server, dir_key, wire, reply_wire);
        let (response, mut resources) = directory::take_open(&mut invocation, result_wire).unwrap();
        let raw = resources.take(response.object).unwrap().into_raw();
        // SAFETY: taken above, so the raw handle is uniquely owned here and
        // lives for the whole test.
        let file = unsafe { ProtocolClientEndpoint::from_raw(raw) };
        let key = newest_key(server, &before);
        (file, key)
    }

    #[test]
    fn file_endpoints_have_independent_cursors() {
        install();
        let mut server = VfsServer::new(seeded_fs());
        let mut wire = vec![0u8; 4096];
        let mut reply_wire = vec![0u8; 4096];
        let mut result_wire = vec![0u8; 4096];
        let root = server.backend().root();
        let (dir, dir_key) = bind(&mut server, root, root);

        let (first, first_key) = open_file(
            &mut server,
            &dir,
            dir_key,
            b"/hello",
            open_mode::READ,
            &mut wire,
            &mut reply_wire,
            &mut result_wire,
        );
        // Two independent descriptions of the same path must be distinct
        // endpoint pairs, not one shared binding.
        assert_ne!(first.get(), dir.get());
        let (second, second_key) = open_file(
            &mut server,
            &dir,
            dir_key,
            b"/hello",
            open_mode::READ,
            &mut wire,
            &mut reply_wire,
            &mut result_wire,
        );
        assert_ne!(first_key, second_key);

        // Seek A to EOF (11) and read nothing; B's own cursor must be at 0.
        let mut invocation = file::submit_seek(
            &first,
            &file::seek_request {
                offset: 0,
                whence: 2,
            },
            ResourceTransferBuilder::new(),
            &mut wire,
            1024,
        )
        .unwrap();
        pump(&mut server, first_key, &mut wire, &mut reply_wire);
        let seek = file::take_seek(&mut invocation, &mut result_wire).unwrap();
        assert_eq!(seek.offset, 11);

        let region = memory_region(&[0u8; 11], true);
        let mut table = ResourceTransferBuilder::new();
        let slot = table.push_duplicate(&region).unwrap();
        let mut invocation = file::submit_read(
            &second,
            &file::read_request {
                size: 11,
                flags: 0,
                buffer: slot,
            },
            table,
            &mut wire,
            1024,
        )
        .unwrap();
        pump(&mut server, second_key, &mut wire, &mut reply_wire);
        let response = file::take_read(&mut invocation, &mut result_wire).unwrap();
        assert_eq!(region_bytes(&region), b"hello world");
        assert_eq!(response.count, 11);
    }

    #[test]
    fn write_then_read_round_trips_over_the_served_endpoint() {
        install();
        let mut server = VfsServer::new(seeded_fs());
        let mut wire = vec![0u8; 4096];
        let mut reply_wire = vec![0u8; 4096];
        let mut result_wire = vec![0u8; 4096];
        let root = server.backend().root();
        let (dir, dir_key) = bind(&mut server, root, root);
        let (file, file_key) = open_file(
            &mut server,
            &dir,
            dir_key,
            b"/empty",
            open_mode::READ | open_mode::WRITE,
            &mut wire,
            &mut reply_wire,
            &mut result_wire,
        );

        let payload = b"over the region";
        let region = memory_region(payload, false);
        let mut table = ResourceTransferBuilder::new();
        let slot = table.push_duplicate(&region).unwrap();
        let mut invocation = file::submit_write(
            &file,
            &file::write_request {
                size: payload.len() as u64,
                flags: 0,
                buffer: slot,
            },
            table,
            &mut wire,
            1024,
        )
        .unwrap();
        pump(&mut server, file_key, &mut wire, &mut reply_wire);
        let response = file::take_write(&mut invocation, &mut result_wire).unwrap();
        assert_eq!(response.count, payload.len() as u64);

        let mut invocation = file::submit_seek(
            &file,
            &file::seek_request {
                offset: 0,
                whence: 1,
            },
            ResourceTransferBuilder::new(),
            &mut wire,
            1024,
        )
        .unwrap();
        pump(&mut server, file_key, &mut wire, &mut reply_wire);
        let _ = file::take_seek(&mut invocation, &mut result_wire).unwrap();

        let read_region = memory_region(&[0u8; 15], true);
        let mut table = ResourceTransferBuilder::new();
        let slot = table.push_duplicate(&read_region).unwrap();
        let mut invocation = file::submit_read(
            &file,
            &file::read_request {
                size: 15,
                flags: 0,
                buffer: slot,
            },
            table,
            &mut wire,
            1024,
        )
        .unwrap();
        pump(&mut server, file_key, &mut wire, &mut reply_wire);
        let response = file::take_read(&mut invocation, &mut result_wire).unwrap();
        // The bytes must actually land in the caller's region.
        assert_eq!(region_bytes(&read_region), payload);
        assert_eq!(response.count, payload.len() as u64);
    }

    #[test]
    fn apply_pair_renames_across_bindings_posix_style() {
        install();
        let mut server = VfsServer::new(seeded_fs());
        let root = server.backend().root();
        let sub = server
            .backend()
            .lookup(root, b"/sub", true)
            .expect("sub")
            .node_id;

        // Plain file move across bindings replaces the destination.
        server
            .backend_mut()
            .create_file(sub, b"victim", false, b"V")
            .unwrap();
        let hello = server
            .backend()
            .lookup(root, b"/hello", true)
            .unwrap()
            .node_id;
        apply_pair(
            server.backend_mut(),
            (root, root),
            PairOperation::Rename,
            b"/hello",
            (sub, sub),
            b"victim",
            0,
        )
        .unwrap();
        assert_eq!(
            server.backend().lookup(root, b"/hello", true),
            Err(Errno::ENoent)
        );
        assert_eq!(
            server
                .backend()
                .lookup(sub, b"victim", true)
                .unwrap()
                .node_id,
            hello
        );
        // Content travelled with the node.
        let fd = server.backend_mut().open(sub, b"victim", true).unwrap();
        let size = server.backend().fstat(fd).unwrap().size;

        // Directory onto a file fails ENOTDIR without side effects.
        assert_eq!(
            apply_pair(
                server.backend_mut(),
                (root, root),
                PairOperation::Rename,
                b"/sub",
                (root, root),
                b"empty",
                0,
            ),
            Err(Errno::ENotDir)
        );
        assert!(server.backend().lookup(root, b"/empty", true).is_ok());

        // Hard link via link_at, then AT_SYMLINK_FOLLOW variant.
        apply_pair(
            server.backend_mut(),
            (root, root),
            PairOperation::Link,
            b"empty",
            (sub, sub),
            b"hardlink",
            0,
        )
        .unwrap();
        assert!(server.backend().lookup(sub, b"hardlink", true).is_ok());

        server
            .backend_mut()
            .symlink_scoped(root, root, b"empty", b"/jump")
            .unwrap();
        apply_pair(
            server.backend_mut(),
            (root, root),
            PairOperation::Link,
            b"/jump",
            (sub, sub),
            b"followed",
            1,
        )
        .unwrap();
        assert!(server.backend().lookup(sub, b"followed", true).is_ok());
    }
}
