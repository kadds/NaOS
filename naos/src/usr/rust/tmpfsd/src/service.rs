//! NaOS in-memory filesystem worker (`tmpfsd`).
//!
//! The worker mounts `/tmp` through the vfsd MountControl/MountTicket
//! transaction, serves Directory/File endpoints accepted from the mount and
//! keeps all metadata and file data in `TmpFs`.

use std::collections::BTreeMap;
use std::vec;
use std::vec::Vec;

use naos_idl::mount_control as control;
use naos_idl::mount_ticket;
use naos_idl::vfs;
use naos_idl::{
    directory, file, CallError, DispatchOutcome, FailInvocation, MethodReply, OwnedHandle,
    ProtocolClientEndpoint, ProtocolServerEndpoint, ReceivedResources, ResourceSlot,
    ResourceTransferBuilder, ResponderHandle,
};
use servicekit::client::Client;
use servicekit::sys;
use servicekit::Context;

use crate::core::{
    DirEntry, FileSessionId, LockRequestOutcome, NodeKind, OpenDescription, Quota, Stat, TmpFs,
    AT_SYMLINK_NOFOLLOW,
    EACCES, EBADF, EBUSY, EEXIST, EINVAL, EIO, EISDIR, ENOENT, ENOTDIR, ENOTEMPTY, EOPNOTSUPP,
    OPEN_ACCMODE, OPEN_APPEND, OPEN_CREATE, OPEN_EXCL, OPEN_NONBLOCK, OPEN_RDONLY, OPEN_RDWR,
    OPEN_TRUNC, OPEN_WRONLY, SEEK_CUR, SEEK_END, SEEK_SET, S_IFDIR, S_IFLNK, S_IFMT, S_IFREG,
};

const WIRE_BYTES: usize = 65_536;
const MAX_TRANSFER: usize = 65_536;
const VFS_OPEN_DIRECTORY: u64 = 16;
const VFS_CREATE: u64 = 1;
const VFS_TRUNCATE: u64 = 256;
const VFS_EXCL: u64 = 4096;
const VFS_APPEND: u64 = 2048;
const VFS_OPEN_EXCL_MODE: u64 = 128;
const VFS_OPEN_APPEND_MODE: u64 = 8;
const VFS_OPEN_NONBLOCK_MODE: u64 = 16;
const CREATE_DIRECTORY_FLAG: u64 = 1;
const LOOKUP_NOFOLLOW_FLAG: u64 = 1;
const OPEN_READ_MODE: u64 = 1;
const OPEN_WRITE_MODE: u64 = 2;

fn fail(errno: i64) -> FailInvocation {
    FailInvocation::domain(errno)
}

fn strip_nul(bytes: &[u8]) -> &[u8] {
    let mut len = bytes.len();
    while len > 0 && bytes[len - 1] == 0 {
        len -= 1;
    }
    &bytes[..len]
}

fn decode_path(bytes: &[u8]) -> Result<String, FailInvocation> {
    let raw = strip_nul(bytes);
    if raw.iter().any(|byte| *byte == 0) {
        return Err(fail(EINVAL));
    }
    core::str::from_utf8(raw)
        .map(str::to_owned)
        .map_err(|_| fail(EINVAL))
}

fn resolve_path(base: &str, raw: &[u8]) -> Result<String, FailInvocation> {
    let child = decode_path(raw)?;
    let joined = if child.starts_with('/') {
        // vfsd may forward application absolute paths; strip the /tmp mount
        // point so the worker always sees its own namespace.
        let own = if child == "/tmp" {
            "/"
        } else if let Some(rest) = child.strip_prefix("/tmp/") {
            if rest.is_empty() {
                "/"
            } else {
                return Ok(if base == "/" {
                    format!("/{rest}")
                } else {
                    format!("{base}/{rest}")
                });
            }
        } else {
            child.as_str()
        };
        if base == "/" {
            own.to_owned()
        } else {
            format!("{base}{own}")
        }
    } else if base == "/" {
        format!("/{child}")
    } else {
        format!("{base}/{child}")
    };
    let absolute = if joined.starts_with('/') {
        joined
    } else {
        format!("/{joined}")
    };
    Ok(absolute)
}

fn map_open_flags(mode: u64, attributes: u64) -> u32 {
    let read = (mode & OPEN_READ_MODE) != 0;
    let write = (mode & OPEN_WRITE_MODE) != 0;
    let mut flags = match (read, write) {
        (true, true) => OPEN_RDWR,
        (false, true) => OPEN_WRONLY,
        _ => OPEN_RDONLY,
    };
    if attributes & VFS_CREATE != 0 {
        flags |= OPEN_CREATE;
    }
    if attributes & VFS_TRUNCATE != 0 {
        flags |= OPEN_TRUNC;
    }
    if attributes & VFS_EXCL != 0 || mode & VFS_OPEN_EXCL_MODE != 0 {
        flags |= OPEN_EXCL;
    }
    if attributes & VFS_APPEND != 0 || mode & VFS_OPEN_APPEND_MODE != 0 {
        flags |= OPEN_APPEND;
    }
    if mode & VFS_OPEN_NONBLOCK_MODE != 0 {
        flags |= OPEN_NONBLOCK;
    }
    flags
}

fn stat_to_directory(stat: &Stat, device: u64) -> directory::Stat {
    directory::Stat {
        device,
        inode: stat.inode,
        links: stat.links,
        mode: stat.mode,
        uid: stat.uid,
        gid: stat.gid,
        padding: 0,
        device_id: 1,
        size: stat.size,
        block_size: stat.block_size,
        blocks: stat.blocks,
        access_seconds: stat.atime_sec,
        access_nanoseconds: stat.atime_nsec,
        modify_seconds: stat.mtime_sec,
        modify_nanoseconds: stat.mtime_nsec,
        change_seconds: stat.ctime_sec,
        change_nanoseconds: stat.ctime_nsec,
        unused0: 0,
        unused1: 0,
        unused2: 0,
    }
}

fn stat_to_file(stat: &Stat, device: u64) -> file::Stat {
    file::Stat {
        device,
        inode: stat.inode,
        links: stat.links,
        mode: stat.mode,
        uid: stat.uid,
        gid: stat.gid,
        padding: 0,
        device_id: 1,
        size: stat.size,
        block_size: stat.block_size,
        blocks: stat.blocks,
        access_seconds: stat.atime_sec,
        access_nanoseconds: stat.atime_nsec,
        modify_seconds: stat.mtime_sec,
        modify_nanoseconds: stat.mtime_nsec,
        change_seconds: stat.ctime_sec,
        change_nanoseconds: stat.ctime_nsec,
        unused0: 0,
        unused1: 0,
        unused2: 0,
    }
}

fn region_handle(region: Option<sys::Handle>) -> Result<sys::Handle, FailInvocation> {
    region.ok_or_else(|| fail(EINVAL))
}

