//! NaOS `authd` daemon: serves `UserDirectory` (naos://system/user-dir),
//! `AuthService` (naos://system/auth), and `AuthAdmin` (naos://system/auth/admin).

use std::cell::RefCell;
use std::rc::Rc;

use naos_idl::{
    CallError, FailInvocation, MethodReply, OwnedHandle, ProtocolClientEndpoint,
    ProtocolServerEndpoint, ReceivedResources, ResourceTransferBuilder,
    auth_admin::{self, AuthAdminHandler},
    auth_service::{self, AuthServiceHandler},
    directory,
    entropy_source,
    fifo_manager,
    file,
    log_service,
    net_stack,
    process,
    pseudo_device,
    rtc_clock,
    service_directory,
    shared_memory_manager,
    stream,
    system_info,
    unix_socket_manager,
    user_directory::{self, UserDirectoryHandler},
};
use naos_sys as sys;
use servicekit::Context;
use servicekit::managed_boot::{Grant, GrantOperation, encode_grants};

use crate::crypto;
use crate::store::{AuthStore, GroupRecord, UserRecord, EINVAL, ENOENT, EPERM};

pub const USER_DIRECTORY_URI: &str = "naos://system/user-dir";
pub const AUTH_SERVICE_URI: &str = "naos://system/auth";
pub const AUTH_ADMIN_URI: &str = "naos://system/auth/admin";
const STORE_PATH: &str = "/etc/auth/store.toml";

fn copy_str_into<const N: usize>(s: &str) -> ([u8; N], u32) {
    let mut buf = [0u8; N];
    let bytes = s.as_bytes();
    let len = bytes.len().min(N);
    buf[..len].copy_from_slice(&bytes[..len]);
    (buf, len as u32)
}

fn str_from_fixed(bytes: &[u8], len: u32) -> Result<&str, FailInvocation> {
    let n = (len as usize).min(bytes.len());
    core::str::from_utf8(&bytes[..n]).map_err(|_| FailInvocation::domain(-EINVAL))
}

fn user_to_wire(u: &UserRecord) -> user_directory::UserInfo {
    let (name, name_len) = copy_str_into::<64>(&u.name);
    let (home, home_len) = copy_str_into::<256>(&u.home);
    let (shell, shell_len) = copy_str_into::<256>(&u.shell);
    user_directory::UserInfo {
        uid: u.uid,
        primary_gid: u.primary_gid,
        flags: u.flags,
        name_len,
        name,
        home_len,
        home,
        shell_len,
        shell,
    }
}

fn group_to_wire(g: &GroupRecord) -> user_directory::GroupInfo {
    let (name, name_len) = copy_str_into::<64>(&g.name);
    let mut member_uids = [0u32; 64];
    let count = g.members.len().min(64);
    member_uids[..count].copy_from_slice(&g.members[..count]);
    user_directory::GroupInfo {
        gid: g.gid,
        name_len,
        name,
        member_count: count as u32,
        member_uids,
    }
}

fn generate_salt() -> [u8; 16] {
    let mut salt = [0u8; 16];
    #[cfg(target_os = "naos")]
    {
        let rc = unsafe { sys::_s_getrandom(salt.as_mut_ptr(), salt.len(), 0) };
        if rc == 0 {
            return salt;
        }
    }
    let mut seed = servicekit::monotonic_ticks() ^ 0x9e37_79b9_7f4a_7c15;
    for chunk in salt.chunks_exact_mut(8) {
        seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        chunk.copy_from_slice(&seed.to_le_bytes());
    }
    salt
}

struct SharedState {
    store: AuthStore,
    service_directory: sys::Handle,
    root_directory: sys::Handle,
}

impl SharedState {
    fn persist(&self) {
        if let Ok(text) = self.store.to_toml() {
            let _ = std::fs::create_dir_all("/etc/auth");
            let tmp = "/etc/auth/store.toml.tmp";
            if std::fs::write(tmp, text.as_bytes()).is_ok() {
                let _ = std::fs::rename(tmp, STORE_PATH);
            }
        }
    }
}

struct UserDirCtx {
    state: Rc<RefCell<SharedState>>,
}

