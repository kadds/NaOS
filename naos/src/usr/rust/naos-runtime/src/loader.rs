//! Borrowed interface to the process's resident loader.

use core::ffi::{CStr, c_void};
use core::marker::PhantomData;

use naos_sys::loader as abi;

pub use abi::{Error, Image, Outcome, Stage};

/// API negotiated from the current executable's CRT descriptor.
#[derive(Clone, Copy)]
pub struct Loader<'process> {
    api: &'process abi::Api,
}

impl<'process> Loader<'process> {
    /// Bind the loader used by this process's application runtime.
    ///
    /// # Safety
    ///
    /// The descriptor must satisfy the CRT handoff and mapping requirements of
    /// [abi::validate]. It must refer to the unique loader for this executable.
    pub unsafe fn from_runtime(
        descriptor: *const abi::RuntimeDescriptor,
        exec_generation: u64,
        runtime_set_id: u64,
        consumer_features: u64,
        required_features: u64,
    ) -> Result<Self, Outcome> {
        let api = unsafe {
            abi::validate(
                descriptor,
                exec_generation,
                runtime_set_id,
                consumer_features,
                required_features,
            )?
        };
        Ok(Self { api })
    }

    pub fn open(self, name: &CStr) -> Result<Module<'process>, Outcome> {
        let open = self.api.open_name.ok_or(UNSUPPORTED_SOURCE)?;
        let bytes = name.to_bytes();
        let mut token = 0;
        unsafe {
            open(
                self.api.context,
                bytes.as_ptr(),
                bytes.len(),
                abi::NOW,
                &mut token,
            )
        }
        .into_result()?;
        self.module(token)
    }

    pub fn open_main(self) -> Result<Module<'process>, Outcome> {
        let open = self.api.open_main.ok_or(INVALID_RUNTIME)?;
        let mut token = 0;
        unsafe { open(self.api.context, abi::NOW, &mut token) }.into_result()?;
        self.module(token)
    }

    /// Install the process runtime's synchronous path snapshot callback.
    ///
    /// # Safety
    ///
    /// The callback must validate the supplied byte slice, return an owned
    /// immutable MemoryObject handle, and keep all callback state valid for
    /// subsequent loader calls.
    #[cfg(all(target_os = "naos", feature = "alloc"))]
    pub unsafe fn install_path_resolver(self, resolver: abi::SnapshotPath) -> Result<(), Outcome> {
        use core::sync::atomic::Ordering;

        let lifecycle = PROCESS_LIFECYCLE.load(Ordering::Acquire);
        let lifecycle = unsafe { lifecycle.as_ref() }.ok_or(INVALID_RUNTIME)?;
        let install = lifecycle.install_path_resolver.ok_or(UNSUPPORTED_SOURCE)?;
        unsafe { install(self.api.context, Some(resolver)) }.into_result()
    }

    /// Open an immutable view over an approved image.
    ///
    /// # Safety
    ///
    /// The caller must hold the view until this call returns. The loader
    /// independently verifies the view, image identity and source authority.
    pub unsafe fn open_image(self, image: &Image) -> Result<Module<'process>, Outcome> {
        let open = self.api.open_image.ok_or(UNSUPPORTED_SOURCE)?;
        let mut token = 0;
        unsafe { open(self.api.context, image, abi::NOW, &mut token) }.into_result()?;
        self.module(token)
    }

    /// Resolve a dynamic TLS address for the current registered thread.
    ///
    /// # Safety
    ///
    /// The module and offset must come from a TLS relocation or symbol in a
    /// live module, and the returned pointer is valid only for this thread
    /// while the module remains loaded.
    #[cfg(target_os = "naos")]
    pub unsafe fn tls_address(self, module: u64, offset: u64) -> Result<*mut c_void, Outcome> {
        let get_tls = self.api.tls_get_addr.ok_or(UNSUPPORTED_SOURCE)?;
        let thread_pointer: usize;
        unsafe {
            core::arch::asm!(
                "movq %fs:0, {0}",
                out(reg) thread_pointer,
                options(att_syntax, nostack, preserves_flags)
            );
        }
        let mut address = 0;
        unsafe {
            get_tls(
                self.api.context,
                module,
                offset,
                thread_pointer,
                &mut address,
            )
        }
        .into_result()?;
        if address == 0 {
            return Err(Outcome::new(Error::InvalidArgument, Stage::Tls));
        }
        Ok(address as *mut c_void)
    }

    #[cfg(target_os = "naos")]
    pub(crate) fn retain_dso(self, address: usize) -> Result<u64, Outcome> {
        let retain = self.api.dso_retain.ok_or(UNSUPPORTED_SOURCE)?;
        let mut cookie = 0;
        unsafe { retain(self.api.context, address, &mut cookie) }.into_result()?;
        if cookie == 0 {
            return Err(INVALID_RUNTIME);
        }
        Ok(cookie)
    }

    #[cfg(target_os = "naos")]
    pub(crate) fn release_dso(self, cookie: u64) -> Result<(), Outcome> {
        if cookie == 0 {
            return Ok(());
        }
        let release = self.api.dso_release.ok_or(UNSUPPORTED_SOURCE)?;
        unsafe { release(self.api.context, cookie) }.into_result()
    }

    fn module(self, token: abi::Module) -> Result<Module<'process>, Outcome> {
        if token == 0 {
            return Err(INVALID_RUNTIME);
        }
        Ok(Module {
            loader: self,
            token,
        })
    }
}