fn request_region(incoming: &naos_idl::IncomingRequest<'_>) -> Option<sys::Handle> {
    ResourceSlot::new(0)
        .and_then(|slot| incoming.resources.get(slot))
        .map(OwnedHandle::get)
}

struct DirBinding {
    endpoint: ProtocolServerEndpoint,
    base: String,
    scratch: Vec<u8>,
}

struct FileBinding {
    endpoint: ProtocolServerEndpoint,
    session: FileSessionId,
    regions: servicekit::session_region::RegisteredRegionTable,
}

struct PendingFlock {
    session: FileSessionId,
    responder: ResponderHandle,
}

struct MountServer {
    control: ProtocolServerEndpoint,
    fs: TmpFs,
    pending_flocks: BTreeMap<u64, PendingFlock>,
    directories: Vec<DirBinding>,
    files: Vec<FileBinding>,
    pending_directories: Vec<DirBinding>,
    pending_files: Vec<FileBinding>,
    request_wire: Vec<u8>,
    reply_wire: Vec<u8>,
    lookup_name: Vec<u8>,
    generation: u64,
    stopped: bool,
    shutdown_pending: bool,
    logged_control_error: bool,
}

impl MountServer {
    unsafe fn from_raw(raw: sys::Handle) -> Self {
        Self {
            control: unsafe { ProtocolServerEndpoint::from_raw(raw) },
            fs: TmpFs::new(Quota::default_limits()),
            pending_flocks: BTreeMap::new(),
            directories: Vec::new(),
            files: Vec::new(),
            pending_directories: Vec::new(),
            pending_files: Vec::new(),
            request_wire: vec![0_u8; WIRE_BYTES],
            reply_wire: vec![0_u8; WIRE_BYTES],
            lookup_name: Vec::new(),
            generation: 1,
            stopped: false,
            shutdown_pending: false,
            logged_control_error: false,
        }
    }

    fn add_directory_endpoint(&mut self, endpoint: ProtocolServerEndpoint) {
        self.directories.push(DirBinding {
            endpoint,
            base: "/".into(),
            scratch: Vec::new(),
        });
    }

    fn flush_lock_grants(&mut self) {
        let grants = self.fs.flush_lock_grants();
        for grant in grants {
            let Some(mut pending) = self.pending_flocks.remove(&grant.responder) else {
                continue;
            };
            if pending.responder.reply(&[], &[]).is_err() {
                self.fs.release_session_locks(pending.session);
            }
        }
    }

    fn handle_file_flock(
        &mut self,
        session: FileSessionId,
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
        match self
            .fs
            .flock(session, request.operation, request.flags, responder_id)
        {
            Ok(LockRequestOutcome::Granted) => {
                self.flush_lock_grants();
                let _ = responder.reply(&[], &[]);
            }
            Ok(LockRequestOutcome::WouldBlock) => {
                let _ = responder.fail(fail(-11));
            }
            Ok(LockRequestOutcome::Queued { .. }) => {
                self.pending_flocks
                    .insert(responder_id, PendingFlock { session, responder });
            }
            Err(code) => {
                let _ = responder.fail(fail(code));
            }
        }
    }

    fn wait_handles(&self) -> Vec<sys::Handle> {
        let mut handles = Vec::with_capacity(1 + self.directories.len() + self.files.len());
        handles.push(self.control.get());
        handles.extend(self.directories.iter().map(|entry| entry.endpoint.get()));
        handles.extend(self.files.iter().map(|entry| entry.endpoint.get()));
        handles
    }

    fn is_stopped(&self) -> bool {
        self.stopped
    }

    fn serve_control(&mut self, incoming: naos_idl::IncomingRequest<'_>) -> Result<(), sys::Status> {
        let mut reply_wire = core::mem::take(&mut self.reply_wire);
        let result = control::dispatch(self, incoming, &mut reply_wire);
        self.reply_wire = reply_wire;
        match result {
            Ok(_) => Ok(()),
            Err(CallError::Status(status)) => Err(status),
            Err(_) => Err(sys::STATUS_INVALID_ARGUMENT),
        }
    }

    fn add_directory_binding(
        &mut self,
        base: String,
    ) -> Result<(ResourceSlot, ResourceTransferBuilder<'static>), FailInvocation> {
        let (client, server) = directory::create_endpoints(None).map_err(|_| fail(EIO))?;
        let client = unsafe { OwnedHandle::from_raw(client.into_raw()) };
        let mut resources = ResourceTransferBuilder::new();
        let slot = resources.push_move(client).map_err(|_| fail(EIO))?;
        self.pending_directories.push(DirBinding {
            endpoint: server,
            base,
            scratch: Vec::new(),
        });
        Ok((slot, resources))
    }

    fn open_file_binding(
        &mut self,
        session: FileSessionId,
    ) -> Result<(ResourceSlot, ResourceTransferBuilder<'static>), FailInvocation> {
        let (client, server) = file::create_endpoints(None).map_err(|_| fail(EIO))?;
        let client = unsafe { OwnedHandle::from_raw(client.into_raw()) };
        let mut resources = ResourceTransferBuilder::new();
        let slot = resources.push_move(client).map_err(|_| fail(EIO))?;
        self.pending_files.push(FileBinding {
            endpoint: server,
            session,
            regions: servicekit::session_region::RegisteredRegionTable::default(),
        });
        Ok((slot, resources))
    }

