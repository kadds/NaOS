#![no_std]
#![cfg_attr(target_os = "naos", feature(allocator_api, thread_local))]

#[cfg(any(test, all(target_os = "naos", feature = "cli")))]
extern crate std;

#[cfg(feature = "alloc")]
extern crate alloc;

#[cfg(feature = "alloc")]
use core::cell::UnsafeCell;
#[cfg(feature = "alloc")]
use core::sync::atomic::{AtomicBool, Ordering};

#[cfg(feature = "alloc")]
mod mimalloc;

#[cfg(feature = "alloc")]
pub use mimalloc::{HeapQuota, HeapQuotaAllocator, HeapQuotaScope, HeapQuotaScopeError};

#[cfg(all(test, feature = "alloc"))]
mod mimalloc_tests;

#[cfg(feature = "alloc")]
mod thread;

#[cfg(feature = "alloc")]
mod startup;

#[cfg(feature = "alloc")]
pub use startup::{
    __naos_runtime_arg, __naos_runtime_arg_count, __naos_runtime_current_exe, __naos_runtime_env,
    __naos_runtime_env_count,
};

pub mod loader;

mod wait;

pub use wait::{BlockingWaiter, ReadyEvent, wait_for_completion, wait_ready};

#[cfg(feature = "alloc")]
pub use thread::{
    JoinHandle, ThreadError, TlsError, TlsTcbPrefix, TlsTemplate, adopt_main_tls,
    discover_static_tls, discover_static_tls_with_bias, install_initial_tcb, populate_initial_tls,
    spawn, spawn_with_stack,
};

#[cfg(all(feature = "alloc", target_os = "naos"))]
pub use thread::register_thread_exit_handler;

#[cfg(feature = "alloc")]
#[global_allocator]
#[cfg(not(test))]
static NAOS_ALLOCATOR: mimalloc::MimallocAllocator = mimalloc::MimallocAllocator::new();

#[cfg(all(feature = "alloc", not(test)))]
use core::alloc::{GlobalAlloc, Layout};
use core::mem::size_of;
use naos_sys as sys;

/// Invoke the native allocator without the compiler's `alloc` intrinsic
/// assumptions. This is intentionally a low-level unsafe hook for runtime
/// smoke tests and future allocator-aware wrappers.
#[cfg(all(feature = "alloc", not(test)))]
#[inline(never)]
pub unsafe fn try_native_alloc(layout: Layout) -> *mut u8 {
    unsafe { NAOS_ALLOCATOR.alloc(layout) }
}

#[cfg(all(feature = "alloc", not(test)))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __naos_runtime_alloc(size: usize, align: usize) -> *mut u8 {
    let Ok(layout) = Layout::from_size_align(size, align) else {
        return core::ptr::null_mut();
    };
    unsafe { NAOS_ALLOCATOR.alloc(layout) }
}

#[cfg(all(feature = "alloc", not(test)))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __naos_runtime_alloc_zeroed(size: usize, align: usize) -> *mut u8 {
    let Ok(layout) = Layout::from_size_align(size, align) else {
        return core::ptr::null_mut();
    };
    unsafe { NAOS_ALLOCATOR.alloc_zeroed(layout) }
}

#[cfg(all(feature = "alloc", not(test)))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __naos_runtime_dealloc(pointer: *mut u8, size: usize, align: usize) {
    if pointer.is_null() {
        return;
    }
    let Ok(layout) = Layout::from_size_align(size, align) else {
        return;
    };
    unsafe { NAOS_ALLOCATOR.dealloc(pointer, layout) };
}

#[cfg(all(feature = "alloc", not(test)))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __naos_runtime_realloc(
    pointer: *mut u8,
    old_size: usize,
    align: usize,
    new_size: usize,
) -> *mut u8 {
    let Ok(layout) = Layout::from_size_align(old_size, align) else {
        return core::ptr::null_mut();
    };
    unsafe { NAOS_ALLOCATOR.realloc(pointer, layout, new_size) }
}

#[cfg(all(feature = "alloc", not(test)))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __naos_runtime_abort() -> ! {
    // No locks or user callbacks are safe after a fatal runtime failure.
    unsafe { sys::_s_exit(134) }
}

#[cfg(all(feature = "alloc", not(test)))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __naos_runtime_exit(status: i64) -> ! {
    #[cfg(target_os = "naos")]
    {
        thread::run_current_thread_exit_handlers();
        loader::thread_event(sys::loader::PROCESS_EXIT, 0);
    }
    unsafe { sys::_s_exit(status) }
}