const UNSUPPORTED_SOURCE: Outcome = Outcome::new(Error::UnsupportedFeature, Stage::Source);
const INVALID_RUNTIME: Outcome = Outcome::new(Error::UnsupportedRuntime, Stage::Runtime);

/// One opened reference to a module. Drop releases it without panicking.
/// Callers should use explicit close when a release failure must be handled.
pub struct Module<'process> {
    loader: Loader<'process>,
    token: abi::Module,
}

impl Module<'_> {
    pub fn symbol<'module>(&'module self, name: &CStr) -> Result<Symbol<'module>, Outcome> {
        let api = self.loader.api;
        let lookup = api.lookup.ok_or(INVALID_RUNTIME)?;
        let bytes = name.to_bytes();
        let mut address = 0;
        unsafe {
            lookup(
                api.context,
                self.token,
                bytes.as_ptr(),
                bytes.len(),
                &mut address,
            )
        }
        .into_result()?;
        Ok(Symbol {
            address,
            _module: PhantomData,
            // A TLS symbol can name an instance belonging to this thread.
            _thread: PhantomData,
        })
    }

    /// Release the reference. An uncommitted failure leaves it with the caller.
    pub fn close(mut self) -> Result<(), (Self, Outcome)> {
        match self.release() {
            Ok(()) => Ok(()),
            Err(error) => Err((self, error)),
        }
    }

    fn release(&mut self) -> Result<(), Outcome> {
        if self.token != 0 {
            let api = self.loader.api;
            let close = api.close.ok_or(INVALID_RUNTIME)?;
            unsafe { close(api.context, self.token) }.into_result()?;
            self.token = 0;
        }
        Ok(())
    }
}

impl Drop for Module<'_> {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

pub struct Symbol<'module> {
    address: usize,
    _module: PhantomData<&'module ()>,
    _thread: PhantomData<*mut ()>,
}

impl Symbol<'_> {
    /// Return the raw address, which may validly be zero.
    ///
    /// # Safety
    ///
    /// The caller must match the export's complete ABI and keep the module
    /// alive for every use. A TLS address additionally belongs to the current
    /// thread.
    pub unsafe fn address(&self) -> usize {
        self.address
    }
}

#[cfg(target_os = "naos")]
static PROCESS_API: core::sync::atomic::AtomicPtr<abi::Api> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

#[cfg(all(target_os = "naos", feature = "alloc"))]
static PROCESS_LIFECYCLE: core::sync::atomic::AtomicPtr<abi::LifecycleApi> =
    core::sync::atomic::AtomicPtr::new(core::ptr::null_mut());

#[cfg(all(target_os = "naos", feature = "alloc"))]
pub(crate) fn thread_event(operation: u32, tp: usize) -> bool {
    use core::sync::atomic::Ordering;
    let api = PROCESS_API.load(Ordering::Acquire);
    let lifecycle = PROCESS_LIFECYCLE.load(Ordering::Acquire);
    let (Some(api), Some(lifecycle)) = (unsafe { api.as_ref() }, unsafe { lifecycle.as_ref() })
    else {
        return true;
    };
    let Some(event) = lifecycle.thread_event else {
        return false;
    };
    unsafe { event(api.context, operation, tp) }
        .into_result()
        .is_ok()
}