impl UserDirectoryHandler for UserDirCtx {
    fn lookup_user_by_uid<'s>(
        &'s mut self,
        request: user_directory::lookup_user_by_uid_request,
    ) -> Result<MethodReply<'s, user_directory::lookup_user_by_uid_response>, FailInvocation> {
        let st = self.state.borrow();
        let u = st
            .store
            .lookup_user_by_uid(request.uid)
            .ok_or_else(|| FailInvocation::domain(-ENOENT))?;
        Ok(MethodReply::new(
            user_directory::lookup_user_by_uid_response {
                user: user_to_wire(u),
            },
        ))
    }

    fn lookup_user_by_name<'s>(
        &'s mut self,
        request: user_directory::lookup_user_by_name_request,
    ) -> Result<MethodReply<'s, user_directory::lookup_user_by_name_response>, FailInvocation> {
        let name = str_from_fixed(&request.name, request.name_len)?;
        let st = self.state.borrow();
        let u = st
            .store
            .lookup_user_by_name(name)
            .ok_or_else(|| FailInvocation::domain(-ENOENT))?;
        Ok(MethodReply::new(
            user_directory::lookup_user_by_name_response {
                user: user_to_wire(u),
            },
        ))
    }

    fn lookup_group_by_gid<'s>(
        &'s mut self,
        request: user_directory::lookup_group_by_gid_request,
    ) -> Result<MethodReply<'s, user_directory::lookup_group_by_gid_response>, FailInvocation> {
        let st = self.state.borrow();
        let g = st
            .store
            .lookup_group_by_gid(request.gid)
            .ok_or_else(|| FailInvocation::domain(-ENOENT))?;
        Ok(MethodReply::new(
            user_directory::lookup_group_by_gid_response {
                group: group_to_wire(g),
            },
        ))
    }

    fn lookup_group_by_name<'s>(
        &'s mut self,
        request: user_directory::lookup_group_by_name_request,
    ) -> Result<MethodReply<'s, user_directory::lookup_group_by_name_response>, FailInvocation> {
        let name = str_from_fixed(&request.name, request.name_len)?;
        let st = self.state.borrow();
        let g = st
            .store
            .lookup_group_by_name(name)
            .ok_or_else(|| FailInvocation::domain(-ENOENT))?;
        Ok(MethodReply::new(
            user_directory::lookup_group_by_name_response {
                group: group_to_wire(g),
            },
        ))
    }

    fn list_users<'s>(
        &'s mut self,
        request: user_directory::list_users_request,
        resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, user_directory::list_users_response>, FailInvocation> {
        let handle = resources
            .take(request.buffer)
            .ok_or_else(|| FailInvocation::domain(-EINVAL))?;
        let st = self.state.borrow();
        let users = st
            .store
            .list_users(request.after_uid, request.max_count.min(64) as usize);
        let mut out = String::new();
        let mut next_uid = request.after_uid;
        let mut written = 0u32;
        for u in &users {
            let line = format!(
                "{}:{}:{}:{}:{}\n",
                u.uid, u.primary_gid, u.name, u.home, u.shell
            );
            if out.len() + line.len() > 4096 {
                break;
            }
            out.push_str(&line);
            next_uid = u.uid;
            written += 1;
        }
        let mut map_frame = sys::MemoryMapFrame {
            struct_size: core::mem::size_of::<sys::MemoryMapFrame>() as u32,
            flags: sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE | sys::MEMORY_MAP_SHARED,
            object: handle.get(),
            length: 4096,
            ..sys::MemoryMapFrame::default()
        };
        let map_st = unsafe { sys::_na_memory_map(&mut map_frame) };
        if map_st == sys::STATUS_OK && map_frame.address != 0 {
            unsafe {
                let dst = core::slice::from_raw_parts_mut(map_frame.address as *mut u8, 4096);
                let n = out.len().min(4095);
                dst[..n].copy_from_slice(&out.as_bytes()[..n]);
                dst[n] = 0;
                let mut unmap = sys::MemoryUnmapFrame {
                    struct_size: core::mem::size_of::<sys::MemoryUnmapFrame>() as u32,
                    address: map_frame.address,
                    length: 4096,
                    ..sys::MemoryUnmapFrame::default()
                };
                let _ = sys::_na_memory_unmap(&mut unmap);
            }
        }
        Ok(MethodReply::new(user_directory::list_users_response {
            count: written,
            next_after_uid: next_uid,
        }))
    }
}

struct AuthSvcCtx {
    state: Rc<RefCell<SharedState>>,
    caller_euid: u32,
}