#[cfg(all(feature = "alloc", not(test)))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __naos_runtime_clock(clock_index: i32, clock: *mut sys::TimeClock) -> i32 {
    unsafe { sys::_s_clock(clock_index, clock) }
}

#[cfg(all(feature = "alloc", not(test)))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __naos_runtime_sleep(seconds: i64, nanoseconds: i64) -> i32 {
    let clock = sys::TimeClock {
        tv_sec: seconds,
        tv_nsec: nanoseconds,
    };
    unsafe { sys::_s_sleep(&clock) }
}

#[cfg(all(feature = "alloc", not(test)))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __naos_runtime_yield() -> i32 {
    unsafe { sys::_s_yield() }
}

#[cfg(all(feature = "alloc", not(test)))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __naos_runtime_current_tid() -> i64 {
    unsafe { sys::_s_current_tid() }
}

#[cfg(all(feature = "alloc", not(test)))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __naos_runtime_thread_set_name(name: *const u8, len: usize) -> i32 {
    unsafe { sys::_s_set_thread_name(name, len) }
}

#[cfg(all(feature = "alloc", target_os = "naos", not(test)))]
#[unsafe(no_mangle)]
pub extern "C" fn __naos_runtime_service_directory() -> sys::Handle {
    with_context(|_, boot| boot.service_directory.raw()).unwrap_or(sys::HANDLE_INVALID)
}

#[cfg(all(target_os = "naos", feature = "getrandom-custom", not(test)))]
fn naos_getrandom_v02(dest: &mut [u8]) -> Result<(), getrandom::Error> {
    if dest.is_empty() {
        return Ok(());
    }
    let rc = unsafe { sys::_s_getrandom(dest.as_mut_ptr(), dest.len(), 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(getrandom::Error::UNEXPECTED)
    }
}

#[cfg(all(target_os = "naos", feature = "getrandom-custom", not(test)))]
getrandom::register_custom_getrandom!(naos_getrandom_v02);

#[cfg(all(target_os = "naos", feature = "alloc", not(test)))]
#[unsafe(no_mangle)]
pub unsafe extern "Rust" fn __getrandom_v03_custom(
    dest: *mut u8,
    len: usize,
) -> Result<(), core::num::NonZeroU32> {
    if len == 0 {
        return Ok(());
    }
    let rc = unsafe { sys::_s_getrandom(dest, len, 0) };
    if rc == 0 {
        Ok(())
    } else {
        Err(core::num::NonZeroU32::new(1).unwrap())
    }
}

#[cfg(all(feature = "alloc", not(test)))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __naos_runtime_current_pid() -> i64 {
    unsafe { sys::_s_current_pid() }
}

/// Fill `buffer` using the kernel's hardware random source. This is the
/// narrow ABI used by the NaOS `std` PAL; failures stay visible to `std`,
/// which has no recoverable error path for its random source and aborts.
#[cfg(all(feature = "alloc", not(test)))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __naos_runtime_getrandom(buffer: *mut u8, length: usize) -> i32 {
    unsafe { sys::_s_getrandom(buffer, length, 0) }
}

core::arch::global_asm!(include_str!("memory.S"), options(att_syntax));

