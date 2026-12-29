//! `sshd` entry point (multi-threaded Tokio runtime on NaOS).

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> std::process::ExitCode {
    #[cfg(target_os = "naos")]
    {
        let status = servicekit::run("sshd", run_naos).await;
        return std::process::ExitCode::from(status as u8);
    }

    #[cfg(not(target_os = "naos"))]
    {
        println!("sshd: host build OK (run `cargo test --locked -p sshd` for integration suite)");
        std::process::ExitCode::SUCCESS
    }
}

#[cfg(target_os = "naos")]
async fn run_naos(context: servicekit::Context) -> i64 {
    use std::path::Path;
    use std::sync::Arc;

    use naos_idl::{ProtocolClientEndpoint, ResourceTransferBuilder, directory};
    use sshd::config::{DEFAULT_CONFIG_PATH, SshdConfig};
    use sshd::naos_auth::NaosAuthBackend;
    use sshd::naos_session::NaosSessionBackend;

    let sdir = context.service_directory_handle();
    if let Err(err) = std::os::naos::init_service_directory(sdir) {
        log::warn!("sshd: init_service_directory failed: {err}");
    }

    if std::env::args().any(|a| a == "--tokio-net-smoke") {
        return run_tokio_net_smoke().await;
    }

    let Some((root_raw, cwd_raw)) = servicekit::take_root_and_current() else {
        log::error!("sshd: missing root/cwd bootstrap handles");
        return 1;
    };

    // Clone root_raw via Directory::clone_binding (Directory endpoints do not
    // grant kernel RIGHT_DUPLICATE) so std::fs and NaosSessionBackend each own
    // an independent Directory binding.
    let root_for_session = {
        let root_ep =
            core::mem::ManuallyDrop::new(unsafe { ProtocolClientEndpoint::from_raw(root_raw) });
        let mut clone_wire = [0u8; 32];
        let Ok(mut clone_inv) = directory::submit_clone_binding(
            &root_ep,
            &directory::clone_binding_request {},
            ResourceTransferBuilder::new(),
            &mut clone_wire,
            0,
        ) else {
            log::error!("sshd: clone_binding submit failed");
            return 1;
        };
        if let Err(st) = servicekit::wait_ready_async(&[clone_inv.get()], None).await {
            log::error!("sshd: clone_binding wait failed: {st}");
            return 1;
        }
        let mut resp_wire = [0u8; 64];
        match directory::take_clone_binding(&mut clone_inv, &mut resp_wire) {
            Ok((resp, mut res)) => match res.take(resp.directory) {
                Some(h) => h.into_raw(),
                None => {
                    log::error!("sshd: clone_binding missing directory handle");
                    return 1;
                }
            },
            Err(err) => {
                log::error!("sshd: clone_binding failed: {err:?}");
                return 1;
            }
        }
    };

    if let Err(err) = std::os::naos::init_fs(root_raw, cwd_raw) {
        log::error!("sshd: init_fs failed: {err}");
        return 1;
    }

    let config = SshdConfig::load_or_default(Path::new(DEFAULT_CONFIG_PATH));
    let auth = Arc::new(NaosAuthBackend::new(sdir));
    let session = Arc::new(NaosSessionBackend::new(sdir, root_for_session));

    match sshd::serve(config, auth, session).await {
        Ok(()) => 0,
        Err(err) => {
            log::error!("sshd: fatal server error: {err}");
            1
        }
    }
}

#[cfg(target_os = "naos")]
async fn run_tokio_net_smoke() -> i64 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream, UdpSocket};

    macro_rules! check {
        ($step:expr, $expr:expr) => {
            match $expr {
                Ok(v) => v,
                Err(e) => {
                    log::error!("tokio-net-smoke: {} failed: {e}", $step);
                    return 1;
                }
            }
        };
    }

    // 1. TCP concurrent echo + half-close test
    let listener = check!("TcpListener::bind", TcpListener::bind("127.0.0.1:0").await);
    let addr = check!("TcpListener::local_addr", listener.local_addr());
    log::info!("tokio-net-smoke: bound TCP listener on {addr}");
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        let (mut rd, mut wr) = stream.into_split();
        let mut buf = Vec::new();
        rd.read_to_end(&mut buf).await?;
        wr.write_all(&buf).await?;
        wr.shutdown().await?;
        std::io::Result::Ok(())
    });

    let client = check!("TcpStream::connect", TcpStream::connect(addr).await);
    let (mut crd, mut cwr) = client.into_split();
    let payload: Vec<u8> = (0..40_000u32).map(|i| (i % 251) as u8).collect();
    let expected = payload.clone();
    let write_task = tokio::spawn(async move {
        cwr.write_all(&payload).await?;
        cwr.shutdown().await?;
        std::io::Result::Ok(())
    });
    let mut echoed = Vec::new();
    check!("TcpStream::read_to_end", crd.read_to_end(&mut echoed).await);
    check!("write_task join", check!("write_task panic", write_task.await));
    check!("server join", check!("server panic", server.await));
    if echoed != expected {
        log::error!(
            "tokio-net-smoke: TCP echo mismatch ({} != {})",
            echoed.len(),
            expected.len()
        );
        return 1;
    }

    // 2. UDP round-trip test
    let u1 = check!("UdpSocket::bind u1", UdpSocket::bind("127.0.0.1:0").await);
    let u2 = check!("UdpSocket::bind u2", UdpSocket::bind("127.0.0.1:0").await);
    let u2_addr = check!("u2.local_addr", u2.local_addr());
    check!("u1.send_to", u1.send_to(b"naos-tokio-udp", u2_addr).await);
    let mut ubuf = [0u8; 64];
    let (n, from) = check!("u2.recv_from", u2.recv_from(&mut ubuf).await);
    let u1_addr = check!("u1.local_addr", u1.local_addr());
    if &ubuf[..n] != b"naos-tokio-udp" || from != u1_addr {
        log::error!("tokio-net-smoke: UDP mismatch (from={from}, expected={u1_addr})");
        return 1;
    }

    log::info!("tokio-net-smoke: PASS (tcp 40KB echo + half-close + udp)");
    0
}
