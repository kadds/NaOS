//! `/bin/passwd` - change password via `naos://system/auth`.

#[cfg(target_os = "naos")]
mod app {
    use std::process;
    use std::time::Duration;

    use naos_idl::{ResourceTransferBuilder, auth_service};
    use naos_sys as sys;

    async fn run() -> i32 {
        if let Err(err) = naos_runtime::init_cli() {
            eprintln!("passwd: init_cli failed: {err}");
            return 2;
        }
        let mut sdir = sys::HANDLE_INVALID;
        naos_runtime::with_context(|_, boot| {
            sdir = boot.service_directory().raw();
        });
        if sdir == sys::HANDLE_INVALID {
            eprintln!("passwd: service directory unavailable");
            return 2;
        }
        let args: Vec<String> = std::env::args().collect();
        if args.len() < 3 {
            eprintln!("usage: passwd <target_uid> <new_password> [old_password]");
            return 2;
        }
        let Ok(target_uid) = args[1].parse::<u32>() else {
            eprintln!("passwd: invalid uid");
            return 2;
        };
        let new_pw = args[2].as_bytes();
        let old_pw = args.get(3).map(|s| s.as_bytes()).unwrap_or(b"");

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
                eprintln!("passwd: connect naos://system/auth failed: {err:?}");
                return 1;
            }
        };
        let mut req = [0u8; 1024];
        let mut inv = match auth_service::submit_change_password(
            &ep,
            &auth_service::change_password_request {
                target_uid,
                old_secret_len: old_pw.len() as u32,
                new_secret_len: new_pw.len() as u32,
                old_secret: old_pw,
                new_secret: new_pw,
            },
            ResourceTransferBuilder::new(),
            &mut req,
            0,
        ) {
            Ok(inv) => inv,
            Err(err) => {
                eprintln!("passwd: submit failed: {err:?}");
                return 1;
            }
        };
        servicekit::wait_for_completion(inv.get(), 5_000_000);
        let mut resp = [0u8; 64];
        if let Err(err) = auth_service::take_change_password(&mut inv, &mut resp) {
            eprintln!("passwd: failed: {err:?}");
            return 1;
        }
        println!("passwd: password updated for uid={target_uid}");
        0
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
        println!("passwd: host stub");
    }
}