pub const MAX_ARGUMENTS: usize = 4096;
const MAX_ENVIRONMENT: usize = 4096;
const MAX_AUXV_ENTRIES: usize = 64;
const AT_NULL: usize = 0;
pub const AT_PHDR: usize = 3;
pub const AT_PHENT: usize = 4;
pub const AT_PHNUM: usize = 5;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StackError {
    NullPointer,
    TooManyArguments,
    MissingArgumentTerminator,
    TooManyEnvironmentEntries,
    MissingEnvironmentTerminator,
    TooManyAuxiliaryEntries,
    MissingAuxiliaryTerminator,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct InitialStack {
    argc: usize,
    argv: *const *const u8,
    envp: *const *const u8,
    auxv: *const usize,
    env_count: usize,
    auxv_count: usize,
}

impl InitialStack {
    /// Parse the stack image produced by the NaOS ELF loader.
    ///
    /// The kernel owns the memory behind this pointer and supplies the same
    /// System V vector shape as the existing C/C++ startup. The bounded scans
    /// keep malformed startup data from becoming an unbounded read.
    pub unsafe fn parse(stack: *const usize) -> Result<Self, StackError> {
        if stack.is_null() {
            return Err(StackError::NullPointer);
        }

        let argc = unsafe { *stack };
        if argc > MAX_ARGUMENTS {
            return Err(StackError::TooManyArguments);
        }

        let argv = unsafe { stack.add(1) } as *const *const u8;
        if unsafe { *argv.add(argc) } != core::ptr::null() {
            return Err(StackError::MissingArgumentTerminator);
        }

        let envp = unsafe { argv.add(argc + 1) };
        let mut env_count = 0;
        while env_count < MAX_ENVIRONMENT && !(unsafe { *envp.add(env_count) }).is_null() {
            env_count += 1;
        }
        if env_count == MAX_ENVIRONMENT {
            return Err(StackError::TooManyEnvironmentEntries);
        }

        let auxv = unsafe { envp.add(env_count + 1) } as *const usize;
        let mut auxv_count = 0;
        while auxv_count < MAX_AUXV_ENTRIES && unsafe { *auxv.add(auxv_count * 2) } != AT_NULL {
            auxv_count += 1;
        }
        if auxv_count == MAX_AUXV_ENTRIES {
            return Err(StackError::TooManyAuxiliaryEntries);
        }

        Ok(Self {
            argc,
            argv,
            envp,
            auxv,
            env_count,
            auxv_count,
        })
    }

    pub const fn argc(&self) -> usize {
        self.argc
    }

    pub const fn argv_count(&self) -> usize {
        self.argc
    }

    pub const fn env_count(&self) -> usize {
        self.env_count
    }

    pub fn argv_at(&self, index: usize) -> Option<*const u8> {
        if index < self.argc {
            Some(unsafe { *self.argv.add(index) })
        } else {
            None
        }
    }

    pub fn env_at(&self, index: usize) -> Option<*const u8> {
        if index < self.env_count {
            Some(unsafe { *self.envp.add(index) })
        } else {
            None
        }
    }

    pub fn auxv_value(&self, kind: usize) -> Option<usize> {
        for index in 0..self.auxv_count {
            let pair = unsafe { self.auxv.add(index * 2) };
            if unsafe { *pair } == kind {
                return Some(unsafe { *pair.add(1) });
            }
        }
        None
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RuntimeError {
    Stack(StackError),
    BootstrapStatus(sys::Status),
    InvalidBootstrap,
}

#[repr(C)]
pub struct Bootstrap {
    root_directory: BootstrapHandle,
    current_directory: BootstrapHandle,
    service_directory: BootstrapHandle,
    stdin_stream: BootstrapHandle,
    stdout_stream: BootstrapHandle,
    stderr_stream: BootstrapHandle,
    #[cfg(all(target_os = "naos", feature = "cli"))]
    inherited_fds: Option<alloc::vec::Vec<sys::ProcessFdEntry>>,
}

impl Bootstrap {
    fn from_frame(frame: sys::BootstrapFrame) -> Self {
        Self {
            root_directory: unsafe { BootstrapHandle::from_raw(frame.root_directory) },
            current_directory: unsafe { BootstrapHandle::from_raw(frame.current_directory) },
            service_directory: unsafe { BootstrapHandle::from_raw(frame.service_directory) },
            stdin_stream: unsafe { BootstrapHandle::from_raw(frame.stdin_stream) },
            stdout_stream: unsafe { BootstrapHandle::from_raw(frame.stdout_stream) },
            stderr_stream: unsafe { BootstrapHandle::from_raw(frame.stderr_stream) },
            #[cfg(all(target_os = "naos", feature = "cli"))]
            inherited_fds: None,
        }
    }

    pub fn root_directory(&self) -> &BootstrapHandle {
        &self.root_directory
    }

    pub fn current_directory(&self) -> &BootstrapHandle {
        &self.current_directory
    }

    pub fn service_directory(&self) -> &BootstrapHandle {
        &self.service_directory
    }

    pub fn stdin_stream(&self) -> &BootstrapHandle {
        &self.stdin_stream
    }

    pub fn stdout_stream(&self) -> &BootstrapHandle {
        &self.stdout_stream
    }

    pub fn stderr_stream(&self) -> &BootstrapHandle {
        &self.stderr_stream
    }

    /// Return the raw handle for POSIX fd `fd` before `init_cli()` moves the
    /// inherited table into `std`.
    pub fn inherited_fd_handle(&self, fd: u32) -> sys::Handle {
        #[cfg(feature = "cli")]
        if let Some(inherited) = &self.inherited_fds {
            if let Some(item) = inherited.iter().find(|item| item.fd == fd) {
                return item.handle;
            }
        }
        match fd {
            0 => self.stdin_stream.raw(),
            1 => self.stdout_stream.raw(),
            2 => self.stderr_stream.raw(),
            _ => sys::HANDLE_INVALID,
        }
    }

    /// MOVEs the root directory handle out of the bootstrap frame, handing
    /// single ownership to the caller (e.g. `std::os::naos::init_fs`). The
    /// stored handle becomes invalid so `Drop` never closes it twice.
    pub fn take_root_directory(&mut self) -> sys::Handle {
        let handle = core::mem::replace(&mut self.root_directory, unsafe {
            BootstrapHandle::from_raw(sys::HANDLE_INVALID)
        });
        handle.into_raw()
    }

    /// MOVEs the current directory handle out of the bootstrap frame.
    pub fn take_current_directory(&mut self) -> sys::Handle {
        let handle = core::mem::replace(&mut self.current_directory, unsafe {
            BootstrapHandle::from_raw(sys::HANDLE_INVALID)
        });
        handle.into_raw()
    }
}

/// Adopt the startup descriptor table and filesystem namespace for a CLI.
/// Call once at main entry before opening files or using standard I/O.
#[cfg(all(target_os = "naos", feature = "cli"))]
pub fn init_cli() -> std::io::Result<()> {
    with_context(|_, boot| {
        let entries: alloc::vec::Vec<_> = match &boot.inherited_fds {
            Some(inherited) => inherited
                .iter()
                .map(|item| (item.fd as i32, item.handle))
                .collect(),
            None => [
                boot.stdin_stream.raw(),
                boot.stdout_stream.raw(),
                boot.stderr_stream.raw(),
            ]
            .into_iter()
            .enumerate()
            .map(|(fd, raw)| (fd as i32, raw))
            .collect(),
        };
        std::os::naos::init_service_directory(boot.service_directory.raw())?;
        std::os::naos::init_fds(&entries)?;

        // The descriptor table owns all mapped handles after successful
        // installation, including any aliases of the original console.
        for stream in [
            &mut boot.stdin_stream,
            &mut boot.stdout_stream,
            &mut boot.stderr_stream,
        ] {
            if entries.iter().any(|&(_, raw)| raw == stream.raw()) {
                stream.0 = sys::HANDLE_INVALID;
            }
        }
        if let Some(inherited) = boot.inherited_fds.take() {
            let mut controls = alloc::collections::BTreeSet::new();
            for item in inherited {
                if item.job_control != sys::HANDLE_INVALID
                    && !entries.iter().any(|&(_, raw)| raw == item.job_control)
                    && controls.insert(item.job_control)
                {
                    unsafe {
                        sys::_na_handle_close(item.job_control);
                    }
                }
            }
        }

        let root = boot.take_root_directory();
        let cwd = boot.take_current_directory();
        if root != sys::HANDLE_INVALID && cwd != sys::HANDLE_INVALID {
            std::os::naos::init_fs(root, cwd)?;
        }
        Ok(())
    })
    .ok_or_else(|| std::io::Error::other("NaOS runtime context unavailable"))?
}

impl Drop for Bootstrap {
    fn drop(&mut self) {
        // The three console roles can be aliases in the same capability table.
        let mut streams = [
            &mut self.stdin_stream,
            &mut self.stdout_stream,
            &mut self.stderr_stream,
        ];
        for index in 1..streams.len() {
            if streams[..index]
                .iter()
                .any(|previous| previous.raw() == streams[index].raw())
            {
                streams[index].0 = sys::HANDLE_INVALID;
            }
        }
        #[cfg(all(target_os = "naos", feature = "cli"))]
        if let Some(inherited) = self.inherited_fds.take() {
            let mut seen = alloc::collections::BTreeSet::from([
                self.root_directory.raw(),
                self.current_directory.raw(),
                self.service_directory.raw(),
                self.stdin_stream.raw(),
                self.stdout_stream.raw(),
                self.stderr_stream.raw(),
                sys::HANDLE_INVALID,
            ]);
            for item in inherited {
                for raw in [item.handle, item.job_control] {
                    if seen.insert(raw) {
                        unsafe {
                            sys::_na_handle_close(raw);
                        }
                    }
                }
            }
        }
    }
}

#[repr(transparent)]
pub struct BootstrapHandle(sys::Handle);

impl BootstrapHandle {
    unsafe fn from_raw(handle: sys::Handle) -> Self {
        Self(handle)
    }

    pub const fn raw(&self) -> sys::Handle {
        self.0
    }

    pub fn into_raw(mut self) -> sys::Handle {
        core::mem::replace(&mut self.0, sys::HANDLE_INVALID)
    }
}

impl Drop for BootstrapHandle {
    fn drop(&mut self) {
        if self.0 != sys::HANDLE_INVALID {
            let _ = unsafe { sys::_na_handle_close(self.0) };
            self.0 = sys::HANDLE_INVALID;
        }
    }
}

#[cfg(feature = "alloc")]
struct RuntimeContext {
    stack: InitialStack,
    bootstrap: Bootstrap,
}

#[cfg(feature = "alloc")]
struct RuntimeContextCell {
    value: UnsafeCell<Option<RuntimeContext>>,
    borrowed: AtomicBool,
}

#[cfg(feature = "alloc")]
unsafe impl Sync for RuntimeContextCell {}

#[cfg(feature = "alloc")]
static RUNTIME_CONTEXT: RuntimeContextCell = RuntimeContextCell {
    value: UnsafeCell::new(None),
    borrowed: AtomicBool::new(false),
};

#[cfg(feature = "alloc")]
struct RuntimeContextBorrow<'a> {
    cell: &'a RuntimeContextCell,
}

#[cfg(feature = "alloc")]
impl Drop for RuntimeContextBorrow<'_> {
    fn drop(&mut self) {
        self.cell.borrowed.store(false, Ordering::Release);
    }
}

/// Run code with the bootstrap frame prepared by the NaOS process entry.
///
/// The callback is scoped so the owned bootstrap handles cannot escape the
/// runtime context or be borrowed concurrently. This is the application-side
/// equivalent of the arguments a hosted Rust `main` would normally receive.
#[cfg(feature = "alloc")]
pub fn with_context<R>(callback: impl FnOnce(&InitialStack, &mut Bootstrap) -> R) -> Option<R> {
    if RUNTIME_CONTEXT
        .borrowed
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        return None;
    }
    let borrow = RuntimeContextBorrow {
        cell: &RUNTIME_CONTEXT,
    };
    let context = unsafe { (*RUNTIME_CONTEXT.value.get()).as_mut() };
    let Some(context) = context else {
        drop(borrow);
        return None;
    };
    let result = callback(&context.stack, &mut context.bootstrap);
    drop(borrow);
    Some(result)
}

