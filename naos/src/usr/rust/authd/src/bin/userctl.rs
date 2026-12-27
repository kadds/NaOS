//! `/bin/userctl` - manage NaOS users and groups via `naos://system/auth/admin`
//! and `naos://system/user-dir`.

#[cfg(target_os = "naos")]
mod app {
    use std::process;
    use std::time::Duration;

    use naos_idl::{
        OwnedHandle, ProtocolClientEndpoint, ResourceTransferBuilder, auth_admin, user_directory,
    };
    use naos_sys as sys;

    async fn connect(
        sdir: sys::Handle,
        uri: &str,
        uuid: [u8; 16],
        rights: u64,
        rev: u64,
        feat: u64,
    ) -> Result<ProtocolClientEndpoint, String> {
        servicekit::connect_until(sdir, uri, uuid, rights, rev, feat, Duration::from_secs(5))
            .await
            .map_err(|e| format!("connect {uri}: {e:?}"))
    }

    async fn run() -> i32 {
        if let Err(err) = naos_runtime::init_cli() {
            eprintln!("userctl: init_cli failed: {err}");
            return 2;
        }
        let mut sdir = sys::HANDLE_INVALID;
        naos_runtime::with_context(|_, boot| {
            sdir = boot.service_directory().raw();
        });
        if sdir == sys::HANDLE_INVALID {
            eprintln!("userctl: service directory unavailable");
            return 2;
        }
        let args: Vec<String> = std::env::args().collect();
        if args.len() < 2 {
            eprintln!("usage: userctl <list|add <name> [password]|del <uid>|group <gid> <uid> <add|del>>");
            return 2;
        }
        let res: Result<(), String> = async {
            match args[1].as_str() {
                "list" => {
                    let ep = connect(
                        sdir,
                        "naos://system/user-dir",
                        user_directory::PROTOCOL_UUID,
                        user_directory::PROTOCOL_RIGHTS,
                        user_directory::PROTOCOL_REVISION,
                        user_directory::PROTOCOL_FEATURES,
                    )
                    .await?;
                    let mut mobj_raw = sys::HANDLE_INVALID;
                    let st = unsafe { sys::_na_memory_create(4096, 0, &mut mobj_raw) };
                    if st != sys::STATUS_OK || mobj_raw == sys::HANDLE_INVALID {
                        return Err(format!("memory_create failed: {st}"));
                    }
                    let mobj = unsafe { OwnedHandle::from_raw(mobj_raw) };
                    let mut builder = ResourceTransferBuilder::new();
                    let slot = builder
                        .push_duplicate(&mobj)
                        .map_err(|e| format!("res: {e:?}"))?;
                    let mut req = [0u8; 64];
                    let mut inv = user_directory::submit_list_users(
                        &ep,
                        &user_directory::list_users_request {
                            after_uid: 0,
                            max_count: 64,
                            buffer: slot,
                        },
                        builder,
                        &mut req,
                        0,
                    )
                    .map_err(|e| format!("submit: {e:?}"))?;
                    servicekit::wait_for_completion(inv.get(), 5_000_000);
                    let mut resp = [0u8; 64];
                    let _ = user_directory::take_list_users(&mut inv, &mut resp)
                        .map_err(|e| format!("reply: {e:?}"))?;
                    let mut map_frame = sys::MemoryMapFrame {
                        struct_size: core::mem::size_of::<sys::MemoryMapFrame>() as u32,
                        flags: sys::MEMORY_MAP_READ | sys::MEMORY_MAP_SHARED,
                        object: mobj.get(),
                        length: 4096,
                        ..sys::MemoryMapFrame::default()
                    };
                    let map_st = unsafe { sys::_na_memory_map(&mut map_frame) };
                    if map_st == sys::STATUS_OK && map_frame.address != 0 {
                        unsafe {
                            let slice =
                                core::slice::from_raw_parts(map_frame.address as *const u8, 4096);
                            let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
                            print!("{}", String::from_utf8_lossy(&slice[..end]));
                            let mut unmap = sys::MemoryUnmapFrame {
                                struct_size: core::mem::size_of::<sys::MemoryUnmapFrame>() as u32,
                                address: map_frame.address,
                                length: 4096,
                                ..sys::MemoryUnmapFrame::default()
                            };
                            let _ = sys::_na_memory_unmap(&mut unmap);
                        }
                    }
                    Ok(())
                }
                "add" => {
                    if args.len() < 3 {
                        return Err("usage: userctl add <name> [password]".into());
                    }
                    let name_str = &args[2];
                    let pw = args.get(3).map(|s| s.as_bytes()).unwrap_or(b"");
                    let ep = connect(
                        sdir,
                        "naos://system/auth/admin",
                        auth_admin::PROTOCOL_UUID,
                        auth_admin::PROTOCOL_RIGHTS,
                        auth_admin::PROTOCOL_REVISION,
                        auth_admin::PROTOCOL_FEATURES,
                    )
                    .await?;
                    let mut name = [0u8; 64];
                    let n = name_str.len().min(64);
                    name[..n].copy_from_slice(&name_str.as_bytes()[..n]);
                    let spec = auth_admin::UserInfo {
                        uid: 0,
                        primary_gid: 0,
                        flags: 0,
                        name_len: n as u32,
                        name,
                        home_len: 0,
                        home: [0u8; 256],
                        shell_len: 0,
                        shell: [0u8; 256],
                    };
                    let mut req = [0u8; 1024];
                    let mut inv = auth_admin::submit_create_user(
                        &ep,
                        &auth_admin::create_user_request {
                            spec,
                            initial_secret_len: pw.len() as u32,
                            initial_secret: pw,
                        },
                        ResourceTransferBuilder::new(),
                        &mut req,
                        0,
                    )
                    .map_err(|e| format!("submit: {e:?}"))?;
                    servicekit::wait_for_completion(inv.get(), 5_000_000);
                    let mut resp = [0u8; 64];
                    let r = auth_admin::take_create_user(&mut inv, &mut resp)
                        .map_err(|e| format!("create_user: {e:?}"))?;
                    println!("created user {} (uid={})", name_str, r.assigned_uid);
                    Ok(())
                }
                "del" => {
                    if args.len() < 3 {
                        return Err("usage: userctl del <uid>".into());
                    }
                    let uid: u32 = args[2].parse().map_err(|_| "invalid uid")?;
                    let ep = connect(
                        sdir,
                        "naos://system/auth/admin",
                        auth_admin::PROTOCOL_UUID,
                        auth_admin::PROTOCOL_RIGHTS,
                        auth_admin::PROTOCOL_REVISION,
                        auth_admin::PROTOCOL_FEATURES,
                    )
                    .await?;
                    let mut req = [0u8; 64];
                    let mut inv = auth_admin::submit_delete_user(
                        &ep,
                        &auth_admin::delete_user_request { uid },
                        ResourceTransferBuilder::new(),
                        &mut req,
                        0,
                    )
                    .map_err(|e| format!("submit: {e:?}"))?;
                    servicekit::wait_for_completion(inv.get(), 5_000_000);
                    let mut resp = [0u8; 64];
                    let _ = auth_admin::take_delete_user(&mut inv, &mut resp)
                        .map_err(|e| format!("delete_user: {e:?}"))?;
                    println!("deleted uid={uid}");
                    Ok(())
                }
                "group" => {
                    if args.len() < 5 {
                        return Err("usage: userctl group <gid> <uid> <add|del>".into());
                    }
                    let gid: u32 = args[2].parse().map_err(|_| "invalid gid")?;
                    let uid: u32 = args[3].parse().map_err(|_| "invalid uid")?;
                    let present = match args[4].as_str() {
                        "add" => 1u8,
                        "del" => 0u8,
                        _ => return Err("expected add or del".into()),
                    };
                    let ep = connect(
                        sdir,
                        "naos://system/auth/admin",
                        auth_admin::PROTOCOL_UUID,
                        auth_admin::PROTOCOL_RIGHTS,
                        auth_admin::PROTOCOL_REVISION,
                        auth_admin::PROTOCOL_FEATURES,
                    )
                    .await?;
                    let mut req = [0u8; 64];
                    let mut inv = auth_admin::submit_set_group_membership(
                        &ep,
                        &auth_admin::set_group_membership_request { gid, uid, present },
                        ResourceTransferBuilder::new(),
                        &mut req,
                        0,
                    )
                    .map_err(|e| format!("submit: {e:?}"))?;
                    servicekit::wait_for_completion(inv.get(), 5_000_000);
                    let mut resp = [0u8; 64];
                    let _ = auth_admin::take_set_group_membership(&mut inv, &mut resp)
                        .map_err(|e| format!("set_group_membership: {e:?}"))?;
                    println!("updated group {gid} membership for uid={uid}");
                    Ok(())
                }
                other => Err(format!("unknown subcommand: {other}")),
            }
        }
        .await;
        match res {
            Ok(()) => 0,
            Err(err) => {
                eprintln!("userctl: {err}");
                1
            }
        }
    }

    pub fn entry() -> ! {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        process::exit(rt.block_on(run()));
    }
}

fn main() {
    #[cfg(target_os = "naos")]
    app::entry();
    #[cfg(not(target_os = "naos"))]
    {
        let args: Vec<String> = std::env::args().collect();
        if args.len() < 2 {
            eprintln!("usage: userctl <list|add <name> [password]|del <uid>|group <gid> <uid> <add|del>>");
            std::process::exit(2);
        }
        let store = authd::store::AuthStore::with_defaults();
        if args[1] == "list" {
            for u in store.list_users(0, 64) {
                println!("{}:{}:{}:{}:{}", u.uid, u.primary_gid, u.name, u.home, u.shell);
            }
        }
    }
}