    fn serve_once(&mut self) -> Result<bool, sys::Status> {
        if self.stopped {
            return Ok(false);
        }
        let mut did = false;
        let mut wire = core::mem::take(&mut self.request_wire);
        match naos_idl::receive_request(&self.control, &mut wire) {
            Ok(incoming) => {
                did = true;
                self.serve_control(incoming)?;
            }
            Err(CallError::Status(status)) if status == sys::STATUS_WOULD_BLOCK => {}
            Err(CallError::Status(status)) if status == sys::STATUS_PEER_CLOSED => {
                self.stopped = true;
            }
            Err(error) => {
                if !self.logged_control_error {
                    self.logged_control_error = true;
                    log::warn!("tmpfsd: control receive error={error:?}");
                }
            }
        }
        self.request_wire = wire;

        let mut index = 0;
        while index < self.files.len() {
            let mut wire = core::mem::take(&mut self.request_wire);
            let result = naos_idl::receive_request(&self.files[index].endpoint, &mut wire);
            match result {
                Ok(mut incoming) => {
                    did = true;
                    if incoming.method_id == file::METHOD_FLOCK {
                        let session = self.files[index].session;
                        self.handle_file_flock(session, &mut incoming);
                        index += 1;
                    } else {
                        let region = request_region(&incoming);
                        let mut binding = self.files.swap_remove(index);
                        let mut context = FileContext {
                            fs: &mut self.fs,
                            binding: &mut binding,
                            region,
                        };
                        let mut reply_wire = core::mem::take(&mut self.reply_wire);
                        let _ = file::dispatch(&mut context, incoming, &mut reply_wire);
                        self.reply_wire = reply_wire;
                        self.files.push(binding);
                        index += 1;
                    }
                }
                Err(CallError::Status(status)) if status == sys::STATUS_WOULD_BLOCK => {
                    index += 1;
                }
                Err(_) => {
                    let binding = self.files.swap_remove(index);
                    let session = binding.session;
                    self.pending_flocks.retain(|_, pending| pending.session != session);
                    let _ = self.fs.close(session);
                    self.flush_lock_grants();
                }
            }
            self.request_wire = wire;
        }

        let mut index = 0;
        while index < self.directories.len() {
            let mut wire = core::mem::take(&mut self.request_wire);
            let result = naos_idl::receive_request(&self.directories[index].endpoint, &mut wire);
            match result {
                Ok(incoming) => {
                    did = true;
                    let region = request_region(&incoming);
                    let mut binding = self.directories.swap_remove(index);
                    let mut context = DirectoryContext {
                        fs: &mut self.fs,
                        binding: &mut binding,
                        pending_directories: &mut self.pending_directories,
                        pending_files: &mut self.pending_files,
                        region,
                    };
                    let mut reply_wire = core::mem::take(&mut self.reply_wire);
                    let _ = directory::dispatch(&mut context, incoming, &mut reply_wire);
                    self.reply_wire = reply_wire;
                    self.directories.push(binding);
                    index += 1;
                }
                Err(CallError::Status(status)) if status == sys::STATUS_WOULD_BLOCK => {
                    index += 1;
                }
                Err(_) => {
                    self.directories.swap_remove(index);
                }
            }
            self.request_wire = wire;
        }
        self.directories.append(&mut self.pending_directories);
        self.files.append(&mut self.pending_files);
        Ok(did)
    }

}

impl control::MountControlHandler for MountServer {
    fn bind_root<'s>(
        &'s mut self,
        _request: control::bind_root_request,
    ) -> Result<MethodReply<'s, control::bind_root_response>, FailInvocation> {
        let (directory, resources) = self.add_directory_binding("/".into())?;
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
            return Err(fail(EINVAL));
        }
        let binding = request_resources
            .take(request.binding)
            .ok_or_else(|| fail(EINVAL))?;
        // The moved NamespaceBinding proves publication authority. The
        // in-memory worker keeps all state locally and needs no vfsd
        // reservation handle for subsequent mutations.
        drop(binding);
        self.generation = request.node.generation;
        let (directory, resources) = self.add_directory_binding("/".into())?;
        Ok(MethodReply::with_resources(
            control::bind_node_response { directory },
            resources,
        ))
    }

    fn sync<'s>(
        &'s mut self,
        _request: control::sync_request,
    ) -> Result<MethodReply<'s, control::sync_response>, FailInvocation> {
        Ok(MethodReply::new(control::sync_response {}))
    }

    fn prepare_unmount<'s>(
        &'s mut self,
        _request: control::prepare_unmount_request,
    ) -> Result<MethodReply<'s, control::prepare_unmount_response>, FailInvocation> {
        if !self.files.is_empty() || !self.pending_files.is_empty() {
            return Err(fail(EBUSY));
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
        let path = decode_path(request.path)?;
        let absolute = if path.starts_with('/') {
            path
        } else {
            format!("/{path}")
        };
        let stat = self.fs.lookup(&absolute).map_err(fail)?;
        let trimmed = absolute.trim_end_matches('/');
        let (parent_path, name) = match trimmed.rsplit_once('/') {
            Some((parent, name)) if !name.is_empty() => {
                let parent = if parent.is_empty() { "/" } else { parent };
                (parent.to_owned(), name.as_bytes().to_vec())
            }
            _ => return Err(fail(EINVAL)),
        };
        let parent = self.fs.lstat(&parent_path).map_err(fail)?;
        self.lookup_name = name;
        Ok(MethodReply::new(control::lookup_target_response {
            parent_dir: control::NodeKey {
                node_id: parent.inode,
                generation: 1,
            },
            node: control::NodeKey {
                node_id: stat.inode,
                generation: 1,
            },
            name_size: self.lookup_name.len() as u64,
            name: &self.lookup_name,
        }))
    }

    fn get_metrics<'s>(
        &'s mut self,
        _request: control::get_metrics_request,
    ) -> Result<MethodReply<'s, control::get_metrics_response>, FailInvocation> {
        Ok(MethodReply::new(control::get_metrics_response {
            value: control::MountMetrics {
                backend_generation: self.generation,
                ..Default::default()
            },
        }))
    }

    fn get_process_io<'s>(
        &'s mut self,
        _request: control::get_process_io_request,
    ) -> Result<MethodReply<'s, control::get_process_io_response>, FailInvocation> {
        Ok(MethodReply::new(control::get_process_io_response {
            value: control::ProcessIoMetrics {
                backend_generation: self.generation,
                ..Default::default()
            },
        }))
    }

    fn take_process_io<'s>(
        &'s mut self,
        _request: control::take_process_io_request,
    ) -> Result<MethodReply<'s, control::take_process_io_response>, FailInvocation> {
        Ok(MethodReply::new(control::take_process_io_response {
            value: control::ProcessIoMetrics {
                backend_generation: self.generation,
                ..Default::default()
            },
        }))
    }

    fn finish_process_io<'s>(
        &'s mut self,
        _request: control::finish_process_io_request,
    ) -> Result<MethodReply<'s, control::finish_process_io_response>, FailInvocation> {
        Ok(MethodReply::new(control::finish_process_io_response {}))
    }

    fn list_process_io<'s>(
        &'s mut self,
        _request: control::list_process_io_request,
    ) -> Result<MethodReply<'s, control::list_process_io_response>, FailInvocation> {
        Ok(MethodReply::new(control::list_process_io_response {
            value: control::ProcessIoPage::default(),
        }))
    }
}

struct DirectoryContext<'a> {
    fs: &'a mut TmpFs,
    binding: &'a mut DirBinding,
    pending_directories: &'a mut Vec<DirBinding>,
    pending_files: &'a mut Vec<FileBinding>,
    region: Option<sys::Handle>,
}

