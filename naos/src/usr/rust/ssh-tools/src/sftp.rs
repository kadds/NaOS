//! SFTP interactive REPL and `-b` batch client built on `russh-sftp`.

use std::fs::{self, File};
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};

use russh_sftp::client::SftpSession;
use russh_sftp::protocol::{FileAttributes, OpenFlags};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::common::{
    SshConnectConfig, SshToolError, TRANSFER_CHUNK_SIZE, apply_ssh_option, connect_sftp,
    default_user, parse_sftp_destination,
};

/// Parsed CLI options for `sftp`.
#[derive(Clone)]
pub struct SftpArgs {
    pub config: SshConnectConfig,
    pub batch_file: Option<PathBuf>,
    pub initial_remote_path: Option<String>,
}

pub fn parse_sftp_args<I: IntoIterator<Item = String>>(args: I) -> Result<SftpArgs, SshToolError> {
    let mut port: u16 = 22;
    let mut identity: Option<PathBuf> = None;
    let mut batch_file: Option<PathBuf> = None;
    let mut ssh_opts: Vec<String> = Vec::new();
    let mut dest: Option<String> = None;

    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "-P" => {
                let v = it
                    .next()
                    .ok_or_else(|| SshToolError::Usage("sftp: -P requires a port".into()))?;
                port = v
                    .parse::<u16>()
                    .map_err(|_| SshToolError::Usage(format!("sftp: invalid port: {v}")))?;
            }
            "-i" => {
                let v = it
                    .next()
                    .ok_or_else(|| SshToolError::Usage("sftp: -i requires a path".into()))?;
                identity = Some(PathBuf::from(v));
            }
            "-b" => {
                let v = it
                    .next()
                    .ok_or_else(|| SshToolError::Usage("sftp: -b requires a batch file".into()))?;
                batch_file = Some(PathBuf::from(v));
            }
            "-o" => {
                let v = it
                    .next()
                    .ok_or_else(|| SshToolError::Usage("sftp: -o requires an option".into()))?;
                ssh_opts.push(v);
            }
            "-h" | "--help" => {
                return Err(SshToolError::Usage(sftp_usage().to_string()));
            }
            s if s.starts_with('-') => {
                return Err(SshToolError::Usage(format!("sftp: unknown option: {s}")));
            }
            _ => {
                if dest.is_some() {
                    return Err(SshToolError::Usage(
                        "sftp: unexpected extra argument".into(),
                    ));
                }
                dest = Some(arg);
            }
        }
    }

    let dest_str = dest.ok_or_else(|| SshToolError::Usage(sftp_usage().to_string()))?;
    let (user_opt, host, initial_remote_path) = parse_sftp_destination(&dest_str)?;
    let user = user_opt.unwrap_or_else(default_user);

    let mut config = SshConnectConfig::new(host, port, user);
    config.identity_file = identity;
    for opt in ssh_opts {
        apply_ssh_option(&mut config, &opt)?;
    }

    Ok(SftpArgs {
        config,
        batch_file,
        initial_remote_path,
    })
}

pub fn sftp_usage() -> &'static str {
    "Usage: sftp [-P port] [-i identity_file] [-b batchfile] [-o option] [user@]host[:path]"
}

/// Stateful SFTP session wrapper supporting relative local & remote working directories.
pub struct SftpRunner<'a> {
    sftp: &'a SftpSession,
    remote_cwd: String,
    local_cwd: PathBuf,
}

impl<'a> SftpRunner<'a> {
    pub async fn new(sftp: &'a SftpSession, initial_remote: Option<&str>) -> Result<Self, SshToolError> {
        let base = sftp
            .canonicalize(".")
            .await
            .unwrap_or_else(|_| "/".to_string());
        let remote_cwd = if let Some(init) = initial_remote {
            sftp.canonicalize(init)
                .await
                .map_err(|e| SshToolError::Sftp(format!("cd {init}: {e}")))?
        } else {
            base
        };
        let local_cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
        Ok(Self {
            sftp,
            remote_cwd,
            local_cwd,
        })
    }