#[cfg(feature = "alloc")]
fn install_context(stack: InitialStack, bootstrap: Bootstrap) {
    unsafe { (*RUNTIME_CONTEXT.value.get()).replace(RuntimeContext { stack, bootstrap }) };
}

#[cfg(feature = "alloc")]
fn clear_context() {
    unsafe { (*RUNTIME_CONTEXT.value.get()).take() };
}

fn distinct(left: sys::Handle, right: sys::Handle) -> bool {
    left != right
}

fn validate_bootstrap(frame: &sys::BootstrapFrame) -> bool {
    if frame.struct_size < size_of::<sys::BootstrapFrame>() as u32 || frame.reserved0 != 0 {
        return false;
    }
    if frame.inherited_fd_count > frame.inherited_fd_capacity {
        return false;
    }

    // Early-service bootstrap (USERSPACE_FILESYSTEM_ADR §5.3.5): the kernel
    // reports the absent root/cwd slots as invalid handles; everything else
    // keeps the regular shape.
    let early_service = frame.flags & sys::BOOTSTRAP_FLAG_EARLY_SERVICE != 0;
    let exec_fd_snapshot = frame.flags & sys::BOOTSTRAP_FLAG_EXEC_FD_SNAPSHOT != 0;
    let known_flags = sys::BOOTSTRAP_FLAG_EARLY_SERVICE | sys::BOOTSTRAP_FLAG_EXEC_FD_SNAPSHOT;
    if frame.flags & !known_flags != 0 || (early_service && exec_fd_snapshot) {
        return false;
    }

    let directories = [
        frame.root_directory,
        frame.current_directory,
        frame.service_directory,
    ];
    if early_service {
        if frame.root_directory != sys::HANDLE_INVALID
            || frame.current_directory != sys::HANDLE_INVALID
            || frame.service_directory == sys::HANDLE_INVALID
            || !distinct(frame.service_directory, frame.stdin_stream)
            || !distinct(frame.service_directory, frame.stdout_stream)
            || !distinct(frame.service_directory, frame.stderr_stream)
        {
            return false;
        }
    } else if directories
        .iter()
        .any(|handle| *handle == sys::HANDLE_INVALID)
        || !distinct(directories[0], directories[1])
        || !distinct(directories[0], directories[2])
        || !distinct(directories[1], directories[2])
    {
        return false;
    }

    let streams = [frame.stdin_stream, frame.stdout_stream, frame.stderr_stream];
    if !exec_fd_snapshot && streams.iter().any(|handle| *handle == sys::HANDLE_INVALID) {
        return false;
    }

    true
}

