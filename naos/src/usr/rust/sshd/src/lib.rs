//! NaOS native SSH-2 daemon (`sshd`).

pub mod backend;
pub mod config;
pub mod host_key;
pub mod rate_limit;
pub mod server;
pub mod session;
pub mod sftp;

#[cfg(target_os = "naos")]
pub mod naos_auth;
#[cfg(target_os = "naos")]
pub mod naos_session;

use std::io;
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::backend::{AuthBackend, SessionBackend};
use crate::config::SshdConfig;
use crate::host_key::load_or_generate_host_key;
use crate::server::{SshServer, build_russh_config};

/// Accepts connections on `listener` and enforces `LoginGraceTime` on each
/// unauthenticated session before handing off to `russh::server::run_stream`.
pub async fn serve_listener(
    ssh_server: SshServer,
    russh_cfg: Arc<russh::server::Config>,
    listener: &TcpListener,
) -> io::Result<()> {
    let grace_secs = ssh_server.config.login_grace_time_secs;
    loop {
        let (socket, peer_addr) = listener.accept().await?;
        let cfg = Arc::clone(&russh_cfg);
        let (auth_done_tx, auth_done_rx) = oneshot::channel::<()>();
        let handler = ssh_server.new_connection(Some(peer_addr), Some(auth_done_tx));

        tokio::spawn(async move {
            let run = russh::server::run_stream(cfg, socket, handler);
            if grace_secs == 0 {
                if let Err(err) = run.await {
                    log::debug!("sshd: session from {peer_addr} ended: {err}");
                }
                return;
            }

            let grace = Duration::from_secs(grace_secs);
            tokio::pin!(run);
            tokio::select! {
                res = &mut run => {
                    if let Err(err) = res {
                        log::debug!("sshd: session from {peer_addr} ended: {err}");
                    }
                }
                auth_res = auth_done_rx => {
                    // Authenticated (or handler dropped before auth); continue normally.
                    if auth_res.is_ok()
                        && let Err(err) = run.await
                    {
                        log::debug!("sshd: session from {peer_addr} ended: {err}");
                    }
                }
                _ = tokio::time::sleep(grace) => {
                    log::warn!(
                        "sshd: login grace time ({grace_secs}s) exceeded for {peer_addr}; disconnecting"
                    );
                }
            }
        });
    }
}

/// Loads or generates the host key, binds `config.socket_addr()`, and runs the
/// SSH-2 server loop until cancelled or a fatal listener error occurs.
pub async fn serve(
    config: SshdConfig,
    auth_backend: Arc<dyn AuthBackend>,
    session_backend: Arc<dyn SessionBackend>,
) -> io::Result<()> {
    let loaded = load_or_generate_host_key(&config.host_key_path)?;
    let fingerprint = loaded.key.fingerprint(russh::keys::HashAlg::Sha256);
    log::info!(
        "sshd: host key {} (generated={}, persisted={}, fingerprint={})",
        config.host_key_path.display(),
        loaded.generated,
        loaded.persisted,
        fingerprint
    );

    let russh_cfg = Arc::new(build_russh_config(&config, loaded.key));
    let bind_addr = config.socket_addr();
    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr().unwrap_or(bind_addr);
    log::info!("sshd: listening on {}", local_addr);

    let ssh_server = SshServer::new(Arc::new(config), auth_backend, session_backend);
    serve_listener(ssh_server, russh_cfg, &listener).await
}
