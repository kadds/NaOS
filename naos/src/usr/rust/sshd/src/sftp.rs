//! SFTP subsystem server backed by `std::fs` (which routes to `vfsd` on NaOS).

use std::collections::HashMap;
use std::fs::{self, File as StdFile, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};

use russh_sftp::protocol::{
    Attrs, Data, File, FileAttributes, Handle, Name, OpenFlags, SftpHandle, SftpString, Status,
    StatusCode, Version,
};

const MAX_READ_LEN: usize = 64 * 1024;
const MAX_OPEN_HANDLES: usize = 256;

enum OpenHandle {
    File {
        file: StdFile,
        path: PathBuf,
    },
    Dir {
        entries: Vec<File>,
        offset: usize,
    },
}

pub struct SftpHandler {
    home_dir: PathBuf,
    restrict_to_home: bool,
    version: Option<u32>,
    next_handle: u64,
    handles: HashMap<String, OpenHandle>,
}

impl SftpHandler {
    pub fn new(home_dir: PathBuf, restrict_to_home: bool) -> Self {
        Self {
            home_dir: normalize_path(&home_dir),
            restrict_to_home,
            version: None,
            next_handle: 1,
            handles: HashMap::new(),
        }
    }

    fn alloc_handle(&mut self, entry: OpenHandle) -> Result<SftpHandle, StatusCode> {
        if self.handles.len() >= MAX_OPEN_HANDLES {
            return Err(StatusCode::Failure);
        }
        let id = self.next_handle;
        self.next_handle = self.next_handle.wrapping_add(1);
        let key = format!("h{id}");
        self.handles.insert(key.clone(), entry);
        Ok(SftpHandle::from(key))
    }

    fn resolve_path(&self, raw: &str) -> Result<PathBuf, StatusCode> {
        let path = if raw.is_empty() || raw == "." {
            self.home_dir.clone()
        } else if raw.starts_with('/') {
            PathBuf::from(raw)
        } else {
            self.home_dir.join(raw)
        };
        let normalized = normalize_path(&path);
        if self.restrict_to_home && !normalized.starts_with(&self.home_dir) {
            return Err(StatusCode::PermissionDenied);
        }
        Ok(normalized)
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(c) => out.push(c),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        out
    }
}

fn sftp_str_to_string(s: &SftpString) -> Result<String, StatusCode> {
    Ok(s.as_str().to_owned())
}

fn sftp_handle_key(h: &SftpHandle) -> String {
    String::from_utf8_lossy(h.as_bytes()).into_owned()
}

fn map_io_err(err: io::Error) -> StatusCode {
    match err.kind() {
        io::ErrorKind::NotFound => StatusCode::NoSuchFile,
        io::ErrorKind::PermissionDenied => StatusCode::PermissionDenied,
        io::ErrorKind::Unsupported => StatusCode::OpUnsupported,
        _ => StatusCode::Failure,
    }
}

fn ok_status(id: u32) -> Status {
    Status {
        id,
        status_code: StatusCode::Ok,
        error_message: "Ok".to_string(),
        language_tag: "en-US".to_string(),
    }
}

fn metadata_to_attrs(meta: &fs::Metadata) -> FileAttributes {
    #[cfg(unix)]
    {
        FileAttributes::from(meta)
    }
    #[cfg(not(unix))]
    {
        let mut attrs = FileAttributes::from(meta);
        let mode = if meta.is_dir() {
            0o040755
        } else if meta.is_symlink() {
            0o120777
        } else {
            0o100644
        };
        attrs.permissions = Some(mode);
        attrs
    }
}

impl russh_sftp::server::Handler for SftpHandler {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn init(
        &mut self,
        version: u32,
        _extensions: HashMap<String, String>,
    ) -> Result<Version, Self::Error> {
        if self.version.is_some() {
            return Err(StatusCode::ConnectionLost);
        }
        self.version = Some(version);
        Ok(Version::new())
    }