#[cfg(not(test))]
fn log_bootstrap_syscall_failure(status: sys::Status) {
    const PREFIX: &[u8] = b"naos-runtime: bootstrap syscall failed status=";
    let mut message = [0u8; 64];
    message[..PREFIX.len()].copy_from_slice(PREFIX);
    let mut digits = [0u8; 10];
    let mut value = status;
    let mut count = 0;
    loop {
        digits[count] = b'0' + (value % 10) as u8;
        count += 1;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    for index in 0..count {
        message[PREFIX.len() + index] = digits[count - index - 1];
    }
    message[PREFIX.len() + count] = 0;
    unsafe { sys::_s_log(message.as_ptr()) };
}

unsafe fn bootstrap_with_flags(
    stack: *const usize,
    flags: u32,
) -> Result<(InitialStack, Bootstrap), RuntimeError> {
    let parsed = unsafe { InitialStack::parse(stack) }.map_err(RuntimeError::Stack)?;
    let mut frame = sys::BootstrapFrame {
        struct_size: size_of::<sys::BootstrapFrame>() as u32,
        flags,
        ..sys::BootstrapFrame::default()
    };
    #[cfg(all(target_os = "naos", feature = "cli"))]
    let mut inherited = alloc::vec![sys::ProcessFdEntry::default(); sys::PROCESS_FD_MAX];
    #[cfg(all(target_os = "naos", feature = "cli"))]
    {
        frame.inherited_fds = inherited.as_mut_ptr() as u64;
        frame.inherited_fd_capacity = inherited.len() as u32;
    }
    let status = unsafe { sys::_na_bootstrap(&mut frame) };
    if status != sys::STATUS_OK {
        return Err(RuntimeError::BootstrapStatus(status));
    }
    if !validate_bootstrap(&frame) {
        return Err(RuntimeError::InvalidBootstrap);
    }
    #[allow(unused_mut)]
    let mut bootstrap = Bootstrap::from_frame(frame);
    #[cfg(all(target_os = "naos", feature = "cli"))]
    if frame.flags & sys::BOOTSTRAP_FLAG_EXEC_FD_SNAPSHOT != 0 {
        inherited.truncate(frame.inherited_fd_count as usize);
        bootstrap.inherited_fds = Some(inherited);
    }
    Ok((parsed, bootstrap))
}

/// Bootstrap both kernel-launched early services and ordinary channel-spawned
/// children without a per-binary Cargo feature.  The first request is the
/// normal channel-backed shape; a process with no bootstrap channel receives
/// STATUS_NOT_SUPPORTED and is then retried with the explicit early-service
/// flag.  This keeps Cargo feature unification from accidentally making a
/// channel child issue an early-service request.
pub unsafe fn bootstrap(stack: *const usize) -> Result<(InitialStack, Bootstrap), RuntimeError> {
    let parsed = unsafe { InitialStack::parse(stack) }.map_err(RuntimeError::Stack)?;
    if let Some(address) = parsed.auxv_value(sys::AT_NAOS_PROCESS_START as usize) {
        let start = unsafe { sys::process_start::ProcessStart::from_ptr(address as *const _) }
            .map_err(|_| RuntimeError::InvalidBootstrap)?;
        let header = start.header();
        if header.flags & sys::process_start::PROCESS_START_FLAG_EXEC != 0 {
            return unsafe { bootstrap_with_flags(stack, 0) };
        }
        let frame = sys::BootstrapFrame {
            struct_size: size_of::<sys::BootstrapFrame>() as u32,
            flags: if header.flags & sys::process_start::PROCESS_START_FLAG_EARLY_SERVICE != 0 {
                sys::BOOTSTRAP_FLAG_EARLY_SERVICE
            } else {
                0
            },
            root_directory: header.root_directory,
            current_directory: header.current_directory,
            service_directory: header.service_directory,
            stdin_stream: header.stdin_stream,
            stdout_stream: header.stdout_stream,
            stderr_stream: header.stderr_stream,
            ..Default::default()
        };
        if header.loader_generation == 0 || !validate_bootstrap(&frame) {
            return Err(RuntimeError::InvalidBootstrap);
        }
        return Ok((parsed, Bootstrap::from_frame(frame)));
    }
    match unsafe { bootstrap_with_flags(stack, 0) } {
        Err(RuntimeError::BootstrapStatus(status)) if status == sys::STATUS_NOT_SUPPORTED => unsafe {
            bootstrap_with_flags(stack, sys::BOOTSTRAP_FLAG_EARLY_SERVICE)
        },
        result => result,
    }
}

#[cfg(not(test))]
unsafe extern "C" {
    #[link_name = "main"]
    fn rust_main_entry() -> i32;
}

#[cfg(all(target_os = "naos", feature = "loader-tls-bootstrap"))]
unsafe extern "C" {
    fn __naos_loader_tls_bootstrap(
        owner: usize,
        image: *const u8,
        file_size: usize,
        memory_size: usize,
        alignment: usize,
    ) -> i32;
}

#[cfg(not(test))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __naos_runtime_start(stack: *const usize, load_bias: usize) -> ! {
    let status = match unsafe { InitialStack::parse(stack) } {
        Ok(parsed) => {
            #[cfg(feature = "alloc")]
            {
                let has_process_start = parsed
                    .auxv_value(sys::AT_NAOS_PROCESS_START as usize)
                    .is_some();
                let load_bias = match parsed
                    .auxv_value(sys::AT_NAOS_EXEC_BASE as usize)
                    .filter(|&bias| bias != 0)
                {
                    Some(bias) => bias,
                    None if !has_process_start => load_bias,
                    None => {
                        unsafe {
                            sys::_s_log(b"naos-runtime: missing executable load bias\0".as_ptr())
                        };
                        unsafe { sys::_s_exit(1) };
                    }
                };
                let template = match unsafe {
                    thread::discover_static_tls_with_bias(
                        parsed.auxv_value(AT_PHDR).unwrap_or(0),
                        parsed.auxv_value(AT_PHENT).unwrap_or(0),
                        parsed.auxv_value(AT_PHNUM).unwrap_or(0),
                        load_bias,
                    )
                } {
                    Ok(template) => template,
                    Err(_) => {
                        unsafe { sys::_s_log(b"naos-runtime: TLS layout failed\0".as_ptr()) };
                        unsafe { sys::_s_exit(1) };
                    }
                };
                if thread::adopt_main_tls(template).is_err() {
                    unsafe { sys::_s_log(b"naos-runtime: TLS initialization failed\0".as_ptr()) };
                    unsafe { sys::_s_exit(1) };
                }
                #[cfg(all(target_os = "naos", feature = "loader-tls-bootstrap"))]
                {
                    let Some(template) = template else {
                        unsafe {
                            sys::_s_log(b"naos-runtime: loader TLS image missing\0".as_ptr())
                        };
                        unsafe { sys::_s_exit(1) };
                    };
                    let owner: usize;
                    unsafe {
                        core::arch::asm!(
                            "movq %fs:0, {0}",
                            out(reg) owner,
                            options(att_syntax, nostack, preserves_flags)
                        );
                    }
                    if unsafe {
                        __naos_loader_tls_bootstrap(
                            owner,
                            template.image(),
                            template.file_size(),
                            template.memory_size(),
                            template.alignment(),
                        )
                    } != 0
                    {
                        unsafe {
                            sys::_s_log(b"naos-runtime: loader TLS bootstrap failed\0".as_ptr())
                        };
                        unsafe { sys::_s_exit(1) };
                    }
                }
                if !startup::capture(&parsed) {
                    unsafe { sys::_s_log(b"naos-runtime: startup snapshot failed\0".as_ptr()) };
                    unsafe { sys::_s_exit(1) };
                }
            }
            match unsafe { bootstrap(stack) } {
                Ok((parsed, bootstrap)) => {
                    #[cfg(all(target_os = "naos", feature = "alloc"))]
                    if !unsafe { loader::install_from_stack(&parsed) } {
                        unsafe { sys::_s_exit(1) };
                    }
                    #[cfg(feature = "alloc")]
                    {
                        install_context(parsed, bootstrap);
                        let status = unsafe { rust_main_entry() } as i64;
                        #[cfg(target_os = "naos")]
                        {
                            thread::run_current_thread_exit_handlers();
                            loader::thread_event(sys::loader::PROCESS_EXIT, 0);
                        }
                        clear_context();
                        status
                    }
                    #[cfg(not(feature = "alloc"))]
                    {
                        let _ = (parsed, bootstrap);
                        unsafe { rust_main_entry() as i64 }
                    }
                }
                Err(RuntimeError::BootstrapStatus(status)) => {
                    log_bootstrap_syscall_failure(status);
                    1
                }
                Err(RuntimeError::InvalidBootstrap) => {
                    unsafe { sys::_s_log(b"naos-runtime: bootstrap contract invalid\0".as_ptr()) };
                    1
                }
                Err(RuntimeError::Stack(_)) => {
                    unsafe { sys::_s_log(b"naos-runtime: initial stack invalid\0".as_ptr()) };
                    1
                }
            }
        }
        Err(_) => {
            unsafe { sys::_s_log(b"naos-runtime: initial stack invalid\0".as_ptr()) };
            1
        }
    };
    unsafe { sys::_s_exit(status) }
}

