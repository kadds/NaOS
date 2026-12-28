//! `/bin/fsctl`: NaOS native multi-call mount CLI providing
//! `mount`, `umount`, and `df` over `Vfs.list_mounts`, `Vfs.unmount`, and
//! `Vfs.get_mount_metrics`.

#[cfg(target_os = "naos")]
mod app {
    use std::path::Path;
    use std::time::Duration;

    use naos_idl::{Decoder, ProtocolClientEndpoint, ResourceTransferBuilder, vfs};
    use naos_sys as sys;
    use servicekit::memory::MemoryObject;

    fn format_human(bytes: u64) -> String {
        const UNITS: [&str; 5] = ["B", "K", "M", "G", "T"];
        let mut val = bytes as f64;
        let mut idx = 0;
        while val >= 1024.0 && idx + 1 < UNITS.len() {
            val /= 1024.0;
            idx += 1;
        }
        if idx == 0 {
            format!("{bytes}B")
        } else if val < 10.0 {
            format!("{val:.1}{}", UNITS[idx])
        } else {
            format!("{val:.0}{}", UNITS[idx])
        }
    }

    async fn connect_vfs_admin(
        sdir: sys::Handle,
        rights: u64,
    ) -> Result<ProtocolClientEndpoint, String> {
        servicekit::connect_until(
            sdir,
            servicekit::uri::FS_VFS_ADMIN,
            vfs::PROTOCOL_UUID,
            rights,
            vfs::PROTOCOL_REVISION,
            vfs::PROTOCOL_FEATURES,
            Duration::from_secs(2),
        )
        .await
        .map_err(|e| format!("cannot connect to {}: {e:?}", servicekit::uri::FS_VFS_ADMIN))
    }

    fn fetch_mounts(
        ep: &ProtocolClientEndpoint,
    ) -> Result<Vec<(u64, u64, u64, String, String)>, String> {
        let buf_size = 16 * 1024usize;
        let mem = MemoryObject::new(buf_size).map_err(|e| format!("{e:?}"))?;
        let mut req_wire = [0u8; 64];
        let mut resources = ResourceTransferBuilder::new();
        let slot = resources
            .push_duplicate(mem.as_handle())
            .map_err(|e| format!("{e:?}"))?;
        let mut inv = vfs::submit_list_mounts(
            ep,
            &vfs::list_mounts_request {
                size: buf_size as u64,
                buffer: slot,
            },
            resources,
            &mut req_wire,
            0,
        )
        .map_err(|e| format!("{e:?}"))?;
        if !servicekit::wait_for_completion(inv.get(), 2_000_000) {
            return Err(String::from("list_mounts timed out"));
        }
        let mut resp_wire = [0u8; 128];
        let resp = vfs::take_list_mounts(&mut inv, &mut resp_wire).map_err(|e| format!("{e:?}"))?;
        if resp.count == 0 || resp.required_bytes == 0 {
            return Ok(Vec::new());
        }
        let mapped = naos_memory::map_read(mem.as_handle(), resp.required_bytes as usize)
            .map_err(|e| format!("{e:?}"))?;
        let mut decoder = Decoder::new(mapped.as_slice());
        let mut out = Vec::with_capacity(resp.count as usize);
        for _ in 0..resp.count {
            let Ok(s) = vfs::MountSummary::decode(&mut decoder) else {
                break;
            };
            let path_len = (s.path_len as usize).min(s.path.len());
            let fs_len = (s.fs_type_len as usize).min(s.fs_type.len());
            out.push((
                s.mount_id,
                s.device_id,
                s.flags,
                String::from_utf8_lossy(&s.path[..path_len]).into_owned(),
                String::from_utf8_lossy(&s.fs_type[..fs_len]).into_owned(),
            ));
        }
        Ok(out)
    }

