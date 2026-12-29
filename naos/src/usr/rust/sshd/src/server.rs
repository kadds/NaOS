//! `russh::server::Server` and `russh::server::Handler` implementation.

use std::borrow::Cow;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use russh::keys::{Algorithm, PrivateKey, PublicKey};
use russh::server::{Auth, Msg, Session};
use russh::{Channel, ChannelId, MethodKind, MethodSet, Preferred};
use tokio::net::TcpStream;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use zeroize::Zeroize;

use crate::backend::{
    AuthBackend, AuthenticatedUser, PtyConfig, SessionBackend, SessionSpawnRequest,
    parse_authorized_keys,
};
use crate::config::{PermitRootLogin, SshdConfig};
use crate::rate_limit::AuthRateLimiter;
use crate::session::ActiveSession;
use crate::sftp::SftpHandler;

fn allowed_auth_methods(cfg: &SshdConfig) -> MethodSet {
    let mut methods = MethodSet::empty();
    if cfg.pubkey_authentication {
        methods.push(MethodKind::PublicKey);
    }
    if cfg.password_authentication {
        methods.push(MethodKind::Password);
    }
    methods
}

/// Builds a pure-Rust `russh::server::Config` using modern SSH-2 algorithms.
pub fn build_russh_config(cfg: &SshdConfig, host_key: PrivateKey) -> russh::server::Config {
    let (keepalive_interval, keepalive_max, inactivity_timeout) =
        if cfg.client_alive_interval_secs > 0 {
            let max = cfg.client_alive_count_max.max(1);
            (
                Some(Duration::from_secs(cfg.client_alive_interval_secs)),
                max,
                Some(Duration::from_secs(
                    cfg.client_alive_interval_secs.saturating_mul(max as u64),
                )),
            )
        } else {
            (None, 0, None)
        };

    russh::server::Config {
        keys: vec![host_key],
        methods: allowed_auth_methods(cfg),
        auth_rejection_time: Duration::from_millis(200),
        auth_rejection_time_initial: Some(Duration::from_millis(0)),
        keepalive_interval,
        keepalive_max,
        inactivity_timeout,
        preferred: Preferred {
            kex: Cow::Borrowed(&[russh::kex::CURVE25519]),
            key: Cow::Borrowed(&[Algorithm::Ed25519]),
            cipher: Cow::Borrowed(&[
                russh::cipher::CHACHA20_POLY1305,
                russh::cipher::AES_256_GCM,
            ]),
            compression: Cow::Borrowed(&[russh::compression::NONE]),
            ..Preferred::default()
        },
        ..Default::default()
    }
}

#[derive(Clone)]
pub struct SshServer {
    pub config: Arc<SshdConfig>,
    pub auth_backend: Arc<dyn AuthBackend>,
    pub session_backend: Arc<dyn SessionBackend>,
    pub rate_limiter: Arc<AuthRateLimiter>,
    pub unauth_semaphore: Arc<Semaphore>,
}

impl SshServer {
    pub fn new(
        config: Arc<SshdConfig>,
        auth_backend: Arc<dyn AuthBackend>,
        session_backend: Arc<dyn SessionBackend>,
    ) -> Self {
        let max_startups = config.max_startups.max(1);
        Self {
            config,
            auth_backend,
            session_backend,
            rate_limiter: Arc::new(AuthRateLimiter::default()),
            unauth_semaphore: Arc::new(Semaphore::new(max_startups)),
        }
    }
    pub fn new_connection(
        &self,
        peer_addr: Option<SocketAddr>,
        auth_done_tx: Option<oneshot::Sender<()>>,
    ) -> ConnectionHandler {
        let unauth_permit = Arc::clone(&self.unauth_semaphore).try_acquire_owned().ok();
        let rejected_max_startups = unauth_permit.is_none();
        if rejected_max_startups {
            log::warn!(
                "sshd: MaxStartups ({}) reached; rejecting connection from {:?}",
                self.config.max_startups,
                peer_addr
            );
        } else {
            log::info!("sshd: accepted connection from {:?}", peer_addr);
        }
        ConnectionHandler {
            peer_addr,
            config: Arc::clone(&self.config),
            auth_backend: Arc::clone(&self.auth_backend),
            session_backend: Arc::clone(&self.session_backend),
            rate_limiter: Arc::clone(&self.rate_limiter),
            unauth_permit,
            auth_done_tx,
            rejected_max_startups,
            auth_failures: 0,
            authenticated_user: None,
            channels: HashMap::new(),
        }
    }
}

