//! `/bin/sudo` - policy-authorized command execution via `naos://system/auth`.

#[cfg(target_os = "naos")]
mod app {
    use std::io::{self, Write};
    use std::process as std_process;
    use std::time::Duration;

    use naos_idl::{
        OwnedHandle, ProtocolClientEndpoint, ResourceTransferBuilder, auth_service, directory,
        process, terminal_slave,
    };
    use naos_sys as sys;

    fn dup_raw(h: sys::Handle) -> Result<OwnedHandle, String> {
        let mut out = sys::HANDLE_INVALID;
        let st = unsafe { sys::_na_handle_duplicate(h, 0, &mut out) };
        if st == sys::STATUS_OK && out != sys::HANDLE_INVALID {
            return Ok(unsafe { OwnedHandle::from_raw(out) });
        }
        let ep = core::mem::ManuallyDrop::new(unsafe { ProtocolClientEndpoint::from_raw(h) });
        let mut req = [0u8; 32];
        let mut inv = terminal_slave::submit_clone_binding(
            &ep,
            &terminal_slave::clone_binding_request { flags: 8 },
            ResourceTransferBuilder::new(),
            &mut req,
            0,
        )
        .map_err(|e| format!("dup({st}) / terminal clone submit: {e:?}"))?;
        servicekit::wait_for_completion(inv.get(), 5_000_000);
        let mut resp = [0u8; 64];
        let (reply, mut res) = terminal_slave::take_clone_binding(&mut inv, &mut resp)
            .map_err(|e| format!("terminal clone reply: {e:?}"))?;
        res.take(reply.endpoint)
            .ok_or_else(|| "missing cloned terminal".to_owned())
    }

    fn clone_dir(dir_raw: sys::Handle) -> Result<OwnedHandle, String> {
        let ep = core::mem::ManuallyDrop::new(unsafe { ProtocolClientEndpoint::from_raw(dir_raw) });
        let mut req = [0u8; 32];
        let mut inv = directory::submit_clone_binding(
            &ep,
            &directory::clone_binding_request {},
            ResourceTransferBuilder::new(),
            &mut req,
            0,
        )
        .map_err(|e| format!("clone_binding submit: {e:?}"))?;
        servicekit::wait_for_completion(inv.get(), 5_000_000);
        let mut resp = [0u8; 64];
        let (reply, mut res) =
            directory::take_clone_binding(&mut inv, &mut resp).map_err(|e| format!("clone_binding: {e:?}"))?;
        res.take(reply.directory)
            .ok_or_else(|| "missing cloned dir".to_owned())
    }