impl AuthServiceHandler for AuthSvcCtx {
    fn open_session<'s>(
        &'s mut self,
        request: auth_service::open_session_request<'_>,
        resources: &mut ReceivedResources,
    ) -> Result<MethodReply<'s, auth_service::open_session_response>, FailInvocation> {
        let target_name = str_from_fixed(&request.target_name, request.target_name_len)?;
        let sudo_policy = (request.flags & 2) != 0;
        let mut secret_copy = request.secret.to_vec();
        let target = {
            let mut st = self.state.borrow_mut();
            let res = st
                .store
                .authorize_session(self.caller_euid, target_name, &secret_copy, sudo_policy);
            crypto::zeroize_bytes(&mut secret_copy);
            res.map_err(|e| FailInvocation::domain(-e))?
        };
        let groups = self.state.borrow().store.groups_for_uid(target.uid);
        let exec_path = if request.exec_path.is_empty() {
            target.shell.clone()
        } else {
            core::str::from_utf8(request.exec_path)
                .map_err(|_| FailInvocation::domain(-EINVAL))?
                .to_owned()
        };

        let stdin_h = resources
            .take(request.stdin_handle)
            .ok_or_else(|| FailInvocation::domain(-EINVAL))?;
        let stdout_h = resources
            .take(request.stdout_handle)
            .ok_or_else(|| FailInvocation::domain(-EINVAL))?;
        let stderr_h = resources
            .take(request.stderr_handle)
            .ok_or_else(|| FailInvocation::domain(-EINVAL))?;
        let cwd_h = resources
            .take(request.cwd)
            .ok_or_else(|| FailInvocation::domain(-EINVAL))?;

        let interactive_login = (request.flags & 1) != 0;
        let child_proc = spawn_with_credentials(
            self.state.borrow().root_directory,
            self.state.borrow().service_directory,
            &target,
            &groups,
            &exec_path,
            request.argv_bytes,
            interactive_login,
            stdin_h,
            stdout_h,
            stderr_h,
            cwd_h,
        )
        .map_err(|e| FailInvocation::domain(-e))?;

        let mut out_resources = ResourceTransferBuilder::new();
        let slot = out_resources
            .push_move(child_proc)
            .map_err(|_| FailInvocation::domain(-EINVAL))?;
        Ok(MethodReply::with_resources(
            auth_service::open_session_response {
                process: slot,
                uid: target.uid,
                gid: target.primary_gid,
            },
            out_resources,
        ))
    }

    fn change_password<'s>(
        &'s mut self,
        request: auth_service::change_password_request<'_>,
    ) -> Result<MethodReply<'s, auth_service::change_password_response>, FailInvocation> {
        let mut old_buf = request.old_secret.to_vec();
        let mut new_buf = request.new_secret.to_vec();
        let salt = generate_salt();
        let res = {
            let mut st = self.state.borrow_mut();
            let r = st.store.change_password(
                self.caller_euid,
                request.target_uid,
                &old_buf,
                &new_buf,
                &salt,
            );
            if r.is_ok() {
                st.persist();
            }
            r
        };
        crypto::zeroize_bytes(&mut old_buf);
        crypto::zeroize_bytes(&mut new_buf);
        res.map_err(|e| FailInvocation::domain(-e))?;
        Ok(MethodReply::new(auth_service::change_password_response {}))
    }

    fn verify_credentials<'s>(
        &'s mut self,
        request: auth_service::verify_credentials_request<'_>,
    ) -> Result<MethodReply<'s, auth_service::verify_credentials_response>, FailInvocation> {
        let name = str_from_fixed(&request.name, request.name_len)?;
        let mut secret_copy = request.secret.to_vec();
        let res = {
            let mut st = self.state.borrow_mut();
            st.store.verify_credentials(name, &secret_copy)
        };
        crypto::zeroize_bytes(&mut secret_copy);
        let uid = res.map_err(|e| FailInvocation::domain(-e))?;
        Ok(MethodReply::new(
            auth_service::verify_credentials_response { uid },
        ))
    }
}

struct AuthAdminCtx {
    state: Rc<RefCell<SharedState>>,
    caller_euid: u32,
}

