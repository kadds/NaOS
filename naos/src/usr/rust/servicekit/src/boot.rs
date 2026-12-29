//! Early-boot adapters shared by services.
//!
//! Daemon code asks for kernel-published boot modules and asks the platform to
//! start an ordinary child. NaOS implements those operations with its
//! MemoryObject/process ABI; Linux reports that an external host runner owns
//! those concerns.

#[cfg(target_os = "linux")]
use alloc::vec::Vec;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BootError {
    Unavailable,
    Invalid,
    Io,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpawnError {
    Unavailable,
    Invalid,
    Io,
    Status(naos_sys::Status),
}

#[cfg(any(test, target_os = "naos"))]
pub(crate) fn start_outcome_is_definitive_rejection(
    execution: u32,
    reason: u32,
    protocol_error: i64,
) -> bool {
    execution == 0 && reason == 0 && protocol_error != 0
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct BootstrapMessage {
    struct_size: u32,
    flags: u32,
    version: u32,
    resource_count: u32,
    root_directory: u32,
    current_directory: u32,
    service_directory: u32,
    stdin_stream: u32,
    stdout_stream: u32,
    stderr_stream: u32,
    argc: u64,
    envc: u64,
    reserved0: u64,
    reserved1: u64,
}

const _: () = assert!(core::mem::size_of::<BootstrapMessage>() == 72);

fn early_service_bootstrap_message() -> BootstrapMessage {
    BootstrapMessage {
        struct_size: core::mem::size_of::<BootstrapMessage>() as u32,
        flags: naos_sys::BOOTSTRAP_FLAG_EARLY_SERVICE,
        version: 5,
        resource_count: 4,
        root_directory: naos_sys::BOOTSTRAP_RESOURCE_NONE,
        current_directory: naos_sys::BOOTSTRAP_RESOURCE_NONE,
        service_directory: 0,
        stdin_stream: 1,
        stdout_stream: 2,
        stderr_stream: 3,
        argc: 1,
        envc: 0,
        reserved0: 0,
        reserved1: 0,
    }
}

#[cfg(target_os = "linux")]
pub fn read_module(_context: &crate::Context, _uri: &str) -> Result<Vec<u8>, BootError> {
    Err(BootError::Unavailable)
}

#[cfg(target_os = "linux")]
pub fn open_module(
    _context: &crate::Context,
    _uri: &str,
) -> Result<crate::memory::MemoryObject, BootError> {
    Err(BootError::Unavailable)
}

#[cfg(target_os = "linux")]
pub fn open_executable_module(
    _context: &crate::Context,
    _uri: &str,
) -> Result<crate::memory::MemoryObject, BootError> {
    Err(BootError::Unavailable)
}

#[cfg(target_os = "naos")]
mod naos_boot {
    use super::{BootError, BootstrapMessage, SpawnError, early_service_bootstrap_message};
    use crate::naos::Channel;
    use crate::{Context, memory};
    use alloc::vec::Vec;
    use core::ffi::CStr;
    use core::mem::size_of;
    use naos_idl::{OwnedHandle, ResourceTransferBuilder};
    use naos_sys as sys;

    const BOOT_MODULE_MAX_BYTES: usize = 64 << 20;
    const BOOT_MODULE_COPY_CHUNK_BYTES: usize = 1 << 20;

    /// Open a kernel-published boot module without copying its bytes.
    ///
    /// The caller owns the returned capability and may map bounded windows as
    /// it consumes the module.  This is the path for large data-plane modules
    /// such as the prepared root image; executable boot modules still use
    /// `read_module` because their child loader needs an owned byte slice.
    pub fn open_module(context: &Context, uri: &str) -> Result<memory::MemoryObject, BootError> {
        let module = match crate::naos::resolve_resource(context.service_directory_handle(), uri) {
            Ok(module) => module,
            Err(error) => {
                log::warn!("boot module resolve failed uri={uri} error={error:?}");
                return Err(BootError::Unavailable);
            }
        };
        let object = memory::MemoryObject::from_owned(module);
        let size = object.size().ok_or(BootError::Invalid)?;
        if size == 0 || size > BOOT_MODULE_MAX_BYTES as u64 {
            return Err(BootError::Invalid);
        }
        Ok(object)
    }

    /// Open an executable boot module with the one-use transfer right needed
    /// by process_spawn. The returned handle is not duplicable and should be
    /// moved directly into the process creation syscall.
    pub fn open_executable_module(
        context: &Context,
        uri: &str,
    ) -> Result<memory::MemoryObject, BootError> {
        let module = crate::naos::resolve_resource_for_process_spawn(
            context.service_directory_handle(),
            uri,
        )
        .map_err(|_| BootError::Unavailable)?;
        let object = memory::MemoryObject::from_owned(module);
        let size = object.size().ok_or(BootError::Invalid)?;
        if size == 0 || size > BOOT_MODULE_MAX_BYTES as u64 {
            return Err(BootError::Invalid);
        }
        Ok(object)
    }

    /// Read a kernel-published boot module through ServiceDirectory.  The
    /// module is deliberately obtained as a normal MemoryObject resource so
    /// the manager, rather than kernel bootstrap code, controls when the
    /// child process is created and started.
    pub fn read_module(context: &Context, uri: &str) -> Result<Vec<u8>, BootError> {
        read_memory_resource(context, uri)
    }

    fn read_memory_resource(context: &Context, uri: &str) -> Result<Vec<u8>, BootError> {
        let module = open_module(context, uri)?;
        let best = usize::try_from(module.size().ok_or(BootError::Invalid)?)
            .map_err(|_| BootError::Invalid)?;
        // Boot modules are external MemoryObjects. Their non-page-backed view
        // is faulted through a temporary shadow page, so mapping the complete
        // image while copying it into the owning Vec doubles the module's
        // resident footprint. Keep only a bounded source window faulted at a
        // time; the destination remains one owned copy for ramdiskd/process
        // startup, while each source window is unmapped before the next one.
        let mut image = Vec::with_capacity(best);
        let mut offset = 0usize;
        while offset < best {
            let length = core::cmp::min(BOOT_MODULE_COPY_CHUNK_BYTES, best - offset);
            let mapping = crate::memory::map_read_at(module.as_handle(), offset as u64, length)
                .map_err(|_| BootError::Io)?;
            image.extend_from_slice(mapping.as_slice());
            offset += length;
        }
        Ok(image)
    }

    fn duplicate(handle: sys::Handle) -> Result<sys::Handle, SpawnError> {
        let mut duplicate = sys::HANDLE_INVALID;
        let status = unsafe { sys::_na_handle_duplicate(handle, 0, &mut duplicate) };
        if status != sys::STATUS_OK || duplicate == sys::HANDLE_INVALID {
            return Err(SpawnError::Status(status));
        }
        Ok(duplicate)
    }

    /// A process image loaded with deferred start and an open bootstrap
    /// channel. The owner may grant the child narrowly scoped capabilities
    /// before `start` queues the standard ServiceDirectory + stdio contract.
    /// Releasing its final Process capability before start asks the kernel to
    /// abort the deferred child, so failed setup does not leave an unstarted
    /// process behind.
    #[must_use = "start the prepared process or drop it to abort before start"]
    pub struct PreparedEarlyService {
        pid: u64,
        process: OwnedHandle,
        parent: Channel,
    }

    /// Prepare a rooted child with one cloned terminal binding shared by
    /// stdin, stdout and stderr. The caller can set the child's process
    /// group and assign the foreground terminal before submitting start.
    pub fn prepare_session_process(
        executable: OwnedHandle,
        path: &CStr,
        argv: &[&CStr],
        env: &[&CStr],
        root_and_cwd: [OwnedHandle; 2],
        service_directory: OwnedHandle,
        terminal: OwnedHandle,
    ) -> Result<(u64, OwnedHandle), SpawnError> {
        prepare_session_process_flags(
            executable,
            path,
            argv,
            env,
            root_and_cwd,
            service_directory,
            terminal,
            0,
        )
    }

    /// Prepare an unmanaged interactive session process. The caller must hold
    /// managed process-spawn authority; the child runs as an ordinary process
    /// so its shell can fork/exec commands.
    #[cfg(target_os = "naos")]
    pub fn prepare_unmanaged_session_process(
        executable: OwnedHandle,
        path: &CStr,
        argv: &[&CStr],
        env: &[&CStr],
        root_and_cwd: [OwnedHandle; 2],
        service_directory: OwnedHandle,
        terminal: OwnedHandle,
    ) -> Result<(u64, OwnedHandle), SpawnError> {
        prepare_session_process_flags(
            executable,
            path,
            argv,
            env,
            root_and_cwd,
            service_directory,
            terminal,
            sys::PROCESS_SPAWN_UNMANAGED,
        )
    }

    /// Prepare an unmanaged session process with distinct stdin, stdout, and
    /// stderr capabilities (for example separate pipes for non-interactive
    /// `exec`, or duplicated PTY slave handles for an interactive shell).
    #[cfg(target_os = "naos")]
    pub fn prepare_unmanaged_session_process_with_stdio(
        executable: OwnedHandle,
        path: &CStr,
        argv: &[&CStr],
        env: &[&CStr],
        root_and_cwd: [OwnedHandle; 2],
        service_directory: OwnedHandle,
        stdio: [OwnedHandle; 3],
    ) -> Result<(u64, OwnedHandle), SpawnError> {
        let [root, cwd] = root_and_cwd;
        let [stdin, stdout, stderr] = stdio;
        let PreparedEarlyService {
            pid,
            process,
            parent,
        } = prepare_process_image_with_flags(
            executable,
            path,
            argv,
            env,
            sys::PROCESS_SPAWN_UNMANAGED,
        )?;
        let message = BootstrapMessage {
            struct_size: size_of::<BootstrapMessage>() as u32,
            flags: 0,
            version: 5,
            resource_count: 6,
            root_directory: 0,
            current_directory: 1,
            service_directory: 2,
            stdin_stream: 3,
            stdout_stream: 4,
            stderr_stream: 5,
            argc: argv.len() as u64,
            envc: env.len() as u64,
            reserved0: 0,
            reserved1: 0,
        };
        send_bootstrap(
            &parent,
            &message,
            [root, cwd, service_directory, stdin, stdout, stderr],
        )?;
        Ok((pid, process))
    }

    fn prepare_session_process_flags(
        executable: OwnedHandle,
        path: &CStr,
        argv: &[&CStr],
        env: &[&CStr],
        root_and_cwd: [OwnedHandle; 2],
        service_directory: OwnedHandle,
        terminal: OwnedHandle,
        extra_flags: u32,
    ) -> Result<(u64, OwnedHandle), SpawnError> {
        let [root, cwd] = root_and_cwd;
        let PreparedEarlyService {
            pid,
            process,
            parent,
        } = prepare_process_image_with_flags(executable, path, argv, env, extra_flags)?;
        let message = BootstrapMessage {
            struct_size: size_of::<BootstrapMessage>() as u32,
            flags: 0,
            version: 5,
            resource_count: 4,
            root_directory: 0,
            current_directory: 1,
            service_directory: 2,
            stdin_stream: 3,
            stdout_stream: 3,
            stderr_stream: 3,
            argc: argv.len() as u64,
            envc: env.len() as u64,
            reserved0: 0,
            reserved1: 0,
        };
        send_bootstrap(&parent, &message, [root, cwd, service_directory, terminal])?;
        Ok((pid, process))
    }

    /// Queue the mounted-root bootstrap for the deferred supervisor. The
    /// caller commits its profiles before starting this Process capability.
    pub fn prepare_init(
        context: &Context,
        executable: memory::MemoryObject,
        root: OwnedHandle,
        cwd: OwnedHandle,
        service_directory: OwnedHandle,
    ) -> Result<(u64, OwnedHandle), SpawnError> {
        let path = c"/bin/sys/initd";
        let PreparedEarlyService {
            pid,
            process,
            parent,
        } = prepare_process_image(executable.into_handle(), path, &[path], &[])?;
        let stdin = unsafe { OwnedHandle::from_raw(duplicate(context.stdin_stream())?) };
        let stdout = unsafe { OwnedHandle::from_raw(duplicate(context.stdout_stream())?) };
        let stderr = unsafe { OwnedHandle::from_raw(duplicate(context.stderr_stream())?) };
        let message = BootstrapMessage {
            struct_size: size_of::<BootstrapMessage>() as u32,
            flags: 0,
            version: 5,
            resource_count: 6,
            root_directory: 0,
            current_directory: 1,
            service_directory: 2,
            stdin_stream: 3,
            stdout_stream: 4,
            stderr_stream: 5,
            argc: 1,
            envc: 0,
            reserved0: 0,
            reserved1: 0,
        };
        send_bootstrap(
            &parent,
            &message,
            [root, cwd, service_directory, stdin, stdout, stderr],
        )?;
        Ok((pid, process))
    }

    fn send_bootstrap<const N: usize>(
        channel: &Channel,
        message: &BootstrapMessage,
        handles: [OwnedHandle; N],
    ) -> Result<(), SpawnError> {
        let mut resources = ResourceTransferBuilder::new();
        for handle in handles {
            resources
                .push_move(handle)
                .map_err(|_| SpawnError::Status(sys::STATUS_RESOURCE_EXHAUSTED))?;
        }
        let message_bytes = unsafe {
            core::slice::from_raw_parts(
                (message as *const BootstrapMessage).cast::<u8>(),
                size_of::<BootstrapMessage>(),
            )
        };
        channel
            .send(message_bytes, resources)
            .map_err(SpawnError::Status)
    }

    impl PreparedEarlyService {
        /// Duplicate the process capability for a protocol operation that
        /// must target this child before it starts, such as PciFunction grant.
        pub fn process_capability(&self) -> Result<OwnedHandle, SpawnError> {
            self.process.duplicate(0).map_err(SpawnError::Status)
        }

        fn queue_bootstrap(
            self,
            context: &Context,
            service_directory: OwnedHandle,
        ) -> Result<(u64, OwnedHandle), SpawnError> {
            let Self {
                pid,
                process,
                parent,
            } = self;
            let stdin = unsafe { OwnedHandle::from_raw(duplicate(context.stdin_stream())?) };
            let stdout = unsafe { OwnedHandle::from_raw(duplicate(context.stdout_stream())?) };
            let stderr = unsafe { OwnedHandle::from_raw(duplicate(context.stderr_stream())?) };
            send_bootstrap(
                &parent,
                &early_service_bootstrap_message(),
                [service_directory, stdin, stdout, stderr],
            )?;
            Ok((pid, process))
        }

        /// Queue bootstrap resources and await the kernel's Process.start
        /// result without blocking the Tokio executor. A caller can retain a
        /// duplicate Process capability beforehand to observe the child's
        /// eventual exit independently.
        pub async fn start_confirmed(
            self,
            context: &Context,
            service_directory: OwnedHandle,
            deadline: tokio::time::Instant,
        ) -> Result<u64, SpawnError> {
            if tokio::time::Instant::now() >= deadline {
                return Err(SpawnError::Status(sys::STATUS_WAIT_TIMED_OUT));
            }
            let (pid, process) = self.queue_bootstrap(context, service_directory)?;
            let endpoint = crate::managed_boot::endpoint(process);
            crate::managed_boot::start(&endpoint, deadline)
                .await
                .map_err(|error| match error {
                    naos_idl::CallError::Status(status) => SpawnError::Status(status),
                    _ => SpawnError::Io,
                })?;
            Ok(pid)
        }
    }

    /// Prepare a deferred child without sending bootstrap or starting it.
    /// This creates the insertion point for process-scoped grants.
    pub async fn prepare_early_service(
        executable_bytes: &[u8],
        path: &str,
    ) -> Result<PreparedEarlyService, SpawnError> {
        if executable_bytes.is_empty() {
            return Err(SpawnError::Invalid);
        }
        let executable = memory::create_and_fill_read_only_async(executable_bytes)
            .await
            .map_err(|_| SpawnError::Io)?;
        prepare_early_service_image(executable, path)
    }

    fn prepare_early_service_image(
        executable: OwnedHandle,
        path: &str,
    ) -> Result<PreparedEarlyService, SpawnError> {
        let path = std::ffi::CString::new(path).map_err(|_| SpawnError::Invalid)?;
        prepare_process_image(executable, &path, &[&path], &[])
    }

    fn prepare_process_image(
        executable: OwnedHandle,
        path: &CStr,
        argv: &[&CStr],
        env: &[&CStr],
    ) -> Result<PreparedEarlyService, SpawnError> {
        prepare_process_image_with_flags(executable, path, argv, env, 0)
    }

    fn prepare_process_image_with_flags(
        executable: OwnedHandle,
        path: &CStr,
        argv: &[&CStr],
        env: &[&CStr],
        extra_flags: u32,
    ) -> Result<PreparedEarlyService, SpawnError> {
        if path.is_empty() || argv.is_empty() {
            return Err(SpawnError::Invalid);
        }
        let options = sys::ChannelOptions {
            struct_size: size_of::<sys::ChannelOptions>() as u32,
            max_messages: 16,
            max_bytes: 65536,
            max_resources: 64,
            ..sys::ChannelOptions::default()
        };
        let (parent, child) = Channel::create(Some(&options)).map_err(|status| {
            log::error!("process bootstrap channel creation failed status={status}");
            SpawnError::Status(status)
        })?;
        let argv: Vec<_> = argv
            .iter()
            .map(|value| value.as_ptr())
            .chain(core::iter::once(core::ptr::null()))
            .collect();
        let envp: Vec<_> = env
            .iter()
            .map(|value| value.as_ptr())
            .chain(core::iter::once(core::ptr::null()))
            .collect();
        let mut process = sys::HANDLE_INVALID;
        let mut pid = 0;
        let mut frame = sys::ProcessSpawnFrame {
            struct_size: size_of::<sys::ProcessSpawnFrame>() as u32,
            flags: sys::PROCESS_SPAWN_DEFERRED_START | extra_flags,
            executable: executable.get(),
            bootstrap_endpoint: child.get(),
            path: path.as_ptr() as u64,
            argv: argv.as_ptr() as u64,
            envp: envp.as_ptr() as u64,
            process: (&mut process as *mut sys::Handle) as u64,
            pid: (&mut pid as *mut u64) as u64,
            ..sys::ProcessSpawnFrame::default()
        };
        let status = unsafe { sys::_na_process_spawn(&mut frame) };
        if status != sys::STATUS_OK {
            log::error!("process_spawn syscall rejected status={status}");
            return Err(SpawnError::Status(status));
        }
        let process = unsafe { OwnedHandle::from_raw(process) };
        // process_spawn moves the executable and bootstrap-end handles into
        // the child. Their Rust wrappers now contain stale numeric handles.
        let _ = executable.into_raw();
        let _ = child.into_owned().into_raw();
        Ok(PreparedEarlyService {
            pid,
            process,
            parent,
        })
    }
}

#[cfg(target_os = "naos")]
pub use naos_boot::{
    PreparedEarlyService, open_executable_module, open_module, prepare_early_service, prepare_init,
    prepare_session_process, prepare_unmanaged_session_process,
    prepare_unmanaged_session_process_with_stdio, read_module,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn early_service_bootstrap_keeps_service_directory_and_stdio_contract() {
        let message = early_service_bootstrap_message();

        assert_eq!(message.version, 5);
        assert_eq!(message.flags, naos_sys::BOOTSTRAP_FLAG_EARLY_SERVICE);
        assert_eq!(message.resource_count, 4);
        assert_eq!(message.root_directory, naos_sys::BOOTSTRAP_RESOURCE_NONE);
        assert_eq!(message.current_directory, naos_sys::BOOTSTRAP_RESOURCE_NONE);
        assert_eq!(message.service_directory, 0);
        assert_eq!(message.stdin_stream, 1);
        assert_eq!(message.stdout_stream, 2);
        assert_eq!(message.stderr_stream, 3);
        assert_eq!(message.argc, 1);
        assert_eq!(message.envc, 0);
    }

    #[test]
    fn process_start_retries_only_outcomes_that_are_not_definitive_rejections() {
        assert!(start_outcome_is_definitive_rejection(0, 0, 16));
        assert!(!start_outcome_is_definitive_rejection(1, 10, 16));
        assert!(!start_outcome_is_definitive_rejection(0, 1, 16));
        assert!(!start_outcome_is_definitive_rejection(0, 0, 0));
    }
}