impl russh::server::Server for SshServer {
    type Handler = ConnectionHandler;

    fn new_client(&mut self, peer_addr: Option<SocketAddr>) -> Self::Handler {
        self.new_connection(peer_addr, None)
    }

    fn handle_session_error(&mut self, error: <Self::Handler as russh::server::Handler>::Error) {
        log::debug!("sshd: session ended with error: {error}");
    }
}

struct ChannelState {
    raw_channel: Option<Channel<Msg>>,
    pty: Option<PtyConfig>,
    env: Vec<(String, String)>,
    active: Option<ActiveSession>,
}

pub struct ConnectionHandler {
    peer_addr: Option<SocketAddr>,
    config: Arc<SshdConfig>,
    auth_backend: Arc<dyn AuthBackend>,
    session_backend: Arc<dyn SessionBackend>,
    rate_limiter: Arc<AuthRateLimiter>,
    unauth_permit: Option<OwnedSemaphorePermit>,
    auth_done_tx: Option<oneshot::Sender<()>>,
    rejected_max_startups: bool,
    auth_failures: u32,
    authenticated_user: Option<AuthenticatedUser>,
    channels: HashMap<ChannelId, ChannelState>,
}

impl ConnectionHandler {
    fn peer_ip(&self) -> Option<IpAddr> {
        self.peer_addr.map(|addr| addr.ip())
    }

    fn root_login_allowed(&self, via_password: bool) -> bool {
        match self.config.permit_root_login {
            PermitRootLogin::Yes => true,
            PermitRootLogin::No => false,
            PermitRootLogin::ProhibitPassword => !via_password,
        }
    }

    async fn record_auth_failure(&mut self, user: &str) -> Result<Auth, russh::Error> {
        self.auth_failures = self.auth_failures.saturating_add(1);
        let delay = self.rate_limiter.record_failure(self.peer_ip(), user);
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
        if self.auth_failures >= self.config.max_auth_tries {
            log::warn!(
                "sshd: max auth tries ({}) exceeded for user '{}' from {:?}",
                self.config.max_auth_tries,
                user,
                self.peer_addr
            );
            return Err(russh::Error::Disconnect);
        }
        Ok(Auth::Reject {
            proceed_with_methods: Some(allowed_auth_methods(&self.config)),
            partial_success: false,
        })
    }

    async fn check_pubkey_authorized(
        &self,
        user: &str,
        key: &PublicKey,
    ) -> Result<Option<AuthenticatedUser>, ()> {
        if !self.config.pubkey_authentication {
            return Ok(None);
        }
        if user == "root" && !self.root_login_allowed(false) {
            return Ok(None);
        }
        let Ok(user_info) = self.auth_backend.lookup_user(user).await else {
            return Ok(None);
        };
        if user_info.uid == 0 && !self.root_login_allowed(false) {
            return Ok(None);
        }
        let Ok(contents) = self.auth_backend.read_authorized_keys(&user_info).await else {
            return Ok(None);
        };
        let authorized = parse_authorized_keys(&contents);
        if authorized.iter().any(|k| k.key_data() == key.key_data()) {
            Ok(Some(user_info))
        } else {
            Ok(None)
        }
    }

    async fn start_session(
        &mut self,
        channel_id: ChannelId,
        command: Option<String>,
        session: &mut Session,
    ) -> Result<(), russh::Error> {
        let Some(user) = self.authenticated_user.clone() else {
            session.channel_failure(channel_id)?;
            return Ok(());
        };
        let Some(ch) = self.channels.get_mut(&channel_id) else {
            session.channel_failure(channel_id)?;
            return Ok(());
        };
        if ch.active.is_some() {
            session.channel_failure(channel_id)?;
            return Ok(());
        }

        let req = SessionSpawnRequest {
            user,
            command,
            pty: ch.pty.clone(),
            env: ch.env.clone(),
        };
        match self.session_backend.spawn(req).await {
            Ok(io) => {
                let handle = session.handle();
                ch.raw_channel = None;
                ch.active = Some(ActiveSession::start(channel_id, handle, io));
                session.channel_success(channel_id)?;
            }
            Err(err) => {
                log::warn!("sshd: failed to spawn session on channel {:?}: {err}", channel_id);
                session.channel_failure(channel_id)?;
            }
        }
        Ok(())
    }
}