impl AuthAdminHandler for AuthAdminCtx {
    fn create_user<'s>(
        &'s mut self,
        request: auth_admin::create_user_request<'_>,
    ) -> Result<MethodReply<'s, auth_admin::create_user_response>, FailInvocation> {
        if self.caller_euid != 0 {
            return Err(FailInvocation::domain(-EPERM));
        }
        let spec = UserRecord {
            uid: request.spec.uid,
            primary_gid: request.spec.primary_gid,
            flags: request.spec.flags,
            name: str_from_fixed(&request.spec.name, request.spec.name_len)?.to_owned(),
            home: str_from_fixed(&request.spec.home, request.spec.home_len)?.to_owned(),
            shell: str_from_fixed(&request.spec.shell, request.spec.shell_len)?.to_owned(),
        };
        let salt = generate_salt();
        let mut secret = request.initial_secret.to_vec();
        let assigned_uid = {
            let mut st = self.state.borrow_mut();
            let pw = if secret.is_empty() {
                None
            } else {
                Some(secret.as_slice())
            };
            let res = st.store.create_user(spec, pw, &salt);
            if res.is_ok() {
                st.persist();
            }
            res
        };
        crypto::zeroize_bytes(&mut secret);
        let assigned_uid = assigned_uid.map_err(|e| FailInvocation::domain(-e))?;
        Ok(MethodReply::new(auth_admin::create_user_response {
            assigned_uid,
        }))
    }

    fn update_user<'s>(
        &'s mut self,
        request: auth_admin::update_user_request,
    ) -> Result<MethodReply<'s, auth_admin::update_user_response>, FailInvocation> {
        if self.caller_euid != 0 {
            return Err(FailInvocation::domain(-EPERM));
        }
        let name = str_from_fixed(&request.spec.name, request.spec.name_len)?.to_string();
        let home = str_from_fixed(&request.spec.home, request.spec.home_len)?.to_string();
        let shell = str_from_fixed(&request.spec.shell, request.spec.shell_len)?.to_string();
        let mut st = self.state.borrow_mut();
        st.store
            .update_user(
                request.uid,
                request.mask,
                request.spec.primary_gid,
                request.spec.flags,
                &name,
                &home,
                &shell,
            )
            .map_err(|e| FailInvocation::domain(-e))?;
        st.persist();
        Ok(MethodReply::new(auth_admin::update_user_response {}))
    }

    fn delete_user<'s>(
        &'s mut self,
        request: auth_admin::delete_user_request,
    ) -> Result<MethodReply<'s, auth_admin::delete_user_response>, FailInvocation> {
        if self.caller_euid != 0 {
            return Err(FailInvocation::domain(-EPERM));
        }
        let mut st = self.state.borrow_mut();
        st.store
            .delete_user(request.uid)
            .map_err(|e| FailInvocation::domain(-e))?;
        st.persist();
        Ok(MethodReply::new(auth_admin::delete_user_response {}))
    }

    fn set_group_membership<'s>(
        &'s mut self,
        request: auth_admin::set_group_membership_request,
    ) -> Result<MethodReply<'s, auth_admin::set_group_membership_response>, FailInvocation> {
        if self.caller_euid != 0 {
            return Err(FailInvocation::domain(-EPERM));
        }
        let mut st = self.state.borrow_mut();
        st.store
            .set_group_membership(request.gid, request.uid, request.present != 0)
            .map_err(|e| FailInvocation::domain(-e))?;
        st.persist();
        Ok(MethodReply::new(
            auth_admin::set_group_membership_response {},
        ))
    }
}