#[cfg(all(feature = "entry", not(test)))]
core::arch::global_asm!(include_str!("start.S"), options(att_syntax));

#[cfg(test)]
mod tests {
    use super::{InitialStack, MAX_ARGUMENTS, validate_bootstrap};
    use naos_sys as sys;

    #[test]
    fn parses_elf_initial_stack_vectors() {
        let arg0 = b"rust-smoke-suite\0";
        let arg1 = b"--native\0";
        let env0 = b"NAOS=1\0";
        let random = [1_u8; 16];
        let stack = [
            2,
            arg0.as_ptr() as usize,
            arg1.as_ptr() as usize,
            0,
            env0.as_ptr() as usize,
            0,
            25,
            random.as_ptr() as usize,
            3,
            0x400040,
            0,
            0,
        ];

        let parsed = unsafe { InitialStack::parse(stack.as_ptr()) }.unwrap();
        assert_eq!(parsed.argc(), 2);
        assert_eq!(parsed.argv_count(), 2);
        assert_eq!(parsed.env_count(), 1);
        assert_eq!(parsed.auxv_value(25), Some(random.as_ptr() as usize));
        assert_eq!(parsed.auxv_value(6), None);
    }

    #[test]
    fn rejects_an_unbounded_argument_vector_before_dereferencing_it() {
        let stack = [MAX_ARGUMENTS + 1];
        let error = unsafe { InitialStack::parse(stack.as_ptr()) }.unwrap_err();
        assert_eq!(error, super::StackError::TooManyArguments);
    }

