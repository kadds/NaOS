//! Shared SSH connection, authentication, known_hosts verification, and target parsing.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use russh::client::{self, Handle};
use russh::keys::{PrivateKey, PrivateKeyWithHashAlg, PublicKey};
use russh_sftp::client::SftpSession;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

/// Streaming chunk size for SFTP/SCP file transfers (64 KiB).
pub const TRANSFER_CHUNK_SIZE: usize = 64 * 1024;

/// Host key verification policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrictHostKeyChecking {
    /// Reject unknown or mismatched host keys.
    Yes,
    /// Accept and persist new host keys; reject mismatched keys (default).
    AcceptNew,
    /// Accept any host key without checking `known_hosts`.
    No,
}

impl StrictHostKeyChecking {
    pub fn parse(s: &str) -> Result<Self, SshToolError> {
        match s.to_ascii_lowercase().as_str() {
            "yes" | "true" | "1" => Ok(Self::Yes),
            "accept-new" => Ok(Self::AcceptNew),
            "no" | "false" | "0" => Ok(Self::No),
            _ => Err(SshToolError::Usage(format!(
                "invalid StrictHostKeyChecking value: {s}"
            ))),
        }
    }
}

/// Errors produced by `sftp` / `scp`.
#[derive(Debug)]
pub enum SshToolError {
    Usage(String),
    Io(io::Error),
    HostKey(String),
    Auth(String),
    Ssh(String),
    Sftp(String),
}

impl fmt::Display for SshToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usage(m) => write!(f, "{m}"),
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::HostKey(m) => write!(f, "host key verification failed: {m}"),
            Self::Auth(m) => write!(f, "authentication failed: {m}"),
            Self::Ssh(m) => write!(f, "SSH error: {m}"),
            Self::Sftp(m) => write!(f, "SFTP error: {m}"),
        }
    }
}

impl std::error::Error for SshToolError {}

impl From<io::Error> for SshToolError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// Connection & authentication configuration shared by `sftp` and `scp`.
#[derive(Clone)]
pub struct SshConnectConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub identity_file: Option<PathBuf>,
    pub password: Option<Zeroizing<String>>,
    pub strict_host_key_checking: StrictHostKeyChecking,
    pub known_hosts_path: Option<PathBuf>,
    pub connect_timeout: Duration,
}

impl SshConnectConfig {
    pub fn new(host: String, port: u16, user: String) -> Self {
        Self {
            host,
            port,
            user,
            identity_file: None,
            password: None,
            strict_host_key_checking: StrictHostKeyChecking::AcceptNew,
            known_hosts_path: None,
            connect_timeout: Duration::from_secs(30),
        }
    }

    pub fn effective_known_hosts_path(&self) -> PathBuf {
        if let Some(p) = &self.known_hosts_path {
            return p.clone();
        }
        default_ssh_dir().join("known_hosts")
    }
}

/// Return the default `~/.ssh` directory path.
pub fn default_ssh_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home).join(".ssh");
        }
    }
    PathBuf::from("/root/.ssh")
}

/// Return the current default username (`USER` env or `root`).
pub fn default_user() -> String {
    std::env::var("USER")
        .ok()
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| "root".to_string())
}

/// Format host identifier as used in OpenSSH `known_hosts`.
pub fn format_known_host_entry_host(host: &str, port: u16) -> String {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    if port == 22 {
        bare.to_string()
    } else {
        format!("[{bare}]:{port}")
    }
}

/// Compute OpenSSH-style `SHA256:...` fingerprint of a public key.
pub fn public_key_fingerprint(key: &PublicKey) -> Result<String, SshToolError> {
    let blob = key
        .to_bytes()
        .map_err(|e| SshToolError::HostKey(format!("encode public key: {e}")))?;
    let digest = Sha256::digest(&blob);
    let b64 = base64::engine::general_purpose::STANDARD_NO_PAD.encode(digest);
    Ok(format!("SHA256:{b64}"))
}