fn derive_unprivileged_service_directory(service_dir: sys::Handle) -> Result<OwnedHandle, i64> {
    let meta = sys::RIGHT_DUPLICATE | sys::RIGHT_TRANSFER | sys::RIGHT_INSPECT | sys::RIGHT_WAIT;
    let invoke = sys::PROTOCOL_RIGHT_INVOKE;
    let connect = |uri: &str, uuid: [u8; 16], rev: u64, feat: u64, rights: u64, mr: u64| Grant {
        uri: uri.to_string(),
        operation: GrantOperation::Connect,
        binding: 0,
        protocol_uuid: uuid,
        min_revision: rev,
        max_revision: rev,
        features: feat,
        protocol_rights: rights,
        meta_rights: mr,
    };
    let resolve = |uri: &str, uuid: [u8; 16], rev: u64, feat: u64, rights: u64, mr: u64| Grant {
        uri: uri.to_string(),
        operation: GrantOperation::Resolve,
        binding: 0,
        protocol_uuid: uuid,
        min_revision: rev,
        max_revision: rev,
        features: feat,
        protocol_rights: rights,
        meta_rights: mr,
    };

    let grants = vec![
        connect(
            "naos://service/fs/vfs",
            directory::PROTOCOL_UUID,
            directory::PROTOCOL_REVISION,
            directory::PROTOCOL_FEATURES,
            invoke,
            0,
        ),
        connect(
            "naos://system/user-dir",
            user_directory::PROTOCOL_UUID,
            user_directory::PROTOCOL_REVISION,
            user_directory::PROTOCOL_FEATURES,
            invoke,
            meta,
        ),
        connect(
            "naos://system/auth",
            auth_service::PROTOCOL_UUID,
            auth_service::PROTOCOL_REVISION,
            auth_service::PROTOCOL_FEATURES,
            invoke,
            meta,
        ),
        connect(
            "naos://system/log",
            log_service::PROTOCOL_UUID,
            log_service::PROTOCOL_REVISION,
            log_service::PROTOCOL_FEATURES,
            invoke,
            meta,
        ),
        connect(
            "naos://system/dev/null",
            pseudo_device::PROTOCOL_UUID,
            pseudo_device::PROTOCOL_REVISION,
            pseudo_device::PROTOCOL_FEATURES,
            invoke,
            meta,
        ),
        connect(
            "naos://system/dev/zero",
            pseudo_device::PROTOCOL_UUID,
            pseudo_device::PROTOCOL_REVISION,
            pseudo_device::PROTOCOL_FEATURES,
            invoke,
            meta,
        ),
        connect(
            "naos://system/dev/full",
            pseudo_device::PROTOCOL_UUID,
            pseudo_device::PROTOCOL_REVISION,
            pseudo_device::PROTOCOL_FEATURES,
            invoke,
            meta,
        ),
        connect(
            "naos://system/dev/urandom",
            entropy_source::PROTOCOL_UUID,
            entropy_source::PROTOCOL_REVISION,
            entropy_source::PROTOCOL_FEATURES,
            invoke,
            meta,
        ),
        connect(
            "naos://system/dev/random",
            entropy_source::PROTOCOL_UUID,
            entropy_source::PROTOCOL_REVISION,
            entropy_source::PROTOCOL_FEATURES,
            invoke,
            meta,
        ),
        connect(
            "naos://system/dev/rtc",
            rtc_clock::PROTOCOL_UUID,
            rtc_clock::PROTOCOL_REVISION,
            rtc_clock::PROTOCOL_FEATURES,
            invoke,
            meta,
        ),
        connect(
            "naos://system/dev/rtc0",
            rtc_clock::PROTOCOL_UUID,
            rtc_clock::PROTOCOL_REVISION,
            rtc_clock::PROTOCOL_FEATURES,
            invoke,
            meta,
        ),
        connect(
            "naos://system/net",
            net_stack::PROTOCOL_UUID,
            net_stack::PROTOCOL_REVISION,
            net_stack::PROTOCOL_FEATURES,
            invoke,
            meta,
        ),
        connect(
            "naos://system/shm",
            shared_memory_manager::PROTOCOL_UUID,
            shared_memory_manager::PROTOCOL_REVISION,
            shared_memory_manager::PROTOCOL_FEATURES,
            invoke,
            meta,
        ),
        connect(
            "naos://system/fifo",
            fifo_manager::PROTOCOL_UUID,
            fifo_manager::PROTOCOL_REVISION,
            fifo_manager::PROTOCOL_FEATURES,
            invoke,
            meta,
        ),
        connect(
            "naos://system/uds",
            unix_socket_manager::PROTOCOL_UUID,
            unix_socket_manager::PROTOCOL_REVISION,
            unix_socket_manager::PROTOCOL_FEATURES,
            invoke,
            meta,
        ),
        resolve(
            "naos://kernel/null",
            stream::PROTOCOL_UUID,
            stream::PROTOCOL_REVISION,
            stream::PROTOCOL_FEATURES,
            invoke,
            meta,
        ),
        resolve(
            "naos://service/system/info",
            system_info::PROTOCOL_UUID,
            system_info::PROTOCOL_REVISION,
            system_info::PROTOCOL_FEATURES,
            system_info::PROTOCOL_RIGHTS,
            0,
        ),
    ];

    let bytes = encode_grants(&grants).map_err(|_| EINVAL)?;
    let table_bytes = bytes.len() as u32;
    let table = servicekit::memory::create_and_fill_read_only(&bytes).map_err(|_| EINVAL)?;
    let mut resources = ResourceTransferBuilder::new();
    let object = resources.push_duplicate(&table).map_err(|_| EINVAL)?;
    let sdir_ep =
        core::mem::ManuallyDrop::new(unsafe { ProtocolClientEndpoint::from_raw(service_dir) });
    let mut req_wire = [0u8; 128];
    let mut inv = service_directory::submit_derive_view(
        &sdir_ep,
        &service_directory::derive_view_request {
            entry_count: grants.len() as u32,
            table_bytes,
            table: vec![service_directory::UriGrantTable { object }],
        },
        resources,
        &mut req_wire,
        0,
    )
    .map_err(|_| EINVAL)?;
    servicekit::wait_for_completion(inv.get(), 5_000_000);
    let mut resp_wire = [0u8; 64];
    let (resp, mut resp_res) =
        service_directory::take_derive_view(&mut inv, &mut resp_wire).map_err(|_| EINVAL)?;
    resp_res.take(resp.view).ok_or(EINVAL)
}

