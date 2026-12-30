//! Modern SFTP-backed `scp` client supporting `-r`, `-P`, `-i`, `-p`, and IPv6 `[addr]:path`.

use std::fs::{self, FileTimes};
#[cfg(target_os = "naos")]
use std::os::naos::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use russh_sftp::client::SftpSession;
use russh_sftp::protocol::FileAttributes;

use crate::common::{
    EndpointSpec, SshConnectConfig, SshToolError, apply_ssh_option, connect_sftp, default_user,
    parse_endpoint_spec,
};
use crate::sftp::{download_file_streaming, upload_file_streaming};

/// Parsed CLI options for `scp`.
#[derive(Clone)]
pub struct ScpArgs {
    pub recursive: bool,
    pub preserve: bool,
    pub port: u16,
    pub identity_file: Option<PathBuf>,
    pub ssh_opts: Vec<String>,
    pub sources: Vec<EndpointSpec>,
    pub destination: EndpointSpec,
}

pub fn scp_usage() -> &'static str {
    "Usage: scp [-r] [-p] [-P port] [-i identity_file] [-o option] source ... target"
}

pub fn parse_scp_args<I: IntoIterator<Item = String>>(args: I) -> Result<ScpArgs, SshToolError> {
    let mut recursive = false;
    let mut preserve = false;
    let mut port: u16 = 22;
    let mut identity_file: Option<PathBuf> = None;
    let mut ssh_opts: Vec<String> = Vec::new();
    let mut positional: Vec<String> = Vec::new();

    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-r" => recursive = true,
            "-p" => preserve = true,
            "-P" => {
                let v = it
                    .next()
                    .ok_or_else(|| SshToolError::Usage("scp: -P requires a port".into()))?;
                port = v
                    .parse::<u16>()
                    .map_err(|_| SshToolError::Usage(format!("scp: invalid port: {v}")))?;
            }
            "-i" => {
                let v = it
                    .next()
                    .ok_or_else(|| SshToolError::Usage("scp: -i requires a path".into()))?;
                identity_file = Some(PathBuf::from(v));
            }
            "-o" => {
                let v = it
                    .next()
                    .ok_or_else(|| SshToolError::Usage("scp: -o requires an option".into()))?;
                ssh_opts.push(v);
            }
            "-O" => {
                return Err(SshToolError::Usage(
                    "scp: legacy -O protocol is not supported; SFTP is always used".into(),
                ));
            }
            "-h" | "--help" => {
                return Err(SshToolError::Usage(scp_usage().to_string()));
            }
            s if s.starts_with('-') => {
                return Err(SshToolError::Usage(format!("scp: unknown option: {s}")));
            }
            _ => positional.push(arg),
        }
    }

    if positional.len() < 2 {
        return Err(SshToolError::Usage(scp_usage().to_string()));
    }

    let dest_raw = positional.pop().unwrap();
    let sources = positional
        .into_iter()
        .map(|s| parse_endpoint_spec(&s))
        .collect();
    let destination = parse_endpoint_spec(&dest_raw);

    Ok(ScpArgs {
        recursive,
        preserve,
        port,
        identity_file,
        ssh_opts,
        sources,
        destination,
    })
}

/// Upload a local file or directory to a remote SFTP path.
pub async fn scp_upload(
    sftp: &SftpSession,
    local: &Path,
    remote_dst: &str,
    recursive: bool,
    preserve: bool,
) -> Result<u64, SshToolError> {
    let meta = fs::metadata(local)?;
    if meta.is_dir() {
        if !recursive {
            return Err(SshToolError::Usage(format!(
                "{}: is a directory (use -r)",
                local.display()
            )));
        }
        let target_dir = resolve_remote_target_path(sftp, remote_dst, local).await?;
        let _ = sftp.create_dir(&target_dir).await;
        let mut total = 0u64;
        let mut stack: Vec<(PathBuf, String)> = vec![(local.to_path_buf(), target_dir.clone())];
        while let Some((cur_local, cur_remote)) = stack.pop() {
            for entry in fs::read_dir(&cur_local)? {
                let entry = entry?;
                let child_local = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                let child_remote = join_remote(&cur_remote, &name);
                let cmeta = entry.metadata()?;
                if cmeta.is_dir() {
                    let _ = sftp.create_dir(&child_remote).await;
                    stack.push((child_local, child_remote));
                } else if cmeta.is_file() {
                    total += upload_file_streaming(sftp, &child_local, &child_remote).await?;
                    if preserve {
                        apply_local_meta_to_remote(sftp, &cmeta, &child_remote).await;
                    }
                }
            }
        }
        if preserve {
            apply_local_meta_to_remote(sftp, &meta, &target_dir).await;
        }
        return Ok(total);
    }

    let final_remote = resolve_remote_target_path(sftp, remote_dst, local).await?;
    let bytes = upload_file_streaming(sftp, local, &final_remote).await?;
    if preserve {
        apply_local_meta_to_remote(sftp, &meta, &final_remote).await;
    }
    Ok(bytes)
}