/// Verify (and optionally record) a server public key against `known_hosts`.
pub fn verify_host_key(
    known_hosts_path: &Path,
    host: &str,
    port: u16,
    server_key: &PublicKey,
    policy: StrictHostKeyChecking,
) -> Result<(), SshToolError> {
    if policy == StrictHostKeyChecking::No {
        return Ok(());
    }

    let entry_host = format_known_host_entry_host(host, port);
    let alg = server_key.algorithm();
    let key_alg = alg.as_str();
    let key_blob = server_key
        .to_bytes()
        .map_err(|e| SshToolError::HostKey(format!("serialize host key: {e}")))?;
    let key_b64 = base64::engine::general_purpose::STANDARD.encode(&key_blob);

    let mut host_matched = false;
    if let Ok(content) = fs::read_to_string(known_hosts_path) {
        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.split_whitespace();
            let Some(hosts_col) = parts.next() else {
                continue;
            };
            let Some(alg_col) = parts.next() else {
                continue;
            };
            let Some(b64_col) = parts.next() else {
                continue;
            };

            let matches_host = hosts_col.split(',').any(|h| h == entry_host);
            if matches_host {
                host_matched = true;
                if alg_col == key_alg && b64_col == key_b64 {
                    return Ok(());
                }
            }
        }
    }

    let fp = public_key_fingerprint(server_key).unwrap_or_else(|_| "<unknown>".into());
    if host_matched {
        return Err(SshToolError::HostKey(format!(
            "REMOTE HOST IDENTIFICATION HAS CHANGED for {entry_host} ({key_alg} {fp})"
        )));
    }

    match policy {
        StrictHostKeyChecking::Yes => Err(SshToolError::HostKey(format!(
            "unknown host {entry_host} ({key_alg} {fp}); add to {}",
            known_hosts_path.display()
        ))),
        StrictHostKeyChecking::AcceptNew => {
            if let Some(parent) = known_hosts_path.parent() {
                let _ = fs::create_dir_all(parent);
            }
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(known_hosts_path)?;
            writeln!(file, "{entry_host} {key_alg} {key_b64}")?;
            log::info!("added {entry_host} ({key_alg} {fp}) to known_hosts");
            Ok(())
        }
        StrictHostKeyChecking::No => Ok(()),
    }
}

struct ClientHandler {
    host: String,
    port: u16,
    policy: StrictHostKeyChecking,
    known_hosts_path: PathBuf,
    host_key_err: Arc<std::sync::Mutex<Option<String>>>,
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKey,
    ) -> Result<bool, Self::Error> {
        match verify_host_key(
            &self.known_hosts_path,
            &self.host,
            self.port,
            server_public_key,
            self.policy,
        ) {
            Ok(()) => Ok(true),
            Err(e) => {
                if let Ok(mut slot) = self.host_key_err.lock() {
                    *slot = Some(e.to_string());
                }
                Ok(false)
            }
        }
    }
}

/// Active SSH + SFTP connection.
pub struct ConnectedSftp {
    pub sftp: SftpSession,
    handle: Handle<ClientHandler>,
}

impl ConnectedSftp {
    pub async fn close(self) {
        let _ = self.sftp.close().await;
        let _ = self
            .handle
            .disconnect(russh::Disconnect::ByApplication, "", "en")
            .await;
    }
}

/// Load a private key from an OpenSSH PEM file.
pub fn load_identity_key(path: &Path) -> Result<PrivateKey, SshToolError> {
    let pem = Zeroizing::new(fs::read_to_string(path)?);
    PrivateKey::from_openssh(pem.as_bytes())
        .map_err(|e| SshToolError::Auth(format!("cannot parse identity {}: {e}", path.display())))
}