impl DirectoryContext<'_> {
    fn resolve(&self, raw: &[u8]) -> Result<String, FailInvocation> {
        resolve_path(&self.binding.base, raw)
    }

    fn open_dir(
        &mut self,
        base: String,
    ) -> Result<(ResourceSlot, ResourceTransferBuilder<'static>), FailInvocation> {
        let (client, server) = directory::create_endpoints(None).map_err(|_| fail(EIO))?;
        let client = unsafe { OwnedHandle::from_raw(client.into_raw()) };
        let mut resources = ResourceTransferBuilder::new();
        let slot = resources.push_move(client).map_err(|_| fail(EIO))?;
        self.pending_directories.push(DirBinding {
            endpoint: server,
            base,
            scratch: Vec::new(),
        });
        Ok((slot, resources))
    }

    fn open_file(
        &mut self,
        session: FileSessionId,
    ) -> Result<(ResourceSlot, ResourceTransferBuilder<'static>), FailInvocation> {
        let (client, server) = file::create_endpoints(None).map_err(|_| fail(EIO))?;
        let client = unsafe { OwnedHandle::from_raw(client.into_raw()) };
        let mut resources = ResourceTransferBuilder::new();
        let slot = resources.push_move(client).map_err(|_| fail(EIO))?;
        self.pending_files.push(FileBinding {
            endpoint: server,
            session,
            regions: servicekit::session_region::RegisteredRegionTable::default(),
        });
        Ok((slot, resources))
    }
}

impl directory::DirectoryHandler for DirectoryContext<'_> {
    fn open<'s>(
        &'s mut self,
        request: directory::open_request<'_>,
    ) -> Result<MethodReply<'s, directory::open_response>, FailInvocation> {
        let path = self.resolve(request.path)?;
        let flags = map_open_flags(request.mode, request.flags);
        let lookup = self.fs.lookup(&path);
        let (is_dir, exists) = match lookup {
            Ok(stat) => (stat.mode & S_IFMT == S_IFDIR, true),
            Err(ENOENT) => (false, false),
            Err(error) => return Err(fail(error)),
        };
        if exists && (request.flags & VFS_CREATE != 0) && (flags & OPEN_EXCL != 0) {
            return Err(fail(EEXIST));
        }
        if is_dir {
            if request.flags & VFS_TRUNCATE != 0 {
                return Err(fail(EISDIR));
            }
            let (slot, resources) = self.open_dir(path)?;
            return Ok(MethodReply::with_resources(
                directory::open_response { object: slot },
                resources,
            ));
        }
        if request.flags & VFS_OPEN_DIRECTORY != 0 {
            return Err(fail(if !exists { ENOENT } else { ENOTDIR }));
        }
        let mut open_flags = flags;
        if !exists {
            if flags & OPEN_CREATE == 0 {
                return Err(fail(ENOENT));
            }
            open_flags |= OPEN_CREATE;
        }
        let session = self.fs.open(&path, open_flags).map_err(fail)?;
        let (slot, resources) = self.open_file(session)?;
        Ok(MethodReply::with_resources(
            directory::open_response { object: slot },
            resources,
        ))
    }

    fn list<'s>(
        &'s mut self,
        request: directory::list_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, directory::list_response>, FailInvocation> {
        let window = if request.requested_bytes == 0 {
            MAX_TRANSFER
        } else {
            usize::try_from(request.requested_bytes).map_err(|_| fail(EINVAL))?
        };
        if window == 0 {
            return Ok(MethodReply::new(directory::list_response {
                next: request.offset,
                count: 0,
                bytes: 0,
            }));
        }
        let entries = self.fs.readdir(&self.binding.base).map_err(fail)?;
        let handle = region_handle(self.region)?;
        let result = servicekit::memory::with_region_write(handle, 0, window, |out| {
            let budget = out.len().min(MAX_TRANSFER);
            let mut offset = 0usize;
            let mut count = 0u64;
            let mut index = 0u64;
            for entry in entries.iter() {
                if entry.name == "." || entry.name == ".." {
                    continue;
                }
                if index < request.offset {
                    index += 1;
                    continue;
                }
                let name = entry.name.as_bytes();
                let required = 16 + name.len() + 1;
                if offset + required > budget {
                    break;
                }
                out[offset..offset + 8].copy_from_slice(&entry.inode.to_le_bytes());
                let kind = if entry.kind == NodeKind::Directory { 1u32 } else { 0u32 };
                out[offset + 8..offset + 12].copy_from_slice(&kind.to_le_bytes());
                out[offset + 12..offset + 16]
                    .copy_from_slice(&((name.len() + 1) as u32).to_le_bytes());
                out[offset + 16..offset + 16 + name.len()].copy_from_slice(name);
                out[offset + 16 + name.len()] = 0;
                offset += required;
                count += 1;
                index += 1;
            }
            Ok::<(u64, u64, u64), i64>((request.offset + count, count, offset as u64))
        });
        let (next, count, bytes) = result
            .map_err(|_| fail(EINVAL))?
            .map_err(fail)?;
        Ok(MethodReply::new(directory::list_response {
            next,
            count,
            bytes,
        }))
    }

    fn stat<'s>(
        &'s mut self,
        _request: directory::stat_request,
    ) -> Result<MethodReply<'s, directory::stat_response>, FailInvocation> {
        let stat = self.fs.lstat(&self.binding.base).map_err(fail)?;
        Ok(MethodReply::new(directory::stat_response {
            value: stat_to_directory(&stat, 1),
        }))
    }

    fn create<'s>(
        &'s mut self,
        request: directory::create_request<'_>,
    ) -> Result<MethodReply<'s, directory::create_response>, FailInvocation> {
        let path = self.resolve(request.path)?;
        if request.flags & CREATE_DIRECTORY_FLAG != 0 {
            self.fs
                .mkdir(&path, (request.mode as u32) & 0o7777)
                .map_err(fail)?;
        } else {
            let session = self
                .fs
                .open(&path, OPEN_CREATE | OPEN_EXCL | OPEN_RDWR)
                .map_err(fail)?;
            self.fs.close(session).map_err(fail)?;
        }
        Ok(MethodReply::new(directory::create_response {}))
    }

    fn remove<'s>(
        &'s mut self,
        request: directory::remove_request<'_>,
    ) -> Result<MethodReply<'s, directory::remove_response>, FailInvocation> {
        let path = self.resolve(request.path)?;
        if request.flags & 1 != 0 || request.mode & 1 != 0 {
            self.fs.rmdir(&path).map_err(fail)?;
        } else {
            self.fs.unlink(&path).map_err(fail)?;
        }
        Ok(MethodReply::new(directory::remove_response {}))
    }

    fn path<'s>(
        &'s mut self,
        _request: directory::path_request,
    ) -> Result<MethodReply<'s, directory::path_response<'s>>, FailInvocation> {
        self.binding.scratch = self.binding.base.as_bytes().to_vec();
        Ok(MethodReply::new(directory::path_response {
            path: &self.binding.scratch,
        }))
    }

    fn access<'s>(
        &'s mut self,
        request: directory::access_request<'_>,
    ) -> Result<MethodReply<'s, directory::access_response>, FailInvocation> {
        let path = self.resolve(request.path)?;
        self.fs.lookup(&path).map_err(fail)?;
        Ok(MethodReply::new(directory::access_response {}))
    }

    fn rename<'s>(
        &'s mut self,
        request: directory::rename_request<'_>,
    ) -> Result<MethodReply<'s, directory::rename_response>, FailInvocation> {
        let first = self.resolve(request.first)?;
        let second = self.resolve(request.second)?;
        self.fs.rename(&first, &second, 0).map_err(fail)?;
        Ok(MethodReply::new(directory::rename_response {}))
    }

    fn link<'s>(
        &'s mut self,
        request: directory::link_request<'_>,
    ) -> Result<MethodReply<'s, directory::link_response>, FailInvocation> {
        let first = self.resolve(request.first)?;
        let second = self.resolve(request.second)?;
        self.fs.link(&first, &second).map_err(fail)?;
        Ok(MethodReply::new(directory::link_response {}))
    }

    fn symlink<'s>(
        &'s mut self,
        request: directory::symlink_request<'_>,
    ) -> Result<MethodReply<'s, directory::symlink_response>, FailInvocation> {
        let target = decode_path(request.first)?;
        let link_path = self.resolve(request.second)?;
        self.fs.symlink(&target, &link_path).map_err(fail)?;
        Ok(MethodReply::new(directory::symlink_response {}))
    }

    fn readlink<'s>(
        &'s mut self,
        request: directory::readlink_request<'_>,
    ) -> Result<MethodReply<'s, directory::readlink_response<'s>>, FailInvocation> {
        let path = self.resolve(request.path)?;
        let target = self.fs.readlink(&path).map_err(fail)?;
        self.binding.scratch = target.into_bytes();
        Ok(MethodReply::new(directory::readlink_response {
            target: &self.binding.scratch,
        }))
    }

    fn set_current<'s>(
        &'s mut self,
        _request: directory::set_current_request,
    ) -> Result<MethodReply<'s, directory::set_current_response>, FailInvocation> {
        Ok(MethodReply::new(directory::set_current_response {}))
    }

    fn set_root<'s>(
        &'s mut self,
        _request: directory::set_root_request,
    ) -> Result<MethodReply<'s, directory::set_root_response>, FailInvocation> {
        Ok(MethodReply::new(directory::set_root_response {}))
    }

    fn clone_binding<'s>(
        &'s mut self,
        _request: directory::clone_binding_request,
    ) -> Result<MethodReply<'s, directory::clone_binding_response>, FailInvocation> {
        let base = self.binding.base.clone();
        let (slot, resources) = self.open_dir(base)?;
        Ok(MethodReply::with_resources(
            directory::clone_binding_response { directory: slot },
            resources,
        ))
    }

    fn stat_node<'s>(
        &'s mut self,
        request: directory::stat_node_request<'_>,
    ) -> Result<MethodReply<'s, directory::stat_node_response>, FailInvocation> {
        if request.flags & !LOOKUP_NOFOLLOW_FLAG != 0 {
            return Err(fail(EINVAL));
        }
        let path = self.resolve(request.path)?;
        let stat = if request.flags & LOOKUP_NOFOLLOW_FLAG != 0 {
            self.fs.lstat(&path)
        } else {
            self.fs.lookup(&path)
        }
        .map_err(fail)?;
        Ok(MethodReply::new(directory::stat_node_response {
            value: stat_to_directory(&stat, 1),
        }))
    }

    fn sync<'s>(
        &'s mut self,
        _request: directory::sync_request,
    ) -> Result<MethodReply<'s, directory::sync_response>, FailInvocation> {
        Ok(MethodReply::new(directory::sync_response {}))
    }

    fn rename_at<'s>(
        &'s mut self,
        request: directory::rename_at_request<'_>,
        request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, directory::rename_at_response>, FailInvocation> {
        let parent = request_resources
            .take(request.new_parent)
            .ok_or_else(|| fail(EINVAL))?;
        drop(parent);
        if request.flags != 0 {
            return Err(fail(EINVAL));
        }
        let first = self.resolve(request.first)?;
        let second = self.resolve(request.second)?;
        self.fs.rename(&first, &second, 0).map_err(fail)?;
        Ok(MethodReply::new(directory::rename_at_response {}))
    }

    fn link_at<'s>(
        &'s mut self,
        request: directory::link_at_request<'_>,
        request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, directory::link_at_response>, FailInvocation> {
        let parent = request_resources
            .take(request.new_parent)
            .ok_or_else(|| fail(EINVAL))?;
        drop(parent);
        if request.flags & !1 != 0 {
            return Err(fail(EINVAL));
        }
        let first = self.resolve(request.first)?;
        let second = self.resolve(request.second)?;
        self.fs.link(&first, &second).map_err(fail)?;
        Ok(MethodReply::new(directory::link_at_response {}))
    }

    fn set_metadata<'s>(
        &'s mut self,
        request: directory::set_metadata_request<'_>,
    ) -> Result<MethodReply<'s, directory::set_metadata_response>, FailInvocation> {
        if request.flags & !LOOKUP_NOFOLLOW_FLAG != 0 {
            return Err(fail(EINVAL));
        }
        let update = request.update;
        if update.mask & !0x1f != 0 {
            return Err(fail(EINVAL));
        }
        let path = self.resolve(request.path)?;
        let nofollow = request.flags & LOOKUP_NOFOLLOW_FLAG != 0;
        self.fs
            .set_metadata_path(
                &path,
                update.mask,
                update.mode,
                (update.access_seconds, update.access_nanoseconds),
                (update.modify_seconds, update.modify_nanoseconds),
                update.uid,
                update.gid,
                nofollow,
            )
            .map_err(fail)?;
        Ok(MethodReply::new(directory::set_metadata_response {}))
    }

    fn clone_scoped<'s>(
        &'s mut self,
        request: directory::clone_scoped_request,
    ) -> Result<MethodReply<'s, directory::clone_scoped_response>, FailInvocation> {
        if request.scope_flags & !7 != 0 {
            return Err(fail(EINVAL));
        }
        let reply = self.clone_binding(directory::clone_binding_request {})?;
        Ok(MethodReply::with_resources(
            directory::clone_scoped_response {
                directory: reply.response.directory,
            },
            reply.resources,
        ))
    }
}

