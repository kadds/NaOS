//! Platform-independent authentication and session backend traits.

use std::fmt;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use russh::keys::PublicKey;
use tokio::sync::{mpsc, oneshot};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AuthenticatedUser {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: String,
    pub shell: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AuthError {
    InvalidCredentials,
    UserNotFound,
    AccountLocked,
    Backend(String),
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidCredentials => write!(f, "invalid credentials"),
            Self::UserNotFound => write!(f, "user not found"),
            Self::AccountLocked => write!(f, "account locked or nologin"),
            Self::Backend(msg) => write!(f, "auth backend error: {msg}"),
        }
    }
}

impl std::error::Error for AuthError {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PtyConfig {
    pub term: String,
    pub cols: u16,
    pub rows: u16,
    pub pix_width: u16,
    pub pix_height: u16,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionSpawnRequest {
    pub user: AuthenticatedUser,
    pub command: Option<String>,
    pub pty: Option<PtyConfig>,
    pub env: Vec<(String, String)>,
}

/// Control handle for an active user session (PTY resize and process teardown).
pub trait SessionControl: Send + Sync {
    fn resize(&self, cols: u16, rows: u16) -> io::Result<()>;
    /// Requests clean teardown (close PTY master + SIGHUP -> grace -> kill).
    fn terminate(&self);
}

pub struct SessionIo {
    pub stdin: mpsc::Sender<Vec<u8>>,
    pub stdout: mpsc::Receiver<Vec<u8>>,
    pub stderr: Option<mpsc::Receiver<Vec<u8>>>,
    pub exit_rx: oneshot::Receiver<u32>,
    pub control: Arc<dyn SessionControl>,
}

pub trait AuthBackend: Send + Sync {
    fn verify_password<'a>(
        &'a self,
        username: &'a str,
        password: &'a str,
    ) -> BoxFuture<'a, Result<AuthenticatedUser, AuthError>>;

    fn lookup_user<'a>(
        &'a self,
        username: &'a str,
    ) -> BoxFuture<'a, Result<AuthenticatedUser, AuthError>>;

    fn read_authorized_keys<'a>(
        &'a self,
        user: &'a AuthenticatedUser,
    ) -> BoxFuture<'a, Result<String, io::Error>> {
        Box::pin(async move {
            let path = PathBuf::from(&user.home)
                .join(".ssh")
                .join("authorized_keys");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&path)?.permissions().mode();
                if (mode & 0o022) != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!(
                            "authorized_keys {} is writable by group/other (mode {:04o})",
                            path.display(),
                            mode & 0o777
                        ),
                    ));
                }
            }
            std::fs::read_to_string(path)
        })
    }
}

pub trait SessionBackend: Send + Sync {
    fn spawn<'a>(&'a self, req: SessionSpawnRequest) -> BoxFuture<'a, io::Result<SessionIo>>;
}

/// Parses OpenSSH `authorized_keys` text into public keys.
/// Blank lines, `#` comments, and malformed/unsupported lines are ignored.
pub fn parse_authorized_keys(contents: &str) -> Vec<PublicKey> {
    let mut keys = Vec::new();
    for raw_line in contents.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        // Standard format: [options] <keytype> <base64> [comment]
        // Try parsing directly first; if options prefix is present, find the keytype token.
        if let Ok(pk) = PublicKey::from_openssh(line) {
            keys.push(pk);
            continue;
        }
        if let Some(pos) = line.find("ssh-ed25519 ")
            && let Ok(pk) = PublicKey::from_openssh(&line[pos..])
        {
            keys.push(pk);
        }
    }
    keys
}