/// Connect to an SSH server, authenticate, and start the SFTP subsystem.
pub async fn connect_sftp(cfg: &SshConnectConfig) -> Result<ConnectedSftp, SshToolError> {
    let ssh_cfg = Arc::new(client::Config {
        inactivity_timeout: Some(Duration::from_secs(300)),
        ..Default::default()
    });
    let host_key_err = Arc::new(std::sync::Mutex::new(None));
    let handler = ClientHandler {
        host: cfg.host.clone(),
        port: cfg.port,
        policy: cfg.strict_host_key_checking,
        known_hosts_path: cfg.effective_known_hosts_path(),
        host_key_err: Arc::clone(&host_key_err),
    };

    let bare_host = cfg.host.trim_start_matches('[').trim_end_matches(']');
    let addr = if bare_host.contains(':') {
        format!("[{bare_host}]:{}", cfg.port)
    } else {
        format!("{bare_host}:{}", cfg.port)
    };

    let mut handle = tokio::time::timeout(
        cfg.connect_timeout,
        client::connect(ssh_cfg, addr.as_str(), handler),
    )
    .await
    .map_err(|_| SshToolError::Ssh(format!("connection to {addr} timed out")))?
    .map_err(|e| {
        if matches!(e, russh::Error::UnknownKey) {
            let detail = host_key_err
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_else(|| format!("server host key rejected for {addr}"));
            SshToolError::HostKey(detail)
        } else {
            SshToolError::Ssh(format!("connect {addr}: {e}"))
        }
    })?;

    let mut authed = false;

    // 1. Public-key authentication (explicit -i or default ~/.ssh/id_ed25519)
    let candidate_key_path = cfg.identity_file.clone().or_else(|| {
        let p = default_ssh_dir().join("id_ed25519");
        if p.exists() { Some(p) } else { None }
    });

    if let Some(key_path) = candidate_key_path {
        let key = load_identity_key(&key_path)?;
        let res = handle
            .authenticate_publickey(
                &cfg.user,
                PrivateKeyWithHashAlg::new(Arc::new(key), None),
            )
            .await
            .map_err(|e| SshToolError::Auth(format!("publickey auth error: {e}")))?;
        if res.success() {
            authed = true;
        }
    }

    // 2. Password authentication (provided or prompted)
    if !authed {
        let password = if let Some(pw) = &cfg.password {
            Some(pw.clone())
        } else {
            prompt_password(&format!("{}@{}'s password: ", cfg.user, bare_host))
        };

        if let Some(pw) = password {
            let res = handle
                .authenticate_password(&cfg.user, pw.as_str())
                .await
                .map_err(|e| SshToolError::Auth(format!("password auth error: {e}")))?;
            if res.success() {
                authed = true;
            }
        }
    }

    if !authed {
        return Err(SshToolError::Auth(format!(
            "permission denied for {}@{bare_host}",
            cfg.user
        )));
    }

    let channel = handle
        .channel_open_session()
        .await
        .map_err(|e| SshToolError::Ssh(format!("open session channel: {e}")))?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|e| SshToolError::Sftp(format!("request sftp subsystem: {e}")))?;

    let sftp = SftpSession::new(channel.into_stream())
        .await
        .map_err(|e| SshToolError::Sftp(format!("init sftp session: {e}")))?;

    Ok(ConnectedSftp { sftp, handle })
}

fn prompt_password(prompt: &str) -> Option<Zeroizing<String>> {
    use std::io::IsTerminal;
    if !io::stdin().is_terminal() {
        return None;
    }
    let _ = write!(io::stderr(), "{prompt}");
    let _ = io::stderr().flush();
    let mut line = String::new();
    match io::stdin().read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => {
            while line.ends_with('\n') || line.ends_with('\r') {
                line.pop();
            }
            Some(Zeroizing::new(line))
        }
    }
}

/// Parsed remote or local path specification (`[[user@]host:]path` or `[ipv6]:path`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndpointSpec {
    Local(String),
    Remote {
        user: Option<String>,
        host: String,
        path: String,
    },
}