/// Download a remote SFTP file or directory to a local path.
pub async fn scp_download(
    sftp: &SftpSession,
    remote_src: &str,
    local_dst: &Path,
    recursive: bool,
    preserve: bool,
) -> Result<u64, SshToolError> {
    let rmeta = sftp
        .metadata(remote_src)
        .await
        .map_err(|e| SshToolError::Sftp(format!("stat {remote_src}: {e}")))?;

    if rmeta.is_dir() {
        if !recursive {
            return Err(SshToolError::Usage(format!(
                "{remote_src}: is a directory (use -r)"
            )));
        }
        let target_local = if local_dst.is_dir() {
            let base = Path::new(remote_src)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("dir");
            local_dst.join(base)
        } else {
            local_dst.to_path_buf()
        };
        fs::create_dir_all(&target_local)?;

        let mut total = 0u64;
        let mut stack: Vec<(String, PathBuf)> =
            vec![(remote_src.to_string(), target_local.clone())];
        while let Some((cur_remote, cur_local)) = stack.pop() {
            let entries = sftp
                .read_dir(&cur_remote)
                .await
                .map_err(|e| SshToolError::Sftp(format!("readdir {cur_remote}: {e}")))?;
            for entry in entries {
                let name = entry.file_name();
                if name == "." || name == ".." {
                    continue;
                }
                let child_remote = join_remote(&cur_remote, &name);
                let child_local = cur_local.join(&name);
                let emeta = entry.metadata();
                if emeta.is_dir() {
                    fs::create_dir_all(&child_local)?;
                    stack.push((child_remote, child_local));
                } else {
                    total += download_file_streaming(sftp, &child_remote, &child_local).await?;
                    if preserve {
                        apply_remote_meta_to_local(&emeta, &child_local);
                    }
                }
            }
        }
        if preserve {
            apply_remote_meta_to_local(&rmeta, &target_local);
        }
        return Ok(total);
    }

    let final_local = if local_dst.is_dir() {
        let base = Path::new(remote_src)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file");
        local_dst.join(base)
    } else {
        local_dst.to_path_buf()
    };
    let bytes = download_file_streaming(sftp, remote_src, &final_local).await?;
    if preserve {
        apply_remote_meta_to_local(&rmeta, &final_local);
    }
    Ok(bytes)
}

async fn resolve_remote_target_path(
    sftp: &SftpSession,
    remote_dst: &str,
    local_src: &Path,
) -> Result<String, SshToolError> {
    let base = local_src
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    if remote_dst.is_empty() || remote_dst == "." {
        return Ok(base.to_string());
    }
    if remote_dst.ends_with('/') {
        return Ok(join_remote(remote_dst, base));
    }
    if let Ok(meta) = sftp.metadata(remote_dst).await {
        if meta.is_dir() {
            return Ok(join_remote(remote_dst, base));
        }
    }
    Ok(remote_dst.to_string())
}

fn join_remote(dir: &str, name: &str) -> String {
    if dir == "/" {
        format!("/{name}")
    } else {
        format!("{}/{name}", dir.trim_end_matches('/'))
    }
}

async fn apply_local_meta_to_remote(sftp: &SftpSession, meta: &fs::Metadata, remote_path: &str) {
    let mode = meta.permissions().mode() & 0o7777;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as u32);
    let attrs = FileAttributes {
        permissions: Some(mode),
        mtime,
        atime: mtime,
        ..Default::default()
    };
    let _ = sftp.set_metadata(remote_path, attrs).await;
}

fn apply_remote_meta_to_local(meta: &FileAttributes, local_path: &Path) {
    if let Some(perms) = meta.permissions {
        let _ = fs::set_permissions(local_path, fs::Permissions::from_mode(perms & 0o7777));
    }
    if let Some(mtime) = meta.mtime {
        if let Ok(file) = fs::OpenOptions::new().write(true).open(local_path) {
            let t = UNIX_EPOCH + Duration::from_secs(u64::from(mtime));
            let _ = file.set_times(FileTimes::new().set_modified(t));
        }
    }
}

/// Top-level `scp` CLI execution.
pub async fn run_scp_cli(args: ScpArgs) -> Result<(), SshToolError> {
    match &args.destination {
        EndpointSpec::Remote { user, host, path } => {
            let mut cfg = SshConnectConfig::new(
                host.clone(),
                args.port,
                user.clone().unwrap_or_else(default_user),
            );
            cfg.identity_file = args.identity_file.clone();
            for opt in &args.ssh_opts {
                apply_ssh_option(&mut cfg, opt)?;
            }
            let conn = connect_sftp(&cfg).await?;
            let mut result = Ok(());
            for src in &args.sources {
                match src {
                    EndpointSpec::Local(local_path) => {
                        if let Err(e) = scp_upload(
                            &conn.sftp,
                            Path::new(local_path),
                            path,
                            args.recursive,
                            args.preserve,
                        )
                        .await
                        {
                            result = Err(e);
                            break;
                        }
                    }
                    EndpointSpec::Remote { .. } => {
                        result = Err(SshToolError::Usage(
                            "scp: remote-to-remote copy is not supported".into(),
                        ));
                        break;
                    }
                }
            }
            conn.close().await;
            result
        }
        EndpointSpec::Local(local_dst) => {
            for src in &args.sources {
                match src {
                    EndpointSpec::Remote { user, host, path } => {
                        let mut cfg = SshConnectConfig::new(
                            host.clone(),
                            args.port,
                            user.clone().unwrap_or_else(default_user),
                        );
                        cfg.identity_file = args.identity_file.clone();
                        for opt in &args.ssh_opts {
                            apply_ssh_option(&mut cfg, opt)?;
                        }
                        let conn = connect_sftp(&cfg).await?;
                        let res = scp_download(
                            &conn.sftp,
                            path,
                            Path::new(local_dst),
                            args.recursive,
                            args.preserve,
                        )
                        .await;
                        conn.close().await;
                        res?;
                    }
                    EndpointSpec::Local(_) => {
                        return Err(SshToolError::Usage(
                            "scp: local-to-local copy is not supported; use cp".into(),
                        ));
                    }
                }
            }
            Ok(())
        }
    }
}
