//! `/bin/naos-id` - print real/effective uid, gid, and supplementary groups
//! using kernel `Process.get_credentials` and `authd` `UserDirectory`.

#[cfg(target_os = "naos")]
mod app {
    use std::process as std_process;
    use std::time::Duration;

    use naos_idl::{
        OwnedHandle, ProtocolClientEndpoint, ResourceTransferBuilder, process, user_directory,
    };
    use naos_sys as sys;

    async fn lookup_user_name(sdir: sys::Handle, uid: u32) -> Option<String> {
        let ep = servicekit::connect_until(
            sdir,
            "naos://system/user-dir",
            user_directory::PROTOCOL_UUID,
            user_directory::PROTOCOL_RIGHTS,
            user_directory::PROTOCOL_REVISION,
            user_directory::PROTOCOL_FEATURES,
            Duration::from_secs(2),
        )
        .await
        .ok()?;
        let mut req = [0u8; 32];
        let mut inv = user_directory::submit_lookup_user_by_uid(
            &ep,
            &user_directory::lookup_user_by_uid_request { uid },
            ResourceTransferBuilder::new(),
            &mut req,
            0,
        )
        .ok()?;
        servicekit::wait_for_completion(inv.get(), 2_000_000);
        let mut resp = [0u8; 1024];
        let reply = user_directory::take_lookup_user_by_uid(&mut inv, &mut resp).ok()?;
        let n = (reply.user.name_len as usize).min(reply.user.name.len());
        Some(String::from_utf8_lossy(&reply.user.name[..n]).into_owned())
    }

    async fn run() -> i32 {
        if let Err(err) = naos_runtime::init_cli() {
            eprintln!("naos-id: init_cli failed: {err}");
            return 2;
        }
        let mut sdir = sys::HANDLE_INVALID;
        naos_runtime::with_context(|_, boot| {
            sdir = boot.service_directory().raw();
        });
        let mut proc_raw = sys::HANDLE_INVALID;
        let st = unsafe { sys::_na_process_handle_open(0, &mut proc_raw) };
        if st != sys::STATUS_OK || proc_raw == sys::HANDLE_INVALID {
            eprintln!("naos-id: _na_process_handle_open failed: {st}");
            return 1;
        }
        let proc_h = unsafe { OwnedHandle::from_raw(proc_raw) };
        let ep = core::mem::ManuallyDrop::new(unsafe {
            ProtocolClientEndpoint::from_raw(proc_h.get())
        });
        let mut req = [0u8; 32];
        let mut inv = match process::submit_get_credentials(
            &ep,
            &process::get_credentials_request {},
            ResourceTransferBuilder::new(),
            &mut req,
            0,
        ) {
            Ok(inv) => inv,
            Err(err) => {
                eprintln!("naos-id: get_credentials submit failed: {err:?}");
                return 1;
            }
        };
        servicekit::wait_for_completion(inv.get(), 2_000_000);
        let mut resp = [0u8; 512];
        let cred = match process::take_get_credentials(&mut inv, &mut resp) {
            Ok(c) => c,
            Err(err) => {
                eprintln!("naos-id: get_credentials reply failed: {err:?}");
                return 1;
            }
        };
        let uname = if sdir != sys::HANDLE_INVALID {
            lookup_user_name(sdir, cred.euid).await
        } else {
            None
        };
        if let Some(name) = uname {
            println!("uid={}({}) gid={} euid={} egid={}", cred.ruid, name, cred.rgid, cred.euid, cred.egid);
        } else {
            println!("uid={} gid={} euid={} egid={}", cred.ruid, cred.rgid, cred.euid, cred.egid);
        }
        0
    }

    pub fn entry() -> ! {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        std_process::exit(rt.block_on(run()));
    }
}

fn main() {
    #[cfg(target_os = "naos")]
    app::entry();
    #[cfg(not(target_os = "naos"))]
    {
        println!("uid=0(root) gid=0(root)");
    }
}