#[cfg(target_os = "naos")]
impl Loader<'static> {
    /// Return the resident loader selected by the CRT for this executable.
    pub fn current() -> Result<Self, Outcome> {
        use core::sync::atomic::Ordering;
        let api = PROCESS_API.load(Ordering::Acquire);
        unsafe { api.as_ref() }
            .map(|api| Self { api })
            .ok_or(INVALID_RUNTIME)
    }
}

#[cfg(all(target_os = "naos", feature = "alloc"))]
pub(crate) unsafe fn install_from_stack(stack: &crate::InitialStack) -> bool {
    use core::sync::atomic::Ordering;

    fn invalid(message: &'static [u8]) -> bool {
        unsafe { naos_sys::_s_log(message.as_ptr()) };
        false
    }

    MAIN_LOAD_BIAS.store(
        stack.auxv_value(naos_sys::AT_NAOS_EXEC_BASE as usize).unwrap_or(0),
        Ordering::Release,
    );
    MAIN_PHDR.store(stack.auxv_value(crate::AT_PHDR).unwrap_or(0), Ordering::Release);
    MAIN_PHNUM.store(stack.auxv_value(crate::AT_PHNUM).unwrap_or(0), Ordering::Release);

    let Some(descriptor) = stack.auxv_value(abi::AT_NAOS_RUNTIME) else {
        return invalid(b"naos-runtime: missing loader descriptor\0");
    };
    let Some(start) = stack.auxv_value(naos_sys::AT_NAOS_PROCESS_START as usize) else {
        return invalid(b"naos-runtime: missing ProcessStart\0");
    };
    let Some(base) = stack.auxv_value(7) else {
        return invalid(b"naos-runtime: missing AT_BASE\0");
    };
    let Ok(start) = (unsafe { naos_sys::process_start::ProcessStart::from_ptr(start as *const _) })
    else {
        return invalid(b"naos-runtime: invalid ProcessStart\0");
    };
    // The initial stack is the provenance of the descriptor mapping. The
    // function addresses are additionally checked against the registered
    // loader's executable PT_LOAD ranges.
    let Ok(api) = (unsafe {
        abi::validate(
            descriptor as *const _,
            start.header().loader_generation,
            abi::BASE_RUNTIME_SET_ID,
            0,
            abi::FEATURE_THREAD_LIFECYCLE,
        )
    }) else {
        return invalid(b"naos-runtime: invalid loader ABI descriptor\0");
    };
    let required = [
        api.open_main.map(|function| function as usize),
        api.lookup.map(|function| function as usize),
        api.close.map(|function| function as usize),
        api.take_error.map(|function| function as usize),
    ];
    let optional = [
        api.open_name.map(|function| function as usize),
        api.open_image.map(|function| function as usize),
        api.address_info.map(|function| function as usize),
        api.iterate_phdr.map(|function| function as usize),
        api.tls_get_addr.map(|function| function as usize),
        api.dso_retain.map(|function| function as usize),
        api.dso_release.map(|function| function as usize),
        api.diagnostics.map(|function| function as usize),
    ];
    if required.iter().any(Option::is_none)
        || !required
            .into_iter()
            .chain(optional)
            .flatten()
            .all(|address| unsafe { executable_loader_address(base, address) })
    {
        return invalid(b"naos-runtime: loader API address outside ld-naos\0");
    }
    let descriptor = unsafe { &*(descriptor as *const abi::RuntimeDescriptor) };
    let lifecycle = descriptor.lifecycle_api;
    if lifecycle.is_null() || !lifecycle.is_aligned() {
        return invalid(b"naos-runtime: invalid loader lifecycle table\0");
    }
    let header = unsafe { lifecycle.cast::<abi::TableHeader>().read() };
    if header.struct_size < core::mem::size_of::<abi::LifecycleApi>() as u32 {
        return invalid(b"naos-runtime: truncated loader lifecycle table\0");
    }
    let Some(event) = (unsafe { &*lifecycle }).thread_event else {
        return false;
    };
    let Some(install) = (unsafe { &*lifecycle }).install_thread_exit else {
        return invalid(b"naos-runtime: missing loader thread-exit installer\0");
    };
    if !unsafe { executable_loader_address(base, event as usize) }
        || !unsafe { executable_loader_address(base, install as usize) }
    {
        return invalid(b"naos-runtime: lifecycle API address outside ld-naos\0");
    }
    if unsafe { install(api.context, Some(crate::register_thread_exit_handler)) } != Outcome::OK {
        return invalid(b"naos-runtime: loader rejected thread-exit handler\0");
    }
    PROCESS_LIFECYCLE.store(lifecycle.cast_mut(), Ordering::Release);
    PROCESS_API.store(core::ptr::from_ref(api).cast_mut(), Ordering::Release);
    true
}