    pub fn remote_cwd(&self) -> &str {
        &self.remote_cwd
    }

    fn resolve_remote(&self, path: &str) -> String {
        if path.starts_with('/') {
            path.to_string()
        } else if self.remote_cwd == "/" {
            format!("/{path}")
        } else {
            format!("{}/{path}", self.remote_cwd.trim_end_matches('/'))
        }
    }

    fn resolve_local(&self, path: &str) -> PathBuf {
        let p = Path::new(path);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.local_cwd.join(p)
        }
    }

    /// Execute a single SFTP command line. Returns `Ok(true)` to continue, `Ok(false)` on exit.
    pub async fn exec_line<W: Write>(&mut self, line: &str, out: &mut W) -> Result<bool, SshToolError> {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            return Ok(true);
        }
        let tokens = split_shell_words(trimmed);
        if tokens.is_empty() {
            return Ok(true);
        }

        let cmd = tokens[0].as_str();
        let args = &tokens[1..];
        match cmd {
            "quit" | "exit" | "bye" => return Ok(false),
            "help" | "?" => {
                writeln!(
                    out,
                    "Commands: ls [path], cd <path>, pwd, lls [path], lcd <path>, lpwd, get <remote> [local], put <local> [remote], mkdir <path>, rmdir <path>, rm <path>, rename <old> <new>, stat <path>, chmod <octal> <path>, quit"
                )?;
            }
            "pwd" => {
                writeln!(out, "Remote working directory: {}", self.remote_cwd)?;
            }
            "lpwd" => {
                writeln!(out, "Local working directory: {}", self.local_cwd.display())?;
            }
            "cd" => {
                let target = args
                    .first()
                    .ok_or_else(|| SshToolError::Usage("cd requires a path".into()))?;
                let resolved = self.resolve_remote(target);
                let canon = self
                    .sftp
                    .canonicalize(&resolved)
                    .await
                    .map_err(|e| SshToolError::Sftp(format!("cd {target}: {e}")))?;
                let meta = self
                    .sftp
                    .metadata(&canon)
                    .await
                    .map_err(|e| SshToolError::Sftp(format!("cd {target}: {e}")))?;
                if !meta.is_dir() {
                    return Err(SshToolError::Sftp(format!("{target}: not a directory")));
                }
                self.remote_cwd = canon;
            }
            "lcd" => {
                let target = args
                    .first()
                    .ok_or_else(|| SshToolError::Usage("lcd requires a path".into()))?;
                let resolved = self.resolve_local(target);
                let canon = fs::canonicalize(&resolved)?;
                if !canon.is_dir() {
                    return Err(SshToolError::Usage(format!(
                        "{}: not a directory",
                        resolved.display()
                    )));
                }
                self.local_cwd = canon;
            }
            "ls" | "dir" => {
                let target = args
                    .first()
                    .map(|p| self.resolve_remote(p))
                    .unwrap_or_else(|| self.remote_cwd.clone());
                let entries = self
                    .sftp
                    .read_dir(&target)
                    .await
                    .map_err(|e| SshToolError::Sftp(format!("ls {target}: {e}")))?;
                let mut names: Vec<(String, u64, bool)> = entries
                    .map(|e| {
                        let meta = e.metadata();
                        (e.file_name(), meta.size.unwrap_or(0), meta.is_dir())
                    })
                    .collect();
                names.sort_by(|a, b| a.0.cmp(&b.0));
                for (name, size, is_dir) in names {
                    let kind = if is_dir { 'd' } else { '-' };
                    writeln!(out, "{kind} {size:>10} {name}")?;
                }
            }
            "lls" => {
                let target = args
                    .first()
                    .map(|p| self.resolve_local(p))
                    .unwrap_or_else(|| self.local_cwd.clone());
                let mut entries: Vec<String> = Vec::new();
                for entry in fs::read_dir(&target)? {
                    let entry = entry?;
                    entries.push(entry.file_name().to_string_lossy().into_owned());
                }
                entries.sort();
                for name in entries {
                    writeln!(out, "{name}")?;
                }
            }
            "mkdir" => {
                let target = args
                    .first()
                    .ok_or_else(|| SshToolError::Usage("mkdir requires a path".into()))?;
                let resolved = self.resolve_remote(target);
                self.sftp
                    .create_dir(&resolved)
                    .await
                    .map_err(|e| SshToolError::Sftp(format!("mkdir {target}: {e}")))?;
            }
            "rmdir" => {
                let target = args
                    .first()
                    .ok_or_else(|| SshToolError::Usage("rmdir requires a path".into()))?;
                let resolved = self.resolve_remote(target);
                self.sftp
                    .remove_dir(&resolved)
                    .await
                    .map_err(|e| SshToolError::Sftp(format!("rmdir {target}: {e}")))?;
            }
            "rm" => {
                let target = args
                    .first()
                    .ok_or_else(|| SshToolError::Usage("rm requires a path".into()))?;
                let resolved = self.resolve_remote(target);
                self.sftp
                    .remove_file(&resolved)
                    .await
                    .map_err(|e| SshToolError::Sftp(format!("rm {target}: {e}")))?;
            }
            "rename" => {
                if args.len() < 2 {
                    return Err(SshToolError::Usage("rename requires <old> <new>".into()));
                }
                let old = self.resolve_remote(&args[0]);
                let new = self.resolve_remote(&args[1]);
                self.sftp
                    .rename(&old, &new)
                    .await
                    .map_err(|e| SshToolError::Sftp(format!("rename: {e}")))?;
            }
            "stat" => {
                let target = args
                    .first()
                    .ok_or_else(|| SshToolError::Usage("stat requires a path".into()))?;
                let resolved = self.resolve_remote(target);
                let meta = self
                    .sftp
                    .metadata(&resolved)
                    .await
                    .map_err(|e| SshToolError::Sftp(format!("stat {target}: {e}")))?;
                writeln!(
                    out,
                    "path={} size={} perms={:o} mtime={}",
                    resolved,
                    meta.size.unwrap_or(0),
                    meta.permissions.unwrap_or(0),
                    meta.mtime.unwrap_or(0)
                )?;
            }
            "chmod" => {
                if args.len() < 2 {
                    return Err(SshToolError::Usage("chmod requires <octal> <path>".into()));
                }
                let mode = u32::from_str_radix(&args[0], 8)
                    .map_err(|_| SshToolError::Usage(format!("invalid octal mode: {}", args[0])))?;
                let resolved = self.resolve_remote(&args[1]);
                let attrs = FileAttributes {
                    permissions: Some(mode),
                    ..Default::default()
                };
                self.sftp
                    .set_metadata(&resolved, attrs)
                    .await
                    .map_err(|e| SshToolError::Sftp(format!("chmod: {e}")))?;
            }
            "get" => {
                let remote_arg = args
                    .first()
                    .ok_or_else(|| SshToolError::Usage("get requires <remote> [local]".into()))?;
                let remote = self.resolve_remote(remote_arg);
                let local = if let Some(l) = args.get(1) {
                    self.resolve_local(l)
                } else {
                    let base = Path::new(remote_arg)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("download");
                    self.local_cwd.join(base)
                };
                let bytes = download_file_streaming(self.sftp, &remote, &local).await?;
                writeln!(out, "Fetched {remote} -> {} ({bytes} bytes)", local.display())?;
            }
            "put" => {
                let local_arg = args
                    .first()
                    .ok_or_else(|| SshToolError::Usage("put requires <local> [remote]".into()))?;
                let local = self.resolve_local(local_arg);
                let remote = if let Some(r) = args.get(1) {
                    self.resolve_remote(r)
                } else {
                    let base = local
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("upload");
                    self.resolve_remote(base)
                };
                let bytes = upload_file_streaming(self.sftp, &local, &remote).await?;
                writeln!(out, "Uploaded {} -> {remote} ({bytes} bytes)", local.display())?;
            }
            _ => {
                return Err(SshToolError::Usage(format!("unknown sftp command: {cmd}")));
            }
        }
        Ok(true)
    }

    /// Run a batch script from a reader; stops on first error unless prefixed with `-`.
    pub async fn run_batch<R: BufRead, W: Write>(
        &mut self,
        reader: R,
        out: &mut W,
    ) -> Result<(), SshToolError> {
        for line_res in reader.lines() {
            let line = line_res?;
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let (ignore_err, actual) = if let Some(rest) = trimmed.strip_prefix('-') {
                (true, rest.trim())
            } else {
                (false, trimmed)
            };
            match self.exec_line(actual, out).await {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) if ignore_err => {
                    let _ = writeln!(out, "ignored error: {e}");
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

/// Stream a remote SFTP file to a local file in fixed 64 KiB chunks.
pub async fn download_file_streaming(
    sftp: &SftpSession,
    remote_path: &str,
    local_path: &Path,
) -> Result<u64, SshToolError> {
    let mut remote_file = sftp
        .open(remote_path)
        .await
        .map_err(|e| SshToolError::Sftp(format!("open remote {remote_path}: {e}")))?;
    let mut local_file = File::create(local_path)?;
    let mut buf = vec![0u8; TRANSFER_CHUNK_SIZE];
    let mut total = 0u64;
    loop {
        let n = remote_file
            .read(&mut buf)
            .await
            .map_err(|e| SshToolError::Sftp(format!("read remote {remote_path}: {e}")))?;
        if n == 0 {
            break;
        }
        local_file.write_all(&buf[..n])?;
        total += n as u64;
    }
    local_file.flush()?;
    Ok(total)
}

/// Stream a local file to a remote SFTP file in fixed 64 KiB chunks.
pub async fn upload_file_streaming(
    sftp: &SftpSession,
    local_path: &Path,
    remote_path: &str,
) -> Result<u64, SshToolError> {
    let mut local_file = File::open(local_path)?;
    let mut remote_file = sftp
        .open_with_flags(
            remote_path,
            OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
        )
        .await
        .map_err(|e| SshToolError::Sftp(format!("create remote {remote_path}: {e}")))?;
    let mut buf = vec![0u8; TRANSFER_CHUNK_SIZE];
    let mut total = 0u64;
    loop {
        let n = local_file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        remote_file
            .write_all(&buf[..n])
            .await
            .map_err(|e| SshToolError::Sftp(format!("write remote {remote_path}: {e}")))?;
        total += n as u64;
    }
    remote_file
        .flush()
        .await
        .map_err(|e| SshToolError::Sftp(format!("flush remote {remote_path}: {e}")))?;
    Ok(total)
}

fn split_shell_words(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '\\' if !in_single => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            }
            c if c.is_whitespace() && !in_single && !in_double => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Top-level `sftp` CLI execution.
pub async fn run_sftp_cli(args: SftpArgs) -> Result<(), SshToolError> {
    let conn = connect_sftp(&args.config).await?;
    let res = {
        let mut runner =
            SftpRunner::new(&conn.sftp, args.initial_remote_path.as_deref()).await?;
        let mut stdout = io::stdout();

        if let Some(batch_path) = &args.batch_file {
            let file = File::open(batch_path)?;
            let reader = io::BufReader::new(file);
            runner.run_batch(reader, &mut stdout).await
        } else {
            let stdin = io::stdin();
            let mut reader = stdin.lock();
            loop {
                let _ = write!(stdout, "sftp> ");
                let _ = stdout.flush();
                let mut line = String::new();
                let n = reader.read_line(&mut line)?;
                if n == 0 {
                    break;
                }
                match runner.exec_line(&line, &mut stdout).await {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(e) => {
                        let _ = writeln!(io::stderr(), "sftp: {e}");
                    }
                }
            }
            Ok(())
        }
    };
    conn.close().await;
    res
}