impl russh::server::Handler for ConnectionHandler {
    type Error = russh::Error;

    async fn auth_none(&mut self, _user: &str) -> Result<Auth, Self::Error> {
        if self.rejected_max_startups {
            return Err(russh::Error::Disconnect);
        }
        Ok(Auth::Reject {
            proceed_with_methods: Some(allowed_auth_methods(&self.config)),
            partial_success: false,
        })
    }

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        if self.rejected_max_startups {
            return Err(russh::Error::Disconnect);
        }
        if !self.config.password_authentication {
            return self.record_auth_failure(user).await;
        }
        if user == "root" && !self.root_login_allowed(true) {
            return self.record_auth_failure(user).await;
        }

        let mut pw_buf = password.as_bytes().to_vec();
        let pw_str = std::str::from_utf8(&pw_buf).unwrap_or("");
        let result = self.auth_backend.verify_password(user, pw_str).await;
        pw_buf.zeroize();

        match result {
            Ok(user_info) => {
                if user_info.uid == 0 && !self.root_login_allowed(true) {
                    return self.record_auth_failure(user).await;
                }
                self.rate_limiter.record_success(self.peer_ip(), user);
                log::info!(
                    "sshd: password auth succeeded for '{}' (uid={}) from {:?}",
                    user_info.name,
                    user_info.uid,
                    self.peer_addr
                );
                self.authenticated_user = Some(user_info);
                Ok(Auth::Accept)
            }
            Err(err) => {
                log::info!(
                    "sshd: password auth failed for '{}' from {:?}: {err}",
                    user,
                    self.peer_addr
                );
                self.record_auth_failure(user).await
            }
        }
    }

    async fn auth_publickey_offered(
        &mut self,
        user: &str,
        public_key: &PublicKey,
    ) -> Result<Auth, Self::Error> {
        if self.rejected_max_startups {
            return Err(russh::Error::Disconnect);
        }
        if let Ok(Some(_)) = self.check_pubkey_authorized(user, public_key).await {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::Reject {
                proceed_with_methods: Some(allowed_auth_methods(&self.config)),
                partial_success: false,
            })
        }
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        public_key: &PublicKey,
    ) -> Result<Auth, Self::Error> {
        if self.rejected_max_startups {
            return Err(russh::Error::Disconnect);
        }
        match self.check_pubkey_authorized(user, public_key).await {
            Ok(Some(user_info)) => {
                self.rate_limiter.record_success(self.peer_ip(), user);
                log::info!(
                    "sshd: publickey auth succeeded for '{}' (uid={}) from {:?}",
                    user_info.name,
                    user_info.uid,
                    self.peer_addr
                );
                self.authenticated_user = Some(user_info);
                Ok(Auth::Accept)
            }
            _ => {
                log::info!(
                    "sshd: publickey auth failed for '{}' from {:?}",
                    user,
                    self.peer_addr
                );
                self.record_auth_failure(user).await
            }
        }
    }

    async fn auth_succeeded(&mut self, _session: &mut Session) -> Result<(), Self::Error> {
        // Release MaxStartups slot and cancel LoginGraceTime once authenticated.
        self.unauth_permit.take();
        if let Some(tx) = self.auth_done_tx.take() {
            let _ = tx.send(());
        }
        Ok(())
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        _session: &mut Session,
    ) -> Result<bool, Self::Error> {
        if self.authenticated_user.is_none() {
            return Ok(false);
        }
        if self.channels.len() >= self.config.max_sessions {
            return Ok(false);
        }
        let id = channel.id();
        self.channels.insert(
            id,
            ChannelState {
                raw_channel: Some(channel),
                pty: None,
                env: Vec::new(),
                active: None,
            },
        );
        Ok(true)
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host_to_connect: &str,
        port_to_connect: u32,
        originator_address: &str,
        originator_port: u32,
        _session: &mut Session,
    ) -> Result<bool, Self::Error> {
        if self.authenticated_user.is_none() || !self.config.allow_tcp_forwarding {
            return Ok(false);
        }
        let Ok(port) = u16::try_from(port_to_connect) else {
            return Ok(false);
        };
        let target = format!("{host_to_connect}:{port}");
        log::info!(
            "sshd: direct-tcpip from {}:{} -> {}",
            originator_address,
            originator_port,
            target
        );
        match TcpStream::connect(&target).await {
            Ok(mut upstream) => {
                tokio::spawn(async move {
                    let mut stream = channel.into_stream();
                    let _ = tokio::io::copy_bidirectional(&mut stream, &mut upstream).await;
                });
                Ok(true)
            }
            Err(err) => {
                log::warn!("sshd: direct-tcpip connect to {target} failed: {err}");
                Ok(false)
            }
        }
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        term: &str,
        col_width: u32,
        row_height: u32,
        pix_width: u32,
        pix_height: u32,
        _modes: &[(russh::Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let Some(ch) = self.channels.get_mut(&channel) else {
            session.channel_failure(channel)?;
            return Ok(());
        };
        ch.pty = Some(PtyConfig {
            term: if term.is_empty() {
                "xterm-256color".to_string()
            } else {
                term.to_string()
            },
            cols: (col_width.clamp(1, u16::MAX as u32)) as u16,
            rows: (row_height.clamp(1, u16::MAX as u32)) as u16,
            pix_width: pix_width.min(u16::MAX as u32) as u16,
            pix_height: pix_height.min(u16::MAX as u32) as u16,
        });
        session.channel_success(channel)?;
        Ok(())
    }

    async fn env_request(
        &mut self,
        channel: ChannelId,
        variable_name: &str,
        variable_value: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let Some(ch) = self.channels.get_mut(&channel) else {
            session.channel_failure(channel)?;
            return Ok(());
        };
        if self.config.is_env_accepted(variable_name, variable_value) {
            if let Some(existing) = ch.env.iter_mut().find(|(k, _)| k == variable_name) {
                existing.1 = variable_value.to_string();
            } else {
                ch.env
                    .push((variable_name.to_string(), variable_value.to_string()));
            }
            session.channel_success(channel)?;
        } else {
            session.channel_failure(channel)?;
        }
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.start_session(channel, None, session).await
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        let Ok(cmd) = std::str::from_utf8(data) else {
            session.channel_failure(channel)?;
            return Ok(());
        };
        self.start_session(channel, Some(cmd.to_string()), session)
            .await
    }

    async fn subsystem_request(
        &mut self,
        channel_id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if name != "sftp" || !self.config.sftp_enabled {
            session.channel_failure(channel_id)?;
            return Ok(());
        }
        let Some(user) = self.authenticated_user.clone() else {
            session.channel_failure(channel_id)?;
            return Ok(());
        };
        let Some(ch) = self.channels.get_mut(&channel_id) else {
            session.channel_failure(channel_id)?;
            return Ok(());
        };
        let Some(raw_channel) = ch.raw_channel.take() else {
            session.channel_failure(channel_id)?;
            return Ok(());
        };
        session.channel_success(channel_id)?;
        let home = PathBuf::from(&user.home);
        let restrict_to_home = user.uid != 0;
        tokio::spawn(async move {
            let handler = SftpHandler::new(home, restrict_to_home);
            russh_sftp::server::run(raw_channel.into_stream(), handler).await;
        });
        Ok(())
    }

    async fn window_change_request(
        &mut self,
        channel: ChannelId,
        col_width: u32,
        row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(ch) = self.channels.get(&channel)
            && let Some(active) = &ch.active
        {
            let cols = (col_width.clamp(1, u16::MAX as u32)) as u16;
            let rows = (row_height.clamp(1, u16::MAX as u32)) as u16;
            active.resize(cols, rows);
        }
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(ch) = self.channels.get(&channel)
            && let Some(active) = &ch.active
        {
            active.write_stdin(data).await;
        }
        Ok(())
    }

    async fn channel_eof(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(ch) = self.channels.get_mut(&channel)
            && let Some(active) = &mut ch.active
        {
            active.close_stdin();
        }
        Ok(())
    }

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(mut ch) = self.channels.remove(&channel)
            && let Some(mut active) = ch.active.take()
        {
            active.terminate();
        }
        Ok(())
    }
}

impl Drop for ConnectionHandler {
    fn drop(&mut self) {
        for (_, mut ch) in self.channels.drain() {
            if let Some(mut active) = ch.active.take() {
                active.terminate();
            }
        }
        log::info!("sshd: connection closed for {:?}", self.peer_addr);
    }
}