struct FileContext<'a> {
    fs: &'a mut TmpFs,
    binding: &'a mut FileBinding,
    region: Option<sys::Handle>,
}

impl FileContext<'_> {
    fn description(&self) -> Result<OpenDescription, FailInvocation> {
        self.fs
            .description(self.binding.session)
            .cloned()
            .ok_or_else(|| fail(EBADF))
    }

    fn transfer_size(size: u64) -> Result<usize, FailInvocation> {
        let size = usize::try_from(size).map_err(|_| fail(EINVAL))?;
        if size > MAX_TRANSFER {
            return Err(fail(EINVAL));
        }
        Ok(size)
    }

    fn whence(whence: u64) -> Result<i32, FailInvocation> {
        match whence {
            0 => Ok(SEEK_CUR),
            1 => Ok(SEEK_SET),
            2 => Ok(SEEK_END),
            _ => Err(fail(EINVAL)),
        }
    }
}

impl file::FileHandler for FileContext<'_> {
    fn set_metadata<'s>(
        &'s mut self,
        request: file::set_metadata_request,
    ) -> Result<MethodReply<'s, file::set_metadata_response>, FailInvocation> {
        let update = request.update;
        if update.mask & !0x1f != 0 {
            return Err(fail(EINVAL));
        }
        self.fs
            .fset_metadata(
                self.binding.session,
                update.mask,
                update.mode,
                (update.access_seconds, update.access_nanoseconds),
                (update.modify_seconds, update.modify_nanoseconds),
                update.uid,
                update.gid,
            )
            .map_err(fail)?;
        Ok(MethodReply::new(file::set_metadata_response {}))
    }

    fn pread<'s>(
        &'s mut self,
        request: file::pread_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::pread_response>, FailInvocation> {
        let size = Self::transfer_size(request.size)?;
        if size == 0 {
            return Ok(MethodReply::new(file::pread_response { count: 0 }));
        }
        let handle = region_handle(self.region)?;
        let count = servicekit::memory::with_region_write(handle, 0, size, |out| {
            self.fs.read_at(self.binding.session, request.offset, out)
        })
        .map_err(|_| fail(EINVAL))?
        .map_err(fail)?;
        Ok(MethodReply::new(file::pread_response {
            count: count as u64,
        }))
    }

    fn pwrite<'s>(
        &'s mut self,
        request: file::pwrite_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::pwrite_response>, FailInvocation> {
        let size = Self::transfer_size(request.size)?;
        if size == 0 {
            return Ok(MethodReply::new(file::pwrite_response { count: 0 }));
        }
        let handle = region_handle(self.region)?;
        let count = servicekit::memory::with_region_read(handle, 0, size, |data| {
            self.fs.write_at(self.binding.session, request.offset, data)
        })
        .map_err(|_| fail(EINVAL))?
        .map_err(fail)?;
        Ok(MethodReply::new(file::pwrite_response {
            count: count as u64,
        }))
    }

    fn seek<'s>(
        &'s mut self,
        request: file::seek_request,
    ) -> Result<MethodReply<'s, file::seek_response>, FailInvocation> {
        let whence = Self::whence(request.whence)?;
        let offset = self
            .fs
            .seek(self.binding.session, request.offset, whence)
            .map_err(fail)?;
        Ok(MethodReply::new(file::seek_response { offset }))
    }

    fn stat<'s>(
        &'s mut self,
        _request: file::stat_request,
    ) -> Result<MethodReply<'s, file::stat_response>, FailInvocation> {
        let description = self.description()?;
        let stat = self.fs.stat_inode(description.inode).map_err(fail)?;
        Ok(MethodReply::new(file::stat_response {
            value: stat_to_file(&stat, 1),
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
        self.fs
            .ftruncate(self.binding.session, request.length)
            .map_err(fail)?;
        Ok(MethodReply::new(file::truncate_response {}))
    }

    fn allocate<'s>(
        &'s mut self,
        _request: file::allocate_request,
    ) -> Result<MethodReply<'s, file::allocate_response>, FailInvocation> {
        Ok(MethodReply::new(file::allocate_response {}))
    }

    fn get_flags<'s>(
        &'s mut self,
        _request: file::get_flags_request,
    ) -> Result<MethodReply<'s, file::get_flags_response>, FailInvocation> {
        let description = self.description()?;
        let mut flags = 0u64;
        if description.flags & OPEN_NONBLOCK != 0 {
            flags |= 1;
        }
        if description.flags & OPEN_APPEND != 0 {
            flags |= 2;
        }
        Ok(MethodReply::new(file::get_flags_response { flags }))
    }

    fn set_flags<'s>(
        &'s mut self,
        request: file::set_flags_request,
    ) -> Result<MethodReply<'s, file::set_flags_response>, FailInvocation> {
        if request.flags & !3 != 0 {
            return Err(fail(EINVAL));
        }
        let old = self.description()?.flags;
        let mut flags = old & OPEN_ACCMODE;
        if request.flags & 1 != 0 {
            flags |= OPEN_NONBLOCK;
        }
        if request.flags & 2 != 0 {
            flags |= OPEN_APPEND;
        }
        self.fs.set_flags(self.binding.session, flags).map_err(fail)?;
        Ok(MethodReply::new(file::set_flags_response {}))
    }

    fn device_control<'s>(
        &'s mut self,
        _request: file::device_control_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::device_control_response>, FailInvocation> {
        Err(fail(EOPNOTSUPP))
    }

    fn read<'s>(
        &'s mut self,
        request: file::read_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::read_response>, FailInvocation> {
        let size = Self::transfer_size(request.size)?;
        if size == 0 {
            return Ok(MethodReply::new(file::read_response { count: 0 }));
        }
        let handle = region_handle(self.region)?;
        let count = servicekit::memory::with_region_write(handle, 0, size, |out| {
            self.fs.read(self.binding.session, out)
        })
        .map_err(|_| fail(EINVAL))?
        .map_err(fail)?;
        Ok(MethodReply::new(file::read_response {
            count: count as u64,
        }))
    }

    fn write<'s>(
        &'s mut self,
        request: file::write_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::write_response>, FailInvocation> {
        let size = Self::transfer_size(request.size)?;
        if size == 0 {
            return Ok(MethodReply::new(file::write_response { count: 0 }));
        }
        let handle = region_handle(self.region)?;
        let count = servicekit::memory::with_region_read(handle, 0, size, |data| {
            self.fs.write(self.binding.session, data)
        })
        .map_err(|_| fail(EINVAL))?
        .map_err(fail)?;
        Ok(MethodReply::new(file::write_response {
            count: count as u64,
        }))
    }

    fn preadv<'s>(
        &'s mut self,
        request: file::preadv_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::preadv_response>, FailInvocation> {
        let size = Self::transfer_size(request.size)?;
        if request.layout.segment_count > 16 {
            return Err(fail(EINVAL));
        }
        if size == 0 {
            return Ok(MethodReply::new(file::preadv_response { count: 0 }));
        }
        let handle = region_handle(self.region)?;
        let count = servicekit::memory::with_region_write(handle, 0, size, |out| {
            self.fs.read_at(self.binding.session, request.offset, out)
        })
        .map_err(|_| fail(EINVAL))?
        .map_err(fail)?;
        Ok(MethodReply::new(file::preadv_response {
            count: count as u64,
        }))
    }

    fn pwritev<'s>(
        &'s mut self,
        request: file::pwritev_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::pwritev_response>, FailInvocation> {
        let size = Self::transfer_size(request.size)?;
        if request.layout.segment_count > 16 {
            return Err(fail(EINVAL));
        }
        if size == 0 {
            return Ok(MethodReply::new(file::pwritev_response { count: 0 }));
        }
        let handle = region_handle(self.region)?;
        let count = servicekit::memory::with_region_read(handle, 0, size, |data| {
            self.fs.write_at(self.binding.session, request.offset, data)
        })
        .map_err(|_| fail(EINVAL))?
        .map_err(fail)?;
        Ok(MethodReply::new(file::pwritev_response {
            count: count as u64,
        }))
    }

    fn readv<'s>(
        &'s mut self,
        request: file::readv_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::readv_response>, FailInvocation> {
        let size = Self::transfer_size(request.size)?;
        if request.layout.segment_count > 16 {
            return Err(fail(EINVAL));
        }
        if size == 0 {
            return Ok(MethodReply::new(file::readv_response { count: 0 }));
        }
        let handle = region_handle(self.region)?;
        let count = servicekit::memory::with_region_write(handle, 0, size, |out| {
            self.fs.read(self.binding.session, out)
        })
        .map_err(|_| fail(EINVAL))?
        .map_err(fail)?;
        Ok(MethodReply::new(file::readv_response {
            count: count as u64,
        }))
    }

    fn writev<'s>(
        &'s mut self,
        request: file::writev_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::writev_response>, FailInvocation> {
        let size = Self::transfer_size(request.size)?;
        if request.layout.segment_count > 16 {
            return Err(fail(EINVAL));
        }
        if size == 0 {
            return Ok(MethodReply::new(file::writev_response { count: 0 }));
        }
        let handle = region_handle(self.region)?;
        let count = servicekit::memory::with_region_read(handle, 0, size, |data| {
            self.fs.write(self.binding.session, data)
        })
        .map_err(|_| fail(EINVAL))?
        .map_err(fail)?;
        Ok(MethodReply::new(file::writev_response {
            count: count as u64,
        }))
    }

    fn materialize<'s>(
        &'s mut self,
        _request: file::materialize_request,
    ) -> Result<MethodReply<'s, file::materialize_response>, FailInvocation> {
        Err(fail(EOPNOTSUPP))
    }

    fn flock<'s>(
        &'s mut self,
        request: file::flock_request,
    ) -> Result<MethodReply<'s, file::flock_response>, FailInvocation> {
        if request.flags & !1 != 0 || !matches!(request.operation, 1..=3) {
            return Err(fail(EINVAL));
        }
        let outcome = self
            .fs
            .flock(self.binding.session, request.operation, request.flags, 0)
            .map_err(fail)?;
        match outcome {
            crate::core::LockRequestOutcome::Granted => {
                let _ = self.fs.flush_lock_grants();
                Ok(MethodReply::new(file::flock_response {}))
            }
            crate::core::LockRequestOutcome::WouldBlock => Err(fail(-11)),
            crate::core::LockRequestOutcome::Queued { request_id } => {
                let _ = self.fs.cancel_flock(self.binding.session, request_id);
                Err(fail(-11))
            }
        }
    }

    fn register_region<'s>(
        &'s mut self,
        request: file::register_region_request,
        _request_resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, file::register_region_response>, FailInvocation> {
        let size = usize::try_from(request.size).map_err(|_| fail(EINVAL))?;
        let handle = region_handle(self.region)?;
        let region_id = self
            .binding
            .regions
            .register_from_raw_handle(handle, size, request.rights)
            .map_err(|err| {
                use servicekit::session_region::RegionError;
                match err {
                    RegionError::InvalidArgument | RegionError::Memory(_) => fail(EINVAL),
                    RegionError::AccessDenied => fail(-13),
                    RegionError::NotFound => fail(-2),
                    RegionError::QuotaExceeded => fail(-12),
                }
            })?;
        Ok(MethodReply::new(file::register_region_response { region_id }))
    }

    fn unregister_region<'s>(
        &'s mut self,
        request: file::unregister_region_request,
    ) -> Result<MethodReply<'s, file::unregister_region_response>, FailInvocation> {
        self.binding
            .regions
            .unregister(request.region_id)
            .map_err(|_| fail(-2))?;
        Ok(MethodReply::new(file::unregister_region_response {}))
    }

    fn pread_registered<'s>(
        &'s mut self,
        request: file::pread_registered_request,
    ) -> Result<MethodReply<'s, file::pread_registered_response>, FailInvocation> {
        let size = Self::transfer_size(request.size)?;
        if size == 0 {
            return Ok(MethodReply::new(file::pread_registered_response { count: 0 }));
        }
        const FILE_REGISTERED_USE_CURSOR: u64 = 1 << 1;
        let use_cursor = (request.flags & FILE_REGISTERED_USE_CURSOR) != 0;
        let region = self
            .binding
            .regions
            .get(request.region_id)
            .map_err(|_| fail(-2))?;
        let count = region
            .with_write_slice(request.region_offset, size, |out| {
                if use_cursor {
                    self.fs.read(self.binding.session, out)
                } else {
                    self.fs.read_at(self.binding.session, request.offset, out)
                }
            })
            .map_err(|err| {
                use servicekit::session_region::RegionError;
                match err {
                    RegionError::AccessDenied => fail(-13),
                    _ => fail(EINVAL),
                }
            })?
            .map_err(fail)?;
        Ok(MethodReply::new(file::pread_registered_response {
            count: count as u64,
        }))
    }

    fn pwrite_registered<'s>(
        &'s mut self,
        request: file::pwrite_registered_request,
    ) -> Result<MethodReply<'s, file::pwrite_registered_response>, FailInvocation> {
        let size = Self::transfer_size(request.size)?;
        if size == 0 {
            return Ok(MethodReply::new(file::pwrite_registered_response { count: 0 }));
        }
        const FILE_REGISTERED_USE_CURSOR: u64 = 1 << 1;
        let use_cursor = (request.flags & FILE_REGISTERED_USE_CURSOR) != 0;
        let region = self
            .binding
            .regions
            .get(request.region_id)
            .map_err(|_| fail(-2))?;
        let count = region
            .with_read_slice(request.region_offset, size, |data| {
                if use_cursor {
                    self.fs.write(self.binding.session, data)
                } else {
                    self.fs.write_at(self.binding.session, request.offset, data)
                }
            })
            .map_err(|err| {
                use servicekit::session_region::RegionError;
                match err {
                    RegionError::AccessDenied => fail(-13),
                    _ => fail(EINVAL),
                }
            })?
            .map_err(fail)?;
        Ok(MethodReply::new(file::pwrite_registered_response {
            count: count as u64,
        }))
    }
}