    async fn run() -> i32 {
        if let Err(err) = naos_runtime::init_cli() {
            eprintln!("sudo: init_cli failed: {err}");
            return 2;
        }
        let mut sdir = sys::HANDLE_INVALID;
        let mut cwd_raw = sys::HANDLE_INVALID;
        let mut stdin_raw = sys::HANDLE_INVALID;
        let mut stdout_raw = sys::HANDLE_INVALID;
        let mut stderr_raw = sys::HANDLE_INVALID;
        naos_runtime::with_context(|_, boot| {
            sdir = boot.service_directory().raw();
            cwd_raw = boot.current_directory().raw();
            stdin_raw = boot.stdin_stream().raw();
            stdout_raw = boot.stdout_stream().raw();
            stderr_raw = boot.stderr_stream().raw();
        });
        if sdir == sys::HANDLE_INVALID {
            eprintln!("sudo: service directory unavailable");
            return 2;
        }

        let args: Vec<String> = std::env::args().skip(1).collect();
        if args.is_empty() {
            eprintln!("usage: sudo [-p password] <command> [args...]");
            return 2;
        }
        let (mut secret, cmd_args) = if args[0] == "-p" && args.len() >= 3 {
            (args[1].clone(), &args[2..])
        } else {
            print!("[sudo] password: ");
            let _ = io::stdout().flush();
            let mut line = String::new();
            let _ = io::stdin().read_line(&mut line);
            (
                line.trim_end_matches(&['\r', '\n'][..]).to_owned(),
                &args[..],
            )
        };

        let exec_path = if cmd_args[0].starts_with('/') {
            cmd_args[0].clone()
        } else {
            format!("/bin/{}", cmd_args[0])
        };
        let mut argv_bytes = Vec::new();
        for (i, a) in cmd_args.iter().enumerate() {
            if i > 0 {
                argv_bytes.push(0);
            }
            argv_bytes.extend_from_slice(a.as_bytes());
        }

        let ep = match servicekit::connect_until(
            sdir,
            "naos://system/auth",
            auth_service::PROTOCOL_UUID,
            auth_service::PROTOCOL_RIGHTS,
            auth_service::PROTOCOL_REVISION,
            auth_service::PROTOCOL_FEATURES,
            Duration::from_secs(5),
        )
        .await
        {
            Ok(ep) => ep,
            Err(err) => {
                eprintln!("sudo: connect naos://system/auth failed: {err:?}");
                return 1;
            }
        };

        let (stdin_h, stdout_h, stderr_h, cwd_h) = match (
            dup_raw(stdin_raw),
            dup_raw(stdout_raw),
            dup_raw(stderr_raw),
            clone_dir(cwd_raw),
        ) {
            (Ok(a), Ok(b), Ok(c), Ok(d)) => (a, b, c, d),
            (Err(e), _, _, _) | (_, Err(e), _, _) | (_, _, Err(e), _) | (_, _, _, Err(e)) => {
                eprintln!("sudo: prepare stdio/cwd failed: {e}");
                return 1;
            }
        };

        let mut target_name = [0u8; 64];
        target_name[..4].copy_from_slice(b"root");

        let mut builder = ResourceTransferBuilder::new();
        let stdin_slot = builder.push_move(stdin_h).expect("stdin slot");
        let stdout_slot = builder.push_move(stdout_h).expect("stdout slot");
        let stderr_slot = builder.push_move(stderr_h).expect("stderr slot");
        let cwd_slot = builder.push_move(cwd_h).expect("cwd slot");

        let mut req = [0u8; 8192];
        let mut inv = match auth_service::submit_open_session(
            &ep,
            &auth_service::open_session_request {
                flags: 2, // SUDO_POLICY
                target_name_len: 4,
                target_name,
                secret_kind: 1,
                secret_len: secret.len() as u32,
                exec_path_len: exec_path.len() as u32,
                argv_bytes_len: argv_bytes.len() as u32,
                stdin_handle: stdin_slot,
                stdout_handle: stdout_slot,
                stderr_handle: stderr_slot,
                cwd: cwd_slot,
                secret: secret.as_bytes(),
                exec_path: exec_path.as_bytes(),
                argv_bytes: &argv_bytes,
            },
            builder,
            &mut req,
            0,
        ) {
            Ok(inv) => inv,
            Err(err) => {
                eprintln!("sudo: open_session submit failed: {err:?}");
                return 1;
            }
        };
        authd::crypto::zeroize_bytes(unsafe { secret.as_bytes_mut() });
        servicekit::wait_for_completion(inv.get(), 10_000_000);
        let mut resp = [0u8; 64];
        let (reply, mut res) = match auth_service::take_open_session(&mut inv, &mut resp) {
            Ok(pair) => pair,
            Err(err) => {
                eprintln!("sudo: permission denied: {err:?}");
                return 1;
            }
        };
        let Some(child_proc) = res.take(reply.process) else {
            eprintln!("sudo: missing child process handle");
            return 1;
        };
        let proc_ep = unsafe { ProtocolClientEndpoint::from_raw(child_proc.into_raw()) };
        let mut wreq = [0u8; 32];
        if let Ok(mut winv) = process::submit_wait(
            &proc_ep,
            &process::wait_request { flags: 0 },
            ResourceTransferBuilder::new(),
            &mut wreq,
            0,
        ) {
            let _ = servicekit::wait_ready_async(&[winv.get()], None).await;
            let mut wresp = [0u8; 256];
            if let Ok(wreply) = process::take_wait(&mut winv, &mut wresp) {
                return (wreply.status & 0xff) as i32;
            }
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
        println!("sudo: host stub");
    }
}