/// Parse an `scp` / `sftp` target argument supporting IPv6 bracket notation `[addr]:path`.
pub fn parse_endpoint_spec(spec: &str) -> EndpointSpec {
    // Explicit local path prefixes: ./, ../, /
    if spec.starts_with('/') || spec.starts_with("./") || spec.starts_with("../") {
        return EndpointSpec::Local(spec.to_string());
    }

    // Check optional user@ prefix followed by [ipv6]:path
    if let Some(bracket_start) = spec.find('[') {
        let prefix = &spec[..bracket_start];
        let valid_prefix = prefix.is_empty() || prefix.ends_with('@');
        if valid_prefix {
            if let Some(rel_end) = spec[bracket_start + 1..].find("]:") {
                let host_end = bracket_start + 1 + rel_end;
                let host = spec[bracket_start + 1..host_end].to_string();
                let path = spec[host_end + 2..].to_string();
                let user = if prefix.is_empty() {
                    None
                } else {
                    Some(prefix[..prefix.len() - 1].to_string())
                };
                return EndpointSpec::Remote { user, host, path };
            }
        }
    }

    // Standard [user@]host:path (colon must appear before any '/')
    if let Some(colon) = spec.find(':') {
        let before_colon = &spec[..colon];
        if !before_colon.is_empty() && !before_colon.contains('/') {
            let path = spec[colon + 1..].to_string();
            let (user, host) = if let Some(at) = before_colon.find('@') {
                (
                    Some(before_colon[..at].to_string()),
                    before_colon[at + 1..].to_string(),
                )
            } else {
                (None, before_colon.to_string())
            };
            if !host.is_empty() {
                return EndpointSpec::Remote { user, host, path };
            }
        }
    }

    EndpointSpec::Local(spec.to_string())
}

/// Parse an `sftp` destination `[user@]host[:path]` or `[user@][ipv6][:path]`.
pub fn parse_sftp_destination(dest: &str) -> Result<(Option<String>, String, Option<String>), SshToolError> {
    match parse_endpoint_spec(dest) {
        EndpointSpec::Remote { user, host, path } => {
            let p = if path.is_empty() { None } else { Some(path) };
            Ok((user, host, p))
        }
        EndpointSpec::Local(raw) => {
            let (user, host_part) = if let Some(at) = raw.find('@') {
                (Some(raw[..at].to_string()), &raw[at + 1..])
            } else {
                (None, raw.as_str())
            };
            let host = host_part
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_string();
            if host.is_empty() {
                return Err(SshToolError::Usage(format!("invalid destination: {dest}")));
            }
            Ok((user, host, None))
        }
    }
}

/// Apply an `-o Key=Value` SSH option to `SshConnectConfig`.
pub fn apply_ssh_option(cfg: &mut SshConnectConfig, opt: &str) -> Result<(), SshToolError> {
    let Some((k, v)) = opt.split_once('=').or_else(|| opt.split_once(' ')) else {
        return Err(SshToolError::Usage(format!("invalid -o option: {opt}")));
    };
    let key = k.trim().to_ascii_lowercase();
    let val = v.trim();
    match key.as_str() {
        "stricthostkeychecking" => {
            cfg.strict_host_key_checking = StrictHostKeyChecking::parse(val)?;
        }
        "userknownhostsfile" => {
            cfg.known_hosts_path = Some(PathBuf::from(val));
        }
        "port" => {
            cfg.port = val
                .parse::<u16>()
                .map_err(|_| SshToolError::Usage(format!("invalid Port: {val}")))?;
        }
        "connecttimeout" => {
            let secs = val
                .parse::<u64>()
                .map_err(|_| SshToolError::Usage(format!("invalid ConnectTimeout: {val}")))?;
            cfg.connect_timeout = Duration::from_secs(secs.max(1));
        }
        _ => {
            log::debug!("ignoring unsupported ssh option {k}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_endpoint_variants() {
        assert_eq!(
            parse_endpoint_spec("./local/file.txt"),
            EndpointSpec::Local("./local/file.txt".into())
        );
        assert_eq!(
            parse_endpoint_spec("/abs/path"),
            EndpointSpec::Local("/abs/path".into())
        );
        assert_eq!(
            parse_endpoint_spec("alice@10.0.2.15:/tmp/a.bin"),
            EndpointSpec::Remote {
                user: Some("alice".into()),
                host: "10.0.2.15".into(),
                path: "/tmp/a.bin".into(),
            }
        );
        assert_eq!(
            parse_endpoint_spec("[2001:db8::1]:/var/log/syslog"),
            EndpointSpec::Remote {
                user: None,
                host: "2001:db8::1".into(),
                path: "/var/log/syslog".into(),
            }
        );
        assert_eq!(
            parse_endpoint_spec("root@[fe80::1]:out.dat"),
            EndpointSpec::Remote {
                user: Some("root".into()),
                host: "fe80::1".into(),
                path: "out.dat".into(),
            }
        );
    }
}