#[allow(clippy::too_many_arguments)]
fn spawn_with_credentials(
    root_dir: sys::Handle,
    service_dir: sys::Handle,
    target: &UserRecord,
    groups: &[u32],
    exec_path: &str,
    argv_bytes: &[u8],
    interactive_login: bool,
    stdin_h: OwnedHandle,
    stdout_h: OwnedHandle,
    stderr_h: OwnedHandle,
    cwd_h: OwnedHandle,
) -> Result<OwnedHandle, i64> {
    // Open executable via root_dir.
    let root_ep =
        core::mem::ManuallyDrop::new(unsafe { ProtocolClientEndpoint::from_raw(root_dir) });
    let mut req_wire = [0u8; 4096];
    let mut inv = directory::submit_open(
        &root_ep,
        &directory::open_request {
            mode: 1,
            flags: 0,
            path: exec_path.as_bytes(),
        },
        ResourceTransferBuilder::new(),
        &mut req_wire,
        0,
    )
    .map_err(|_| EINVAL)?;
    servicekit::wait_for_completion(inv.get(), 5_000_000);
    let mut resp_wire = [0u8; 64];
    let (open_resp, mut open_res) =
        directory::take_open(&mut inv, &mut resp_wire).map_err(|_| ENOENT)?;
    let file_handle = open_res.take(open_resp.object).ok_or(ENOENT)?;
    let file_ep = unsafe { ProtocolClientEndpoint::from_raw(file_handle.into_raw()) };
    let mut mat_wire = [0u8; 32];
    let mut mat_inv = file::submit_materialize(
        &file_ep,
        &file::materialize_request {},
        ResourceTransferBuilder::new(),
        &mut mat_wire,
        0,
    )
    .map_err(|e| {
        log::warn!("authd: materialize submit failed: {e:?}");
        EINVAL
    })?;
    servicekit::wait_for_completion(mat_inv.get(), 5_000_000);
    let mut mat_resp = [0u8; 64];
    let (mat_snap, mut mat_res) = file::take_materialize(&mut mat_inv, &mut mat_resp).map_err(|e| {
        log::warn!("authd: materialize reply failed: {e:?}");
        EINVAL
    })?;
    let exec_handle = mat_res.take(mat_snap.object).ok_or(EINVAL)?;

    // Clone root directory binding for child.
    let mut clone_wire = [0u8; 32];
    let mut clone_inv = directory::submit_clone_binding(
        &root_ep,
        &directory::clone_binding_request {},
        ResourceTransferBuilder::new(),
        &mut clone_wire,
        0,
    )
    .map_err(|_| EINVAL)?;
    servicekit::wait_for_completion(clone_inv.get(), 5_000_000);
    let mut clone_resp = [0u8; 64];
    let (cloned, mut clone_res) =
        directory::take_clone_binding(&mut clone_inv, &mut clone_resp).map_err(|_| EINVAL)?;
    let root_clone = clone_res.take(cloned.directory).ok_or(EINVAL)?;

    let sdir_owned = if target.uid == 0 {
        let mut sdir_dup = sys::HANDLE_INVALID;
        let dup_st = unsafe { sys::_na_handle_duplicate(service_dir, 0, &mut sdir_dup) };
        if dup_st != sys::STATUS_OK || sdir_dup == sys::HANDLE_INVALID {
            return Err(EINVAL);
        }
        unsafe { OwnedHandle::from_raw(sdir_dup) }
    } else {
        derive_unprivileged_service_directory(service_dir)?
    };

    let path_c = std::ffi::CString::new(exec_path).map_err(|_| EINVAL)?;
    let mut argv_owned: Vec<std::ffi::CString> = Vec::new();
    if argv_bytes.is_empty() {
        argv_owned.push(path_c.clone());
    } else {
        for part in argv_bytes.split(|&b| b == 0).filter(|s| !s.is_empty()) {
            argv_owned.push(std::ffi::CString::new(part).map_err(|_| EINVAL)?);
        }
        if argv_owned.is_empty() {
            argv_owned.push(path_c.clone());
        }
    }
    // Ensure /run/user/<uid> exists with 0700 owned by target.uid:primary_gid.
    let runtime_dir = format!("/run/user/{}", target.uid);
    for dir_path in ["/run", "/run/user", runtime_dir.as_str()] {
        let mut mk_wire = [0u8; 256];
        if let Ok(mut mk_inv) = directory::submit_create(
            &root_ep,
            &directory::create_request {
                mode: 0o755,
                flags: 1, // CREATE_FLAG_DIRECTORY
                path: dir_path.as_bytes(),
            },
            ResourceTransferBuilder::new(),
            &mut mk_wire,
            0,
        ) {
            servicekit::wait_for_completion(mk_inv.get(), 2_000_000);
            let mut mk_resp = [0u8; 32];
            let _ = directory::take_create(&mut mk_inv, &mut mk_resp);
        }
    }
    {
        let mut meta_wire = [0u8; 256];
        if let Ok(mut meta_inv) = directory::submit_set_metadata(
            &root_ep,
            &directory::set_metadata_request {
                flags: 0,
                update: directory::MetadataUpdate {
                    mask: (1 << 0) | (1 << 1) | (1 << 2), // mode | uid | gid
                    mode: 0o700,
                    uid: target.uid,
                    gid: target.primary_gid,
                    access_seconds: 0,
                    access_nanoseconds: 0,
                    modify_seconds: 0,
                    modify_nanoseconds: 0,
                },
                path_size: runtime_dir.len() as u64,
                path: runtime_dir.as_bytes(),
            },
            ResourceTransferBuilder::new(),
            &mut meta_wire,
            0,
        ) {
            servicekit::wait_for_completion(meta_inv.get(), 2_000_000);
            let mut meta_resp = [0u8; 32];
            let _ = directory::take_set_metadata(&mut meta_inv, &mut meta_resp);
        }
    }

    let env_owned = vec![
        std::ffi::CString::new(format!("USER={}", target.name)).unwrap(),
        std::ffi::CString::new(format!("LOGNAME={}", target.name)).unwrap(),
        std::ffi::CString::new(format!("HOME={}", target.home)).unwrap(),
        std::ffi::CString::new(format!("SHELL={}", target.shell)).unwrap(),
        std::ffi::CString::new(format!("XDG_RUNTIME_DIR={runtime_dir}")).unwrap(),
        std::ffi::CString::new("PATH=/bin:/bin/sys").unwrap(),
        std::ffi::CString::new("TERM=xterm-256color").unwrap(),
    ];
    let argv_refs: Vec<&std::ffi::CStr> = argv_owned.iter().map(|s| s.as_c_str()).collect();
    let env_refs: Vec<&std::ffi::CStr> = env_owned.iter().map(|s| s.as_c_str()).collect();

    let (_pid, proc_h) = servicekit::boot::prepare_unmanaged_session_process_with_stdio(
        exec_handle,
        path_c.as_c_str(),
        &argv_refs,
        &env_refs,
        [root_clone, cwd_h],
        sdir_owned,
        [stdin_h, stdout_h, stderr_h],
    )
    .map_err(|_| EINVAL)?;

    // Assign target credentials while child is DEFERRED (before Process.start).
    let proc_ep =
        core::mem::ManuallyDrop::new(unsafe { ProtocolClientEndpoint::from_raw(proc_h.get()) });
    let mut cred_wire = [0u8; 512];
    let mut cred_inv = process::submit_set_credentials(
        &proc_ep,
        &process::set_credentials_request {
            mask: sys::PROCESS_CRED_MASK_RUID
                | sys::PROCESS_CRED_MASK_EUID
                | sys::PROCESS_CRED_MASK_SUID
                | sys::PROCESS_CRED_MASK_RGID
                | sys::PROCESS_CRED_MASK_EGID
                | sys::PROCESS_CRED_MASK_SGID
                | sys::PROCESS_CRED_MASK_GROUPS,
            ruid: target.uid,
            euid: target.uid,
            suid: target.uid,
            rgid: target.primary_gid,
            egid: target.primary_gid,
            sgid: target.primary_gid,
            flags: 0,
            groups: groups.to_vec(),
        },
        ResourceTransferBuilder::new(),
        &mut cred_wire,
        0,
    )
    .map_err(|_| EPERM)?;
    servicekit::wait_for_completion(cred_inv.get(), 5_000_000);
    let mut cred_resp = [0u8; 64];
    process::take_set_credentials(&mut cred_inv, &mut cred_resp).map_err(|_| EPERM)?;

    if interactive_login {
        let mut sess_wire = [0u8; 32];
        if let Ok(mut sess_inv) = process::submit_set_session(
            &proc_ep,
            &process::set_session_request {},
            ResourceTransferBuilder::new(),
            &mut sess_wire,
            0,
        ) {
            servicekit::wait_for_completion(sess_inv.get(), 5_000_000);
            let mut sess_resp = [0u8; 64];
            let _ = process::take_set_session(&mut sess_inv, &mut sess_resp);
        }
    }

    // Start the deferred child.
    let mut start_wire = [0u8; 32];
    let mut start_inv = process::submit_start(
        &proc_ep,
        &process::start_request {},
        ResourceTransferBuilder::new(),
        &mut start_wire,
        0,
    )
    .map_err(|_| EINVAL)?;
    servicekit::wait_for_completion(start_inv.get(), 5_000_000);
    let mut start_resp = [0u8; 32];
    let _ = process::take_start(&mut start_inv, &mut start_resp);

    Ok(proc_h)
}