    async fn cmd_mount(sdir: sys::Handle, args: &[String]) -> i32 {
        if !args.is_empty() {
            eprintln!("mount: start a filesystem worker (e.g. ext4d --uuid <uuid> --mount <path>) to attach a volume; run 'mount' with no arguments to list active mounts");
            return 2;
        }
        let ep = match connect_vfs_admin(sdir, sys::PROTOCOL_RIGHT_INVOKE | sys::VFS_RIGHT_INSPECT)
            .await
        {
            Ok(ep) => ep,
            Err(err) => {
                eprintln!("mount: {err}");
                return 1;
            }
        };
        match fetch_mounts(&ep) {
            Ok(mounts) => {
                let has_overmounted_root = mounts.iter().any(|(id, _, _, p, _)| *id != 0 && p == "/");
                for (mount_id, device_id, flags, path, fs_type) in mounts {
                    if has_overmounted_root && mount_id == 0 && path == "/" {
                        continue;
                    }
                    let mode = if (flags & 1) != 0 { "ro" } else { "rw" };
                    println!(
                        "{fs_type} on {path} type {fs_type} ({mode},mount_id={mount_id},dev={device_id})"
                    );
                }
                0
            }
            Err(err) => {
                eprintln!("mount: {err}");
                1
            }
        }
    }

    async fn cmd_umount(sdir: sys::Handle, args: &[String]) -> i32 {
        if args.is_empty() {
            eprintln!("usage: umount <mountpoint>...");
            return 2;
        }
        let ep = match connect_vfs_admin(sdir, sys::PROTOCOL_RIGHT_INVOKE | sys::VFS_RIGHT_MOUNT)
            .await
        {
            Ok(ep) => ep,
            Err(err) => {
                eprintln!("umount: {err}");
                return 1;
            }
        };
        let mut code = 0;
        for target in args {
            let bytes = target.as_bytes();
            let mut req_wire = vec![0u8; 64 + bytes.len()];
            let req = vfs::unmount_request {
                target_size: bytes.len() as u64,
                target: bytes,
                flags: 0,
            };
            match vfs::submit_unmount(&ep, &req, ResourceTransferBuilder::new(), &mut req_wire, 0) {
                Ok(mut inv) => {
                    if !servicekit::wait_for_completion(inv.get(), 5_000_000) {
                        eprintln!("umount: {target}: timed out");
                        code = 1;
                        continue;
                    }
                    let mut rep_wire = [0u8; 64];
                    if let Err(err) = vfs::take_unmount(&mut inv, &mut rep_wire) {
                        eprintln!("umount: {target}: {err:?}");
                        code = 1;
                    }
                }
                Err(err) => {
                    eprintln!("umount: {target}: {err:?}");
                    code = 1;
                }
            }
        }
        code
    }