    #[test]
    fn validates_bootstrap_resource_ownership_shape() {
        let frame = sys::BootstrapFrame {
            struct_size: core::mem::size_of::<sys::BootstrapFrame>() as u32,
            root_directory: 1,
            current_directory: 2,
            service_directory: 3,
            stdin_stream: 4,
            stdout_stream: 5,
            stderr_stream: 6,
            ..sys::BootstrapFrame::default()
        };
        assert!(validate_bootstrap(&frame));

        let mut exec_snapshot = frame;
        exec_snapshot.flags = sys::BOOTSTRAP_FLAG_EXEC_FD_SNAPSHOT;
        assert!(validate_bootstrap(&exec_snapshot));

        exec_snapshot.stdin_stream = sys::HANDLE_INVALID;
        exec_snapshot.stdout_stream = sys::HANDLE_INVALID;
        exec_snapshot.stderr_stream = sys::HANDLE_INVALID;
        assert!(validate_bootstrap(&exec_snapshot));

        let mut duplicate = frame;
        duplicate.current_directory = duplicate.root_directory;
        assert!(!validate_bootstrap(&duplicate));
    }

    #[test]
    fn validates_early_service_bootstrap_shape() {
        let frame = sys::BootstrapFrame {
            struct_size: core::mem::size_of::<sys::BootstrapFrame>() as u32,
            flags: sys::BOOTSTRAP_FLAG_EARLY_SERVICE,
            service_directory: 3,
            stdin_stream: 4,
            stdout_stream: 5,
            stderr_stream: 6,
            ..sys::BootstrapFrame::default()
        };
        assert!(validate_bootstrap(&frame));

        // Root/cwd slots must stay absent on the early-service branch.
        let mut seeded_root = frame;
        seeded_root.root_directory = 1;
        assert!(!validate_bootstrap(&seeded_root));

        let mut incompatible_flags = frame;
        incompatible_flags.flags |= sys::BOOTSTRAP_FLAG_EXEC_FD_SNAPSHOT;
        assert!(!validate_bootstrap(&incompatible_flags));

        // Unknown flags remain rejected.
        let mut unknown_flag = frame;
        unknown_flag.flags = sys::BOOTSTRAP_FLAG_REBIND_CONSOLE;
        assert!(!validate_bootstrap(&unknown_flag));
    }
}