    async fn open(
        &mut self,
        id: u32,
        filename: SftpString,
        pflags: OpenFlags,
        _attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        let raw = sftp_str_to_string(&filename)?;
        let path = self.resolve_path(&raw)?;

        let mut opts = OpenOptions::new();
        opts.read(pflags.contains(OpenFlags::READ));
        opts.write(pflags.contains(OpenFlags::WRITE));
        opts.append(pflags.contains(OpenFlags::APPEND));
        opts.truncate(pflags.contains(OpenFlags::TRUNCATE));
        if pflags.contains(OpenFlags::CREATE) {
            if pflags.contains(OpenFlags::EXCLUDE) {
                opts.create_new(true);
            } else {
                opts.create(true);
            }
        }
        if !pflags.contains(OpenFlags::READ) && !pflags.contains(OpenFlags::WRITE) {
            opts.read(true);
        }

        let file = opts.open(&path).map_err(map_io_err)?;
        let handle = self.alloc_handle(OpenHandle::File { file, path })?;
        Ok(Handle { id, handle })
    }

    async fn close(&mut self, id: u32, handle: SftpHandle) -> Result<Status, Self::Error> {
        let key = sftp_handle_key(&handle);
        self.handles.remove(&key).ok_or(StatusCode::Failure)?;
        Ok(ok_status(id))
    }

    async fn read(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        let key = sftp_handle_key(&handle);
        let Some(OpenHandle::File { file, .. }) = self.handles.get_mut(&key) else {
            return Err(StatusCode::Failure);
        };
        file.seek(SeekFrom::Start(offset)).map_err(map_io_err)?;
        let want = (len as usize).min(MAX_READ_LEN);
        let mut buf = vec![0u8; want];
        let n = file.read(&mut buf).map_err(map_io_err)?;
        if n == 0 {
            return Err(StatusCode::Eof);
        }
        buf.truncate(n);
        Ok(Data { id, data: buf })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: SftpHandle,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<Status, Self::Error> {
        let key = sftp_handle_key(&handle);
        let Some(OpenHandle::File { file, .. }) = self.handles.get_mut(&key) else {
            return Err(StatusCode::Failure);
        };
        file.seek(SeekFrom::Start(offset)).map_err(map_io_err)?;
        file.write_all(&data).map_err(map_io_err)?;
        Ok(ok_status(id))
    }

    async fn lstat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        let raw = sftp_str_to_string(&path)?;
        let resolved = self.resolve_path(&raw)?;
        let meta = fs::symlink_metadata(&resolved).map_err(map_io_err)?;
        Ok(Attrs {
            id,
            attrs: metadata_to_attrs(&meta),
        })
    }

    async fn stat(&mut self, id: u32, path: SftpString) -> Result<Attrs, Self::Error> {
        let raw = sftp_str_to_string(&path)?;
        let resolved = self.resolve_path(&raw)?;
        let meta = fs::metadata(&resolved).map_err(map_io_err)?;
        Ok(Attrs {
            id,
            attrs: metadata_to_attrs(&meta),
        })
    }

    async fn fstat(&mut self, id: u32, handle: SftpHandle) -> Result<Attrs, Self::Error> {
        let key = sftp_handle_key(&handle);
        let Some(OpenHandle::File { file, .. }) = self.handles.get(&key) else {
            return Err(StatusCode::Failure);
        };
        let meta = file.metadata().map_err(map_io_err)?;
        Ok(Attrs {
            id,
            attrs: metadata_to_attrs(&meta),
        })
    }