async fn create_mount_point() {
    let Some((root_raw, cwd_raw)) = servicekit::take_root_and_current() else {
        log::warn!("tmpfsd: no system root bootstrap; assuming /tmp exists");
        return;
    };
    if cwd_raw != sys::HANDLE_INVALID && cwd_raw != root_raw {
        let _ = unsafe { OwnedHandle::from_raw(cwd_raw) };
    }
    if root_raw == sys::HANDLE_INVALID {
        return;
    }
    let endpoint = unsafe { ProtocolClientEndpoint::from_raw(root_raw) };
    let request = directory::create_request {
        mode: 0o755,
        flags: CREATE_DIRECTORY_FLAG,
        path: b"/tmp",
    };
    let mut request_wire = [0_u8; 128];
    let Ok(mut invocation) = directory::submit_create(
        &endpoint,
        &request,
        ResourceTransferBuilder::new(),
        &mut request_wire,
        0,
    ) else {
        log::warn!("tmpfsd: could not submit /tmp creation");
        return;
    };
    if servicekit::wait_for_completion(invocation.get(), u64::MAX) {
        let mut response_wire = [0_u8; 64];
        if let Err(error) = directory::take_create(&mut invocation, &mut response_wire) {
            if !matches!(error, CallError::Outcome { protocol_error: -17, .. }) {
                log::warn!("tmpfsd: create /tmp returned {error:?}");
            }
        }
    }
}