pub async fn run(context: Context) -> i64 {
    let (root_raw, _cwd_raw) = match servicekit::take_root_and_current() {
        Some(pair) => pair,
        None => {
            log::error!("authd: missing root/cwd bootstrap handles");
            return 1;
        }
    };
    let sdir = context.service_directory_handle();

    let store = std::fs::read_to_string(STORE_PATH)
        .ok()
        .and_then(|text| AuthStore::from_toml(&text).ok())
        .unwrap_or_else(AuthStore::with_defaults);

    let state = Rc::new(RefCell::new(SharedState {
        store,
        service_directory: sdir,
        root_directory: root_raw,
    }));

    let user_dir_listener = match servicekit::publish_listener(
        sdir,
        USER_DIRECTORY_URI,
        &user_directory::protocol_descriptor(),
    ) {
        Ok(h) => h,
        Err(st) => {
            log::error!("authd: publish user-dir failed: {st}");
            return 1;
        }
    };
    let auth_listener = match servicekit::publish_listener(
        sdir,
        AUTH_SERVICE_URI,
        &auth_service::protocol_descriptor(),
    ) {
        Ok(h) => h,
        Err(st) => {
            log::error!("authd: publish auth failed: {st}");
            return 1;
        }
    };
    let admin_listener = match servicekit::publish_listener(
        sdir,
        AUTH_ADMIN_URI,
        &auth_admin::protocol_descriptor(),
    ) {
        Ok(h) => h,
        Err(st) => {
            log::error!("authd: publish auth-admin failed: {st}");
            return 1;
        }
    };
    log::info!("authd: published user-dir, auth, and auth/admin");

    enum Kind {
        UserDir,
        Auth,
        Admin,
    }
    let mut clients: Vec<(ProtocolServerEndpoint, Kind)> = Vec::new();
    let mut wire = vec![0u8; 65536];
    let mut reply_wire = vec![0u8; 65536];

    loop {
        let mut handles = Vec::with_capacity(3 + clients.len());
        handles.push(user_dir_listener.get());
        handles.push(auth_listener.get());
        handles.push(admin_listener.get());
        for (ep, _) in &clients {
            handles.push(ep.get());
        }
        let _ = servicekit::wait_ready_async(&handles, None).await;

        while let Ok(ep) = servicekit::accept_listener(&user_dir_listener) {
            clients.push((ep, Kind::UserDir));
        }
        while let Ok(ep) = servicekit::accept_listener(&auth_listener) {
            clients.push((ep, Kind::Auth));
        }
        while let Ok(ep) = servicekit::accept_listener(&admin_listener) {
            clients.push((ep, Kind::Admin));
        }

        let mut i = 0;
        while i < clients.len() {
            let mut closed = false;
            loop {
                match naos_idl::receive_request(&clients[i].0, &mut wire) {
                    Ok(incoming) => {
                        let caller_euid = incoming.caller_euid;
                        let res = match clients[i].1 {
                            Kind::UserDir => {
                                let mut h = UserDirCtx {
                                    state: Rc::clone(&state),
                                };
                                user_directory::dispatch(&mut h, incoming, &mut reply_wire)
                            }
                            Kind::Auth => {
                                let mut h = AuthSvcCtx {
                                    state: Rc::clone(&state),
                                    caller_euid,
                                };
                                auth_service::dispatch(&mut h, incoming, &mut reply_wire)
                            }
                            Kind::Admin => {
                                let mut h = AuthAdminCtx {
                                    state: Rc::clone(&state),
                                    caller_euid,
                                };
                                auth_admin::dispatch(&mut h, incoming, &mut reply_wire)
                            }
                        };
                        let _ = res;
                    }
                    Err(CallError::Status(sys::STATUS_WOULD_BLOCK)) => break,
                    Err(_) => {
                        closed = true;
                        break;
                    }
                }
            }
            if closed {
                clients.swap_remove(i);
            } else {
                i += 1;
            }
        }
    }
}