    async fn cmd_df(sdir: sys::Handle, args: &[String]) -> i32 {
        let human = args.iter().any(|a| a == "-h" || a == "--human-readable");
        let inodes = args.iter().any(|a| a == "-i" || a == "--inodes");
        let show_all = args.iter().any(|a| a == "-a" || a == "--all");
        let ep = match connect_vfs_admin(sdir, sys::PROTOCOL_RIGHT_INVOKE | sys::VFS_RIGHT_INSPECT)
            .await
        {
            Ok(ep) => ep,
            Err(err) => {
                eprintln!("df: {err}");
                return 1;
            }
        };
        let mounts = match fetch_mounts(&ep) {
            Ok(m) => m,
            Err(err) => {
                eprintln!("df: {err}");
                return 1;
            }
        };
        let has_overmounted_root = mounts.iter().any(|(id, _, _, p, _)| *id != 0 && p == "/");
        if inodes {
            println!(
                "{:<14} {:>10} {:>10} {:>10} {:>5} {}",
                "Filesystem", "Inodes", "IUsed", "IFree", "IUse%", "Mounted on"
            );
        } else if human {
            println!(
                "{:<14} {:>10} {:>10} {:>10} {:>5} {}",
                "Filesystem", "Size", "Used", "Avail", "Use%", "Mounted on"
            );
        } else {
            println!(
                "{:<14} {:>10} {:>10} {:>10} {:>5} {}",
                "Filesystem", "1K-blocks", "Used", "Available", "Use%", "Mounted on"
            );
        }
        const VALID_CAPACITY: u64 = 1 << 8;
        for (mount_id, _dev, _flags, path, fs_type) in mounts {
            if !show_all && has_overmounted_root && mount_id == 0 && path == "/" {
                continue;
            }
            let mut m_req = [0u8; 64];
            let cap = match vfs::submit_get_mount_metrics(
                &ep,
                &vfs::get_mount_metrics_request { mount_id },
                ResourceTransferBuilder::new(),
                &mut m_req,
                0,
            ) {
                Ok(mut inv) if servicekit::wait_for_completion(inv.get(), 1_000_000) => {
                    let mut m_rep = [0u8; 512];
                    match vfs::take_get_mount_metrics(&mut inv, &mut m_rep) {
                        Ok(r) if (r.value.validity & VALID_CAPACITY) != 0 => Some(r.value),
                        _ => None,
                    }
                }
                _ => None,
            };
            if let Some(v) = cap {
                if inodes {
                    let total = v.total_inodes;
                    let free = v.free_inodes.min(total);
                    let used = total - free;
                    let pct = if total > 0 {
                        format!("{}%", (used.saturating_mul(100) + total - 1) / total)
                    } else {
                        String::from("-")
                    };
                    println!(
                        "{:<14} {:>10} {:>10} {:>10} {:>5} {}",
                        fs_type, total, used, free, pct, path
                    );
                } else {
                    let total_b = v.total_blocks.saturating_mul(v.block_size);
                    let free_b = v.free_blocks.min(v.total_blocks).saturating_mul(v.block_size);
                    let used_b = total_b - free_b;
                    let pct = if total_b > 0 {
                        format!("{}%", (used_b.saturating_mul(100) + total_b - 1) / total_b)
                    } else {
                        String::from("-")
                    };
                    if human {
                        println!(
                            "{:<14} {:>10} {:>10} {:>10} {:>5} {}",
                            fs_type,
                            format_human(total_b),
                            format_human(used_b),
                            format_human(free_b),
                            pct,
                            path
                        );
                    } else {
                        println!(
                            "{:<14} {:>10} {:>10} {:>10} {:>5} {}",
                            fs_type,
                            total_b / 1024,
                            used_b / 1024,
                            free_b / 1024,
                            pct,
                            path
                        );
                    }
                }
            } else {
                println!(
                    "{:<14} {:>10} {:>10} {:>10} {:>5} {}",
                    fs_type, "-", "-", "-", "-", path
                );
            }
        }
        0
    }

    pub async fn run() -> i32 {
        if let Err(err) = naos_runtime::init_cli() {
            eprintln!("fsctl: init_cli failed: {err}");
            return 2;
        }
        let mut sdir = sys::HANDLE_INVALID;
        naos_runtime::with_context(|_, boot| {
            sdir = boot.service_directory().raw();
        });

        let argv: Vec<String> = std::env::args().collect();
        let prog = argv
            .first()
            .and_then(|s| Path::new(s).file_name())
            .and_then(|s| s.to_str())
            .unwrap_or("fsctl");

        let (cmd, rest): (&str, &[String]) = if prog == "fsctl" {
            match argv.get(1).map(String::as_str) {
                Some(sub) => (sub, &argv[2..]),
                None => {
                    eprintln!("usage: fsctl <mount|umount|df> [args...]");
                    return 2;
                }
            }
        } else {
            (prog, &argv[1..])
        };

        match cmd {
            "mount" => cmd_mount(sdir, rest).await,
            "umount" => cmd_umount(sdir, rest).await,
            "df" => cmd_df(sdir, rest).await,
            other => {
                eprintln!("fsctl: unknown command '{other}'");
                2
            }
        }
    }
}

#[cfg(target_os = "naos")]
#[tokio::main(flavor = "current_thread")]
async fn main() -> std::process::ExitCode {
    std::process::ExitCode::from(app::run().await as u8)
}

#[cfg(not(target_os = "naos"))]
fn main() {
    println!("fsctl is a NaOS target CLI binary");
}