    async fn setstat(
        &mut self,
        id: u32,
        path: SftpString,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        let raw = sftp_str_to_string(&path)?;
        let resolved = self.resolve_path(&raw)?;
        if let Some(size) = attrs.size {
            let file = OpenOptions::new()
                .write(true)
                .open(&resolved)
                .map_err(map_io_err)?;
            file.set_len(size).map_err(map_io_err)?;
        }
        #[cfg(unix)]
        if let Some(perms) = attrs.permissions {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&resolved, fs::Permissions::from_mode(perms));
        }
        Ok(ok_status(id))
    }

    async fn fsetstat(
        &mut self,
        id: u32,
        handle: SftpHandle,
        attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        let key = sftp_handle_key(&handle);
        let Some(OpenHandle::File { file, path }) = self.handles.get(&key) else {
            return Err(StatusCode::Failure);
        };
        if let Some(size) = attrs.size {
            file.set_len(size).map_err(map_io_err)?;
        }
        #[cfg(unix)]
        if let Some(perms) = attrs.permissions {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(perms));
        }
        let _ = path;
        Ok(ok_status(id))
    }

    async fn opendir(&mut self, id: u32, path: SftpString) -> Result<Handle, Self::Error> {
        let raw = sftp_str_to_string(&path)?;
        let resolved = self.resolve_path(&raw)?;
        let read_dir = fs::read_dir(&resolved).map_err(map_io_err)?;
        let mut entries = Vec::new();
        for item in read_dir {
            let Ok(entry) = item else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            let attrs = entry
                .metadata()
                .map(|m| metadata_to_attrs(&m))
                .unwrap_or_else(|_| FileAttributes::empty());
            entries.push(File::new(name, attrs));
        }
        let handle = self.alloc_handle(OpenHandle::Dir { entries, offset: 0 })?;
        Ok(Handle { id, handle })
    }

    async fn readdir(&mut self, id: u32, handle: SftpHandle) -> Result<Name, Self::Error> {
        let key = sftp_handle_key(&handle);
        let Some(OpenHandle::Dir { entries, offset }) = self.handles.get_mut(&key) else {
            return Err(StatusCode::Failure);
        };
        if *offset >= entries.len() {
            return Err(StatusCode::Eof);
        }
        let end = (*offset + 64).min(entries.len());
        let batch = entries[*offset..end].to_vec();
        *offset = end;
        Ok(Name { id, files: batch })
    }

    async fn remove(&mut self, id: u32, filename: SftpString) -> Result<Status, Self::Error> {
        let raw = sftp_str_to_string(&filename)?;
        let resolved = self.resolve_path(&raw)?;
        fs::remove_file(&resolved).map_err(map_io_err)?;
        Ok(ok_status(id))
    }

    async fn mkdir(
        &mut self,
        id: u32,
        path: SftpString,
        _attrs: FileAttributes,
    ) -> Result<Status, Self::Error> {
        let raw = sftp_str_to_string(&path)?;
        let resolved = self.resolve_path(&raw)?;
        fs::create_dir(&resolved).map_err(map_io_err)?;
        Ok(ok_status(id))
    }

    async fn rmdir(&mut self, id: u32, path: SftpString) -> Result<Status, Self::Error> {
        let raw = sftp_str_to_string(&path)?;
        let resolved = self.resolve_path(&raw)?;
        fs::remove_dir(&resolved).map_err(map_io_err)?;
        Ok(ok_status(id))
    }

    async fn realpath(&mut self, id: u32, path: SftpString) -> Result<Name, Self::Error> {
        let raw = sftp_str_to_string(&path)?;
        let resolved = self.resolve_path(&raw)?;
        let canonical = fs::canonicalize(&resolved).unwrap_or(resolved);
        let text = canonical.to_string_lossy().into_owned();
        Ok(Name {
            id,
            files: vec![File::dummy(text)],
        })
    }

    async fn rename(
        &mut self,
        id: u32,
        oldpath: SftpString,
        newpath: SftpString,
    ) -> Result<Status, Self::Error> {
        let old_raw = sftp_str_to_string(&oldpath)?;
        let new_raw = sftp_str_to_string(&newpath)?;
        let old_resolved = self.resolve_path(&old_raw)?;
        let new_resolved = self.resolve_path(&new_raw)?;
        fs::rename(&old_resolved, &new_resolved).map_err(map_io_err)?;
        Ok(ok_status(id))
    }

    async fn readlink(&mut self, id: u32, path: SftpString) -> Result<Name, Self::Error> {
        let raw = sftp_str_to_string(&path)?;
        let resolved = self.resolve_path(&raw)?;
        let target = fs::read_link(&resolved).map_err(map_io_err)?;
        let text = target.to_string_lossy().into_owned();
        Ok(Name {
            id,
            files: vec![File::dummy(text)],
        })
    }
}