pub async fn run(context: Context) -> i64 {
    create_mount_point().await;
    let directory = context.service_directory();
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
            log::error!("tmpfsd: vfs mount authority unavailable: {error:?}");
            return 1;
        }
    };
    let request = vfs::prepare_mount_request {
        target_size: crate::TMPFS_MOUNT_POINT.len() as u64,
        target: crate::TMPFS_MOUNT_POINT.as_bytes(),
        flags: 0,
    };
    let mut request_wire = vec![0_u8; 256];
    let request_bytes = match vfs::encode_prepare_mount_request(&request, &mut request_wire) {
        Ok(bytes) => bytes,
        Err(error) => {
            log::error!("tmpfsd: prepare_mount encoding failed: {error:?}");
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
            log::error!("tmpfsd: prepare_mount failed: {error:?}");
            return 1;
        }
    };
    if !prepared.is_success() {
        log::error!(
            "tmpfsd: prepare_mount rejected protocol_error={}",
            prepared.protocol_error
        );
        return 1;
    }
    let prepared_value = match vfs::decode_prepare_mount_response(&prepared.payload) {
        Ok(value) => value,
        Err(error) => {
            log::error!("tmpfsd: prepare_mount response malformed: {error:?}");
            return 1;
        }
    };
    let control = match prepared.take_resource(prepared_value.control) {
        Some(resource) => resource,
        None => {
            log::error!("tmpfsd: prepare_mount omitted MountControl");
            return 1;
        }
    };
    let ticket = match prepared.take_resource(prepared_value.ticket) {
        Some(resource) => resource,
        None => {
            log::error!("tmpfsd: prepare_mount omitted MountTicket");
            return 1;
        }
    };
    let control = match control.into_owned_handle() {
        Ok(handle) => handle,
        Err(error) => {
            log::error!("tmpfsd: MountControl ownership transfer failed: {error:?}");
            return 1;
        }
    };
    let ticket = match Client::from_resource(ticket, &mount_ticket::protocol_descriptor()) {
        Ok(client) => client,
        Err(error) => {
            log::error!("tmpfsd: MountTicket adoption failed: {error:?}");
            return 1;
        }
    };
    let mut mount_server = unsafe { MountServer::from_raw(control.into_raw()) };
    let mut fs_type = [0_u8; 32];
    fs_type[..5].copy_from_slice(b"tmpfs");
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
            log::error!("tmpfsd: MountTicket commit encoding failed: {error:?}");
            return 1;
        }
    };
    let mut commit = Box::pin(ticket.invoke(
        mount_ticket::METHOD_COMMIT,
        &commit_wire[..commit_bytes],
        &[],
        &[],
    ));
    let mut readiness = servicekit::ReadinessSet::new();
    let mut handles = Vec::with_capacity(64);
    let mount_info = loop {
        loop {
            match mount_server.serve_once() {
                Ok(true) => {}
                Ok(false) => break,
                Err(status) => {
                    log::error!("tmpfsd: MountControl service failed: {status}");
                    return 1;
                }
            }
        }
        handles.clear();
        handles.extend(mount_server.wait_handles());
        if let Err(status) = readiness.refresh(&handles) {
            log::error!("tmpfsd: MountControl readiness registration failed: {status}");
            return 1;
        }
        tokio::select! {
            biased;
            response = &mut commit => {
                let response = match response {
                    Ok(response) => response,
                    Err(error) => {
                        log::error!("tmpfsd: MountTicket commit failed: {error:?}");
                        return 1;
                    }
                };
                if !response.is_success() {
                    log::error!(
                        "tmpfsd: MountTicket commit rejected protocol_error={}",
                        response.protocol_error
                    );
                    return 1;
                }
                break match mount_ticket::decode_commit_response(&response.payload) {
                    Ok(value) => value.value,
                    Err(error) => {
                        log::error!("tmpfsd: commit response malformed: {error:?}");
                        return 1;
                    }
                };
            }
            ready = readiness.wait(None) => {
                match ready {
                    Ok(event) => readiness.clear(event.index),
                    Err(status) => {
                        log::error!("tmpfsd: MountControl readiness wait failed: {status}");
                        return 1;
                    }
                }
            }
        }
    };
    log::info!(
        "tmpfsd: mounted {} mount={} generation={}",
        crate::TMPFS_MOUNT_POINT,
        mount_info.mount_id,
        mount_info.backend_generation
    );
    let listener = match servicekit::publish_listener(
        context.service_directory_handle(),
        crate::TMPFS_URI,
        &directory::protocol_descriptor(),
    ) {
        Ok(listener) => listener,
        Err(status) => {
            log::error!("tmpfsd: publish failed: {status}");
            return 1;
        }
    };
    log::info!("tmpfsd ready uri={}", crate::TMPFS_URI);
    loop {
        let mut did_work = false;
        loop {
            match servicekit::accept_listener(&listener) {
                Ok(endpoint) => {
                    mount_server.add_directory_endpoint(endpoint);
                    did_work = true;
                }
                Err(CallError::Status(status)) if status == sys::STATUS_WOULD_BLOCK => break,
                Err(CallError::Status(status)) if status == sys::STATUS_PEER_CLOSED => return 0,
                Err(error) => {
                    log::error!("tmpfsd: listener accept failed: {error:?}");
                    return 1;
                }
            }
        }
        loop {
            match mount_server.serve_once() {
                Ok(true) => did_work = true,
                Ok(false) => break,
                Err(status) => {
                    log::error!("tmpfsd: worker service failed: {status}");
                    return 1;
                }
            }
        }
        if mount_server.is_stopped() {
            return 0;
        }
        if did_work {
            continue;
        }
        handles.clear();
        handles.push(listener.get());
        handles.extend(mount_server.wait_handles());
        if readiness.refresh(&handles).is_err() {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            continue;
        }
        match readiness.wait(None).await {
            Ok(event) => readiness.clear(event.index),
            Err(status) => {
                log::error!("tmpfsd: readiness wait failed: {status}");
                return 1;
            }
        }
    }
}