#[cfg(all(target_os = "naos", feature = "alloc"))]
static MAIN_LOAD_BIAS: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
#[cfg(all(target_os = "naos", feature = "alloc"))]
static MAIN_PHDR: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);
#[cfg(all(target_os = "naos", feature = "alloc"))]
static MAIN_PHNUM: core::sync::atomic::AtomicUsize = core::sync::atomic::AtomicUsize::new(0);

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RuntimePhdrInfo {
    pub load_bias: usize,
    pub name: *const u8,
    pub phdr: *const u8,
    pub phnum: u32,
}

pub type RuntimePhdrCallback =
    unsafe extern "C" fn(*const RuntimePhdrInfo, *mut c_void) -> i32;

#[cfg(all(target_os = "naos", feature = "alloc", not(test)))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __naos_runtime_iterate_phdr(
    callback: Option<RuntimePhdrCallback>,
    data: *mut c_void,
) -> i32 {
    use core::sync::atomic::Ordering;

    let Some(callback) = callback else {
        return 0;
    };

    if let Ok(loader) = Loader::current()
        && let Some(iterate) = loader.api.iterate_phdr
    {
        struct Bridge {
            callback: RuntimePhdrCallback,
            data: *mut c_void,
        }

        unsafe extern "C" fn trampoline(phdr: *const abi::Phdr, raw: *mut c_void) -> i32 {
            let Some(phdr) = (unsafe { phdr.as_ref() }) else {
                return 0;
            };
            let bridge = unsafe { &*(raw as *const Bridge) };
            let info = RuntimePhdrInfo {
                load_bias: phdr.load_bias,
                name: phdr.name.cast(),
                phdr: phdr.phdr.cast(),
                phnum: phdr.phnum,
            };
            unsafe { (bridge.callback)(&info, bridge.data) }
        }

        let mut bridge = Bridge { callback, data };
        let mut result = 0;
        let outcome = unsafe {
            iterate(
                loader.api.context,
                Some(trampoline),
                (&mut bridge as *mut Bridge).cast(),
                &mut result,
            )
        };
        if outcome == Outcome::OK {
            return result;
        }
    }

    let phdr = MAIN_PHDR.load(Ordering::Acquire);
    let phnum = MAIN_PHNUM.load(Ordering::Acquire);
    if phdr != 0 && phnum != 0 {
        let info = RuntimePhdrInfo {
            load_bias: MAIN_LOAD_BIAS.load(Ordering::Acquire),
            name: core::ptr::null(),
            phdr: phdr as *const u8,
            phnum: phnum as u32,
        };
        return unsafe { callback(&info, data) };
    }
    0
}

#[cfg(all(target_os = "naos", feature = "alloc"))]
unsafe fn executable_loader_address(base: usize, address: usize) -> bool {
    let Some(offset) = address.checked_sub(base).filter(|_| base != 0) else {
        return false;
    };
    let header = unsafe { core::slice::from_raw_parts(base as *const u8, 64) };
    if &header[..7] != b"\x7fELF\x02\x01\x01"
        || u16::from_le_bytes([header[16], header[17]]) != 3
        || u16::from_le_bytes([header[18], header[19]]) != 62
        || u16::from_le_bytes([header[54], header[55]]) != 56
    {
        return false;
    }
    let phoff = u64::from_le_bytes(header[32..40].try_into().unwrap()) as usize;
    let phnum = u16::from_le_bytes(header[56..58].try_into().unwrap()) as usize;
    if !(64..=4096).contains(&phoff) || phnum > (4096 - phoff) / 56 {
        return false;
    }
    let headers =
        unsafe { core::slice::from_raw_parts((base as *const u8).add(phoff), phnum * 56) };
    headers.chunks_exact(56).any(|header| {
        let kind = u32::from_le_bytes(header[..4].try_into().unwrap());
        let flags = u32::from_le_bytes(header[4..8].try_into().unwrap());
        let address = u64::from_le_bytes(header[16..24].try_into().unwrap()) as usize;
        let length = u64::from_le_bytes(header[32..40].try_into().unwrap()) as usize;
        kind == 1
            && flags & 3 == 1
            && offset
                .checked_sub(address)
                .is_some_and(|delta| delta < length)
    })
}
