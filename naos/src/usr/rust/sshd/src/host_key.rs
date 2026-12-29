//! Persistent Ed25519 SSH host key management.

use std::fs;
use std::io;
use std::path::Path;

use russh::keys::{Algorithm, PrivateKey};

#[derive(Debug)]
pub struct HostKeyLoad {
    pub key: PrivateKey,
    pub persisted: bool,
    pub generated: bool,
}

/// Loads an existing OpenSSH Ed25519 host key from `path`, or generates and
/// persists a new key with `0600` permissions. If the filesystem is read-only
/// or persistence fails, falls back to an ephemeral in-memory key.
pub fn load_or_generate_host_key(path: &Path) -> io::Result<HostKeyLoad> {
    if path.exists() {
        check_private_key_permissions(path)?;
        let pem = fs::read_to_string(path)?;
        let key = PrivateKey::from_openssh(&pem).map_err(|err| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid host key {}: {err}", path.display()),
            )
        })?;
        return Ok(HostKeyLoad {
            key,
            persisted: true,
            generated: false,
        });
    }

    let key = PrivateKey::random(&mut rand_core::OsRng, Algorithm::Ed25519)
        .map_err(|err| io::Error::other(format!("Ed25519 host key generation failed: {err}")))?;

    match persist_host_key(path, &key) {
        Ok(()) => Ok(HostKeyLoad {
            key,
            persisted: true,
            generated: true,
        }),
        Err(err) => {
            log::warn!(
                "sshd: could not persist host key to {}: {err}; using ephemeral host key",
                path.display()
            );
            Ok(HostKeyLoad {
                key,
                persisted: false,
                generated: true,
            })
        }
    }
}

fn persist_host_key(path: &Path, key: &PrivateKey) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    let pem = key
        .to_openssh(russh::keys::ssh_key::LineEnding::LF)
        .map_err(|err| io::Error::other(format!("encode host key: {err}")))?;

    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(pem.as_bytes())?;
        file.sync_all()?;
        Ok(())
    }

    #[cfg(not(unix))]
    {
        fs::write(path, pem.as_bytes())?;
        set_mode_0600_naos(path);
        Ok(())
    }
}

fn check_private_key_permissions(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path)?.permissions().mode();
        if (mode & 0o077) != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "host key {} has overly permissive mode {:04o}; expected 0600",
                    path.display(),
                    mode & 0o777
                ),
            ));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_mode_0600_naos(_path: &Path) {
    // NaOS std::fs does not yet expose PermissionsExt::from_mode; host key
    // creation under /etc/ssh (owned by root) uses default umask.
}
