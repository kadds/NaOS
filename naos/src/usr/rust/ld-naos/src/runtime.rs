//! Process-local API entered by the application CRT and dlfcn adapters.

mod dependencies;
pub(crate) mod elf_mmap;
pub(crate) mod exports;
mod finalizers;
pub(crate) mod tls;

#[cfg(feature = "smoke-faults")]
pub(crate) mod faults {
    use core::sync::atomic::{AtomicU32, Ordering};
    use naos_sys::loader::Stage;

    // Only the isolated smoke guest resolves this weak fixture import.
    static NEXT: AtomicU32 = AtomicU32::new(0);

    pub(super) extern "C" fn arm(stage: u32) {
        NEXT.store(stage, Ordering::Release);
    }

    pub(crate) fn take(stage: Stage) -> bool {
        NEXT.compare_exchange(stage as u32, 0, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
    }
}

use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::mem::{offset_of, size_of};
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use naos_elf_loader_core::{ElfSymbolBind, ElfSymbolType, ModuleHandle, NativeArch};
use naos_memory::{ImageReservation, MappedMemory, MemoryError, MemoryObject};
use naos_sys::loader::{self as abi, Api, Error, Module, Outcome, Stage};

use crate::ELF_PAGE_SIZE;
use crate::module_table::{
    CookieRelease, ImageKey, Instance, ModuleTable, Open, Reference, Request, Wait,
};
use crate::runtime_image::{
    ElfDependency, ModuleInitializer, ModuleTlsTemplate, SharedModule, VerifiedImage, memory_error,
};
use crate::runtime_query::{ImageInfo, program_headers};
use crate::runtime_threads::Threads;
use std::vec::Vec;

const RESIDENT_IMAGE_DOMAIN: u64 = 1;
const MODULE_LIMIT: usize = 64;
const DEPENDENCY_DEPTH_LIMIT: usize = 32;
const FUTEX_WAIT: i32 = 2;
const FUTEX_WAKE: i32 = 1;
const EAGAIN: i32 = -11;

const MAX_ERRORS: usize = 128;
const MAX_SNAPSHOT_DEPTH: usize = 8;
const INVALID_ARGUMENT: Outcome = Outcome::new(Error::InvalidArgument, Stage::Lookup);
const UNSUPPORTED: Outcome = Outcome::new(Error::UnsupportedRuntime, Stage::Runtime);

#[derive(Clone, Copy)]
struct ThreadError {
    tid: i64,
    outcome: Outcome,
}

enum ModuleValue {
    Main(ImageInfo, Option<ModuleHandle<NativeArch>>),
    Shared(SharedModule),
    Cleanup(Cleanup),
}

struct Cleanup {
    reservation: ImageReservation,
    dependencies: Vec<Instance>,
}

impl ModuleValue {
    fn info(&self) -> Option<ImageInfo> {
        match self {
            Self::Main(info, _) => Some(*info),
            Self::Shared(module) => Some(module.info()),
            Self::Cleanup(_) => None,
        }
    }

    fn contains_address(&self, address: usize) -> bool {
        match self {
            Self::Main(info, _) => info.contains(address as u64),
            Self::Shared(module) => module.info().contains(address as u64),
            Self::Cleanup(_) => false,
        }
    }

    fn elf_handle(&self) -> Option<ModuleHandle<NativeArch>> {
        match self {
            Self::Main(_, module) => module.clone(),
            Self::Shared(module) => module.elf_handle(),
            Self::Cleanup(_) => None,
        }
    }
}

struct AddressScratch {
    tid: i64,
    image_name: [u8; abi::MAX_NAME + 1],
    symbol_name: [u8; abi::MAX_NAME + 1],
}

impl AddressScratch {
    const EMPTY: Self = Self {
        tid: 0,
        image_name: [0; abi::MAX_NAME + 1],
        symbol_name: [0; abi::MAX_NAME + 1],
    };
}

struct Table {
    modules: ModuleTable<ModuleValue, MODULE_LIMIT>,
    main: Option<ImageKey>,
    main_instance: Option<Instance>,
    boot_main_exports: Option<ModuleHandle<NativeArch>>,
    startup_roots: Vec<Module>,
    main_static_tls: Option<(isize, usize)>,
    errors: [Option<ThreadError>; MAX_ERRORS],
    callbacks: [i64; MODULE_LIMIT],
    next_release: usize,
    thread_exit_register: Option<abi::ThreadExitRegister>,
    path_resolver: Option<abi::SnapshotPath>,
    loader_info: Option<ImageInfo>,
    addresses: [AddressScratch; MAX_ERRORS],
    snapshots: [i64; MODULE_LIMIT],
    threads: Threads<MAX_ERRORS>,
    tls: [Option<tls::ModuleTls>; MODULE_LIMIT],
    tls_generation: u64,
    finalizers: finalizers::Registry,
    exiting: bool,
}

struct TlsBlock {
    thread_tp: usize,
    address: usize,
    memory_size: usize,
    mapping: MappedMemory,
}

impl TlsBlock {
    fn new(thread_tp: usize, template: &ModuleTlsTemplate) -> Result<Self, Outcome> {
        Self::from_image(
            thread_tp,
            &template.initializer,
            template.memory_size,
            template.alignment,
        )
    }

    fn from_image(
        thread_tp: usize,
        initializer: &[u8],
        memory_size: usize,
        alignment: usize,
    ) -> Result<Self, Outcome> {
        let alignment = alignment.max(1);
        let length = memory_size
            .max(1)
            .checked_add(alignment - 1)
            .ok_or(Outcome::new(Error::LimitExceeded, Stage::Tls))?;
        let mut mapping =
            MappedMemory::anonymous(length).map_err(|error| memory_error(error, Stage::Tls))?;
        let base = mapping.as_mut_ptr() as usize;
        let address = base
            .checked_add(alignment - 1)
            .map(|value| value & !(alignment - 1))
            .ok_or(Outcome::new(Error::LimitExceeded, Stage::Tls))?;
        if initializer.len() > memory_size {
            return Err(Outcome::new(Error::InvalidElf, Stage::Tls));
        }
        unsafe {
            core::ptr::copy_nonoverlapping(
                initializer.as_ptr(),
                address as *mut u8,
                initializer.len(),
            );
        }
        tls::record_mapping(mapping.mapped_length() as u64);
        Ok(Self {
            thread_tp,
            address,
            memory_size,
            mapping,
        })
    }

    fn address(&self, offset: u64) -> Option<usize> {
        let offset = usize::try_from(offset).ok()?;
        (offset <= self.memory_size)
            .then(|| self.address.checked_add(offset))
            .flatten()
    }
}

impl Drop for TlsBlock {
    fn drop(&mut self) {
        let bytes = self.mapping.mapped_length() as u64;
        if self.mapping.unmap().is_ok() {
            tls::record_unmap(bytes);
        }
    }
}

struct State {
    locked: AtomicBool,
    changed: AtomicI32,
    data: UnsafeCell<Table>,
}

unsafe impl Sync for State {}

static STATE: State = State {
    locked: AtomicBool::new(false),
    changed: AtomicI32::new(0),
    data: UnsafeCell::new(Table {
        modules: ModuleTable::new(1),
        main: None,
        main_instance: None,
        boot_main_exports: None,
        startup_roots: Vec::new(),
        main_static_tls: None,
        errors: [None; MAX_ERRORS],
        callbacks: [0; MODULE_LIMIT],
        next_release: 0,
        thread_exit_register: None,
        path_resolver: None,
        loader_info: None,
        addresses: [const { AddressScratch::EMPTY }; MAX_ERRORS],
        snapshots: [0; MODULE_LIMIT],
        threads: Threads::new(),
        tls: [const { None }; MODULE_LIMIT],
        tls_generation: 0,
        finalizers: finalizers::Registry::new(),
        exiting: false,
    }),
};

struct LoaderThreadGuard {
    thread_pointer: usize,
}

impl LoaderThreadGuard {
    fn enter() -> Result<Self, Outcome> {
        let thread_pointer = current_thread_pointer();
        if thread_pointer == 0 || !STATE.with(|table| table.threads.contains_tp(thread_pointer)) {
            return Err(UNSUPPORTED);
        }
        Ok(Self { thread_pointer })
    }
}

pub(crate) fn with_application_tls<T>(callback: impl FnOnce() -> T) -> T {
    if current_thread_pointer() == 0 {
        unsafe { naos_sys::_s_exit(127) };
    }
    callback()
}

fn current_thread_pointer() -> usize {
    let value: usize;
    unsafe {
        core::arch::asm!(
            "movq %fs:0, {0}",
            out(reg) value,
            options(att_syntax, nostack, preserves_flags)
        );
    }
    value
}

pub(crate) fn prepare_main_thread() -> Result<usize, Outcome> {
    let tp = current_thread_pointer();
    let tid = unsafe { naos_sys::_s_current_tid() };
    tls::prepare_thread(tp)?;
    let registration = STATE.with(|table| {
        if let Err(error) = table.threads.start_main(tid, tp) {
            let _ = table.threads.cancel(tp);
            let blocks = table.remove_thread_tls(tp);
            return Err((error, blocks));
        }
        Ok(())
    });
    if let Err((error, blocks)) = registration {
        drop(blocks);
        return Err(error);
    }
    Ok(tp)
}

pub(crate) fn install_boot_path_resolver(resolver: abi::SnapshotPath) -> Result<(), Outcome> {
    STATE.with(|table| {
        if table.path_resolver.is_some() {
            return Err(Outcome::new(Error::Busy, Stage::Runtime));
        }
        table.path_resolver = Some(resolver);
        Ok(())
    })
}

/// Map the executable's startup dependency graph without running any DSO
/// initializer. The executable relocation and all TLS setup must succeed
/// before `initialize_startup_dependencies` is called.
pub(crate) fn preload_startup_dependencies(
    names: &[&[u8]],
) -> Result<Vec<ModuleHandle<NativeArch>>, Outcome> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let tid = unsafe { naos_sys::_s_current_tid() };
    if !STATE.with(|table| table.threads.contains(tid)) {
        return Err(UNSUPPORTED);
    }
    let plan = dependencies::Plan::prepare_roots(names)?;
    for (index, &name) in names.iter().enumerate() {
        if names[..index].contains(&name) {
            continue;
        }
        let source = plan.get(name)?;
        let reference = open_verified_inner(source, tid, name, Some(&plan), true, false)?;
        let Reference::Handle(token) = reference else {
            return Err(Outcome::new(Error::InvalidHandle, Stage::Dependencies));
        };
        STATE.with(|table| {
            if table.startup_roots.contains(&token) {
                return Ok(());
            }
            table
                .startup_roots
                .try_reserve(1)
                .map_err(|_| Outcome::new(Error::OutOfMemory, Stage::Dependencies))?;
            table.startup_roots.push(token);
            Ok(())
        })?;
    }
    startup_dependency_handles()
}

pub(crate) fn startup_dependency_handles() -> Result<Vec<ModuleHandle<NativeArch>>, Outcome> {
    let tokens = STATE.with(|table| {
        let mut tokens = dependency_buffer(table.startup_roots.len())?;
        tokens.extend_from_slice(&table.startup_roots);
        Ok(tokens)
    })?;
    if tokens.is_empty() {
        return Ok(Vec::new());
    }
    let mut roots = dependency_buffer(tokens.len())?;
    roots.extend(tokens.into_iter().map(Reference::Handle));
    let (instances, handles) = pin_dependency_scope(roots)?;
    unpin_instances(instances, unsafe { naos_sys::_s_current_tid() });
    let mut result = dependency_buffer(handles.len())?;
    result.extend(handles.into_iter().flatten());
    Ok(result)
}

pub(crate) fn initialize_startup_dependencies() -> Result<(), Outcome> {
    let tid = unsafe { naos_sys::_s_current_tid() };
    let tokens = STATE.with(|table| {
        let mut tokens = dependency_buffer(table.startup_roots.len())?;
        tokens.extend_from_slice(&table.startup_roots);
        Ok(tokens)
    })?;
    let mut roots = dependency_buffer(tokens.len())?;
    for token in tokens {
        match STATE.with(|table| table.modules.pin_handle(token)) {
            Ok(instance) => roots.push(instance),
            Err(error) => {
                unpin_instances(roots, tid);
                return Err(error);
            }
        }
    }
    let result = initialize_dependencies(&roots, tid);
    unpin_instances(roots, tid);
    result
}

pub(crate) fn main_elf_handle() -> Option<ModuleHandle<NativeArch>> {
    STATE.with(|table| {
        let instance = table.main_instance?;
        match table.modules.value(instance)? {
            ModuleValue::Main(_, Some(module)) => Some(module.clone()),
            _ => None,
        }
    })
}

pub(crate) fn install_boot_main_exports(exports: ModuleHandle<NativeArch>) -> Result<(), Outcome> {
    STATE.with(|table| {
        if table.boot_main_exports.is_some() {
            return Err(Outcome::new(Error::Busy, Stage::Runtime));
        }
        table.boot_main_exports = Some(exports);
        Ok(())
    })
}

pub(crate) fn main_export_scope_handle() -> Option<ModuleHandle<NativeArch>> {
    main_elf_handle().or_else(|| STATE.with(|table| table.boot_main_exports.clone()))
}

impl State {
    fn notify(&self) {
        self.changed.fetch_add(1, Ordering::Release);
        unsafe { naos_sys::_s_futex(self.changed.as_ptr(), FUTEX_WAKE, i32::MAX, ptr::null()) };
    }

    fn with<T>(&self, callback: impl FnOnce(&mut Table) -> T) -> T {
        while self.locked.swap(true, Ordering::Acquire) {
            unsafe { naos_sys::_s_yield() };
        }
        struct Unlock<'a>(&'a AtomicBool);
        impl Drop for Unlock<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _unlock = Unlock(&self.locked);
        callback(unsafe { &mut *self.data.get() })
    }
}

impl Table {
    fn error_slot(&self, tid: i64) -> Option<usize> {
        self.errors
            .iter()
            .position(|slot| slot.is_some_and(|entry| entry.tid == tid))
    }
}

fn finish(outcome: Outcome) -> Outcome {
    if outcome != Outcome::OK {
        let tid = unsafe { naos_sys::_s_current_tid() };
        STATE.with(|table| {
            let index = table
                .error_slot(tid)
                .or_else(|| table.errors.iter().position(Option::is_none));
            if let Some(index) = index {
                table.errors[index] = Some(ThreadError { tid, outcome });
            }
        });
    }
    outcome
}

fn context_matches(context: *mut c_void) -> bool {
    context == ptr::from_ref(&STATE).cast_mut().cast()
}

#[repr(C)]
struct RuntimePublication {
    descriptor: abi::RuntimeDescriptor,
    api: Api,
    lifecycle: abi::LifecycleApi,
    name: [u8; abi::MAX_NAME + 1],
}

fn main_static_tls_layout(headers: &[u8]) -> Result<Option<(isize, usize)>, String> {
    let mut layout = None;
    for header in headers.chunks_exact(56) {
        if u32::from_le_bytes(header[..4].try_into().unwrap()) != 7 {
            continue;
        }
        if layout.is_some() {
            return Err("main image has multiple PT_TLS segments".into());
        }
        let memory_size = usize::try_from(u64::from_le_bytes(header[40..48].try_into().unwrap()))
            .map_err(|_| "main PT_TLS size overflows")?;
        let alignment = usize::try_from(u64::from_le_bytes(header[48..56].try_into().unwrap()))
            .map_err(|_| "main PT_TLS alignment overflows")?;
        if alignment == 0 || !alignment.is_power_of_two() || memory_size > isize::MAX as usize {
            return Err("main PT_TLS layout is invalid".into());
        }
        let rounded = memory_size
            .checked_add(alignment - 1)
            .map(|value| value & !(alignment - 1))
            .filter(|value| *value <= isize::MAX as usize)
            .ok_or("main PT_TLS extent overflows")?;
        layout = Some((-(rounded as isize), memory_size));
    }
    Ok(layout)
}

pub(crate) fn install_main_static_tls_layout(headers: &[u8]) -> Result<(), String> {
    let layout = main_static_tls_layout(headers)?;
    STATE.with(|table| {
        if table
            .main_static_tls
            .is_some_and(|current| Some(current) != layout)
        {
            return Err("main executable TLS layout changed during startup".into());
        }
        table.main_static_tls = layout;
        Ok(())
    })
}

pub(crate) fn main_static_tls_address(thread_tp: usize, offset: u64) -> Option<usize> {
    STATE.with(|table| {
        if !table.threads.contains_tp(thread_tp) {
            return None;
        }
        let (base_offset, memory_size) = table.main_static_tls?;
        let offset = usize::try_from(offset).ok()?;
        if offset > memory_size {
            return None;
        }
        let address = (thread_tp as isize)
            .checked_add(base_offset)?
            .checked_add(isize::try_from(offset).ok()?)?;
        usize::try_from(address).ok()
    })
}

pub fn publish_main(
    load_bias: u64,
    module: Option<ModuleHandle<NativeArch>>,
    generation: u64,
    loader_base: u64,
    phdr: *const u8,
    phnum: usize,
    name: &[u8],
) -> Result<MappedMemory, String> {
    if current_thread_pointer() == 0 {
        return Err("resident loader TLS is not initialized".into());
    }
    // The main image is already mapped by the kernel-selected loader. Its
    // process-local identity is the exec generation and load bias; hashing
    // the executable bytes here would only rescan the whole image.
    let mut image_id = [0; abi::IMAGE_ID_SIZE];
    image_id[0..8].copy_from_slice(&generation.to_le_bytes());
    image_id[8..16].copy_from_slice(&load_bias.to_le_bytes());
    let object_memory = MemoryObject::new(ELF_PAGE_SIZE as usize)
        .map_err(|error| format!("cannot allocate runtime descriptor: {error:?}"))?;
    let readable = object_memory
        .map_all(naos_sys::MEMORY_MAP_READ | naos_sys::MEMORY_MAP_SHARED)
        .map_err(|error| format!("cannot map runtime descriptor: {error:?}"))?;
    let mut writable = object_memory
        .map_all(
            naos_sys::MEMORY_MAP_READ | naos_sys::MEMORY_MAP_WRITE | naos_sys::MEMORY_MAP_SHARED,
        )
        .map_err(|error| format!("cannot fill runtime descriptor: {error:?}"))?;
    let loader_api = unsafe {
        readable
            .as_ptr()
            .add(offset_of!(RuntimePublication, api))
            .cast()
    };
    let lifecycle = unsafe {
        readable
            .as_ptr()
            .add(offset_of!(RuntimePublication, lifecycle))
            .cast()
    };
    let loader_first_page =
        unsafe { core::slice::from_raw_parts(loader_base as *const u8, ELF_PAGE_SIZE as usize) };
    let loader_phdr =
        program_headers(loader_first_page).ok_or("invalid resident loader program headers")?;
    let loader_info = ImageInfo::new(loader_base, loader_phdr, b"ld-naos\0");
    let phdr_bytes = unsafe { core::slice::from_raw_parts(phdr, phnum * 56) };
    let name_size = name.len().min(abi::MAX_NAME);
    let mut name_bytes = [0; abi::MAX_NAME + 1];
    name_bytes[..name_size].copy_from_slice(&name[..name_size]);
    let features = abi::FEATURE_IMAGE
        | abi::FEATURE_NAME
        | abi::FEATURE_MODULE_INFO
        | abi::FEATURE_THREAD_LIFECYCLE
        | abi::FEATURE_DYNAMIC_TLS
        | abi::FEATURE_DIAGNOSTICS;
    let publication = RuntimePublication {
        descriptor: abi::RuntimeDescriptor {
            header: abi::TableHeader::for_type::<abi::RuntimeDescriptor>(),
            required_features: 0,
            supported_features: features,
            exec_generation: generation,
            runtime_set_id: abi::BASE_RUNTIME_SET_ID,
            loader_api,
            tls_provider: ptr::null(),
            lifecycle_api: lifecycle,
            tls_layout_id: naos_sys::TLS_ABI_VERSION,
            allocator_abi: 1,
            main_image_id: image_id,
        },
        api: Api {
            header: abi::TableHeader::for_type::<Api>(),
            features,
            context: ptr::from_ref(&STATE).cast_mut().cast(),
            open_name: Some(open_name),
            open_image: Some(open_image),
            open_main: Some(open_main),
            lookup: Some(lookup),
            close: Some(close),
            address_info: Some(address_info),
            iterate_phdr: Some(iterate_phdr),
            take_error: Some(take_error),
            tls_get_addr: Some(tls_get_addr),
            dso_retain: Some(dso_retain),
            dso_release: Some(dso_release),
            diagnostics: Some(diagnostics),
        },
        lifecycle: abi::LifecycleApi {
            header: abi::TableHeader::for_type::<abi::LifecycleApi>(),
            install_path_resolver: Some(install_path_resolver),
            thread_event: Some(thread_event),
            begin_fork: Some(begin_fork),
            finish_fork: Some(finish_fork),
            install_thread_exit: Some(install_thread_exit),
        },
        name: name_bytes,
    };
    unsafe {
        writable
            .as_mut_ptr()
            .cast::<RuntimePublication>()
            .write(publication)
    };
    writable
        .unmap()
        .map_err(|error| format!("cannot protect runtime descriptor: {error:?}"))?;

    let name = unsafe {
        core::slice::from_raw_parts(
            readable.as_ptr().add(offset_of!(RuntimePublication, name)),
            name_size + 1,
        )
    };
    let main_static_tls = main_static_tls_layout(phdr_bytes)?;
    let mut main_info = ImageInfo::new(load_bias, phdr_bytes, name);
    if main_static_tls.is_some() {
        main_info = main_info.with_tls_module(1);
    }
    let key = ImageKey {
        source_domain: RESIDENT_IMAGE_DOMAIN,
        image_id,
        runtime_set: abi::BASE_RUNTIME_SET_ID,
    };
    STATE.with(|table| {
        if table.main.is_some() {
            return Err("loader runtime already published");
        }
        let Ok(Open::Load(instance)) = table.modules.open(key, 0) else {
            return Err("cannot reserve the resident main image");
        };
        let token = table
            .modules
            .publish(instance, ModuleValue::Main(main_info, module), true);
        table
            .modules
            .close(token)
            .map_err(|_| "cannot register the main image")?;
        table.main = Some(key);
        table.main_instance = Some(instance);
        table.main_static_tls = main_static_tls;
        table.loader_info = Some(loader_info);
        Ok(())
    })?;
    Ok(readable)
}

unsafe extern "C" fn open_main(context: *mut c_void, flags: u32, output: *mut Module) -> Outcome {
    let _tls = match LoaderThreadGuard::enter() {
        Ok(guard) => guard,
        Err(error) => return finish(error),
    };
    if !context_matches(context) {
        return finish(UNSUPPORTED);
    }
    if flags != abi::NOW {
        return finish(Outcome::new(Error::UnsupportedFeature, Stage::Runtime));
    }
    if output.is_null() || !output.is_aligned() {
        return finish(INVALID_ARGUMENT);
    }
    let tid = unsafe { naos_sys::_s_current_tid() };
    let result = STATE.with(|table| {
        if table.exiting || !table.threads.contains(tid) {
            return Err(UNSUPPORTED);
        }
        if table.callbacks.contains(&tid) {
            return Err(Outcome::new(Error::ReentrantOperation, Stage::Init));
        }
        let key = table.main.ok_or(UNSUPPORTED)?;
        match table.modules.open(key, 0)? {
            Open::Ready(Reference::Handle(token)) => Ok(token),
            _ => Err(UNSUPPORTED),
        }
    });
    match result {
        Ok(token) => {
            unsafe { output.write(token) };
            Outcome::OK
        }
        Err(error) => finish(error),
    }
}

unsafe extern "C" fn install_thread_exit(
    context: *mut c_void,
    register: Option<abi::ThreadExitRegister>,
) -> Outcome {
    if !context_matches(context) || register.is_none() {
        return INVALID_ARGUMENT;
    }
    let tp = current_thread_pointer();
    STATE.with(|table| {
        if !table.threads.contains_tp(tp) || table.thread_exit_register.is_some() {
            return Outcome::new(Error::Busy, Stage::Runtime);
        }
        table.thread_exit_register = register;
        Outcome::OK
    })
}

unsafe extern "C" fn install_path_resolver(
    context: *mut c_void,
    resolver: Option<abi::SnapshotPath>,
) -> Outcome {
    let _tls = match LoaderThreadGuard::enter() {
        Ok(guard) => guard,
        Err(error) => return error,
    };
    if !context_matches(context) {
        return UNSUPPORTED;
    }
    let Some(resolver) = resolver else {
        return INVALID_ARGUMENT;
    };
    STATE.with(|table| {
        // The Rust bootstrap resolver is installed before the main image is
        // mapped so DT_NEEDED entries can be loaded. Once the C CRT starts,
        // it installs mlibc's resolver for later dlopen calls; that handoff
        // replaces the bootstrap resolver rather than failing as a duplicate.
        table.path_resolver = Some(resolver);
        Outcome::OK
    })
}

unsafe extern "C" fn thread_event(context: *mut c_void, operation: u32, tp: usize) -> Outcome {
    if !context_matches(context) {
        return UNSUPPORTED;
    }
    let tid = unsafe { naos_sys::_s_current_tid() };
    // Detached mlibc threads release their TCB immediately before the NaOS
    // ThreadExit syscall. The NaOS TcbDestroy adapter reports THREAD_EXIT
    // while that TCB is still valid; the syscall adapter reports it again.
    // Once the first event removed this TID, the second event must return
    // without reading %fs:0, which now points at freed memory.
    if operation == abi::THREAD_EXIT && !STATE.with(|table| table.threads.contains(tid)) {
        return Outcome::OK;
    }
    let guard = match LoaderThreadGuard::enter() {
        Ok(guard) => guard,
        Err(error) => return finish(error),
    };
    if operation == abi::PROCESS_EXIT {
        return shutdown(tid);
    }
    let mut retired = None;
    let result = if operation == abi::THREAD_PREPARE {
        tls::prepare_thread(tp)
    } else {
        STATE.with(|table| match operation {
            abi::THREAD_START | abi::THREAD_EXIT if tp != guard.thread_pointer => {
                Err(INVALID_ARGUMENT)
            }
            abi::THREAD_START => match table.threads.start(tid, tp) {
                Ok(()) => Ok(()),
                Err(error) => {
                    if table.threads.cancel(tp).is_ok() {
                        retired = Some(table.remove_thread_tls(tp));
                    }
                    Err(error)
                }
            },
            abi::THREAD_CANCEL => {
                table.threads.cancel(tp)?;
                retired = Some(table.remove_thread_tls(tp));
                Ok(())
            }
            abi::THREAD_EXIT => {
                table.threads.leave(tid)?;
                retired = Some(table.remove_thread_tls(tp));
                if let Some(slot) = table.error_slot(tid) {
                    table.errors[slot] = None;
                }
                if let Some(slot) = table.addresses.iter_mut().find(|slot| slot.tid == tid) {
                    slot.tid = 0;
                }
                Ok(())
            }
            _ => Err(INVALID_ARGUMENT),
        })
    };
    drop(retired);
    finish(result_outcome(result))
}

fn shutdown(tid: i64) -> Outcome {
    let safe = STATE.with(|table| {
        // Process exit runs on the calling thread while other user threads may
        // still be registered. The kernel tears those threads down after the
        // exit path returns; refusing shutdown here silently skipped every
        // DSO finalizer. Reentrancy from an active loader callback remains
        // rejected because retiring that callback's module would unmap code
        // underneath it.
        if table.exiting || table.callbacks.contains(&tid) {
            return false;
        }
        table.exiting = true;
        true
    });
    if !safe {
        return Outcome::new(Error::Busy, Stage::Close);
    }
    // Reverse initialization order ensures dependents finish first. Process
    // exit ends every thread and discards the address space, so run finalizers
    // even when other threads still hold DSO references. Keep mappings present
    // until the kernel tears the process down; finalizers must not unmap code
    // that another thread may still be returning through.
    loop {
        let version = STATE.changed.load(Ordering::Acquire);
        let next = STATE.with(|table| {
            let instance = table.finalizers.last()?;
            Some((instance, table.finalizers.is_loading(instance)))
        });
        let Some((instance, loading)) = next else {
            break;
        };
        if loading {
            if wait_for_change(version).is_err() {
                return Outcome::new(Error::SystemError, Stage::Close);
            }
            continue;
        }
        let finalizer = STATE.with(|table| match table.modules.value(instance) {
            Some(ModuleValue::Shared(module)) => Some(module.exit_finalizer()),
            _ => None,
        });
        let Some(finalizer) = finalizer else {
            if wait_for_change(version).is_err() {
                return Outcome::new(Error::SystemError, Stage::Close);
            }
            continue;
        };
        STATE.with(|table| table.callbacks[instance.slot] = tid);
        finalizer.finalize();
        finalizers::drain(instance, tid, None);
        STATE.with(|table| table.callbacks[instance.slot] = 0);
    }
    Outcome::OK
}

fn result_outcome(result: Result<(), Outcome>) -> Outcome {
    match result {
        Ok(()) => Outcome::OK,
        Err(error) => error,
    }
}

unsafe extern "C" fn begin_fork(context: *mut c_void) -> Outcome {
    let _tls = match LoaderThreadGuard::enter() {
        Ok(guard) => guard,
        Err(error) => return finish(error),
    };
    if !context_matches(context) {
        return UNSUPPORTED;
    }
    let tid = unsafe { naos_sys::_s_current_tid() };
    result_outcome(STATE.with(|table| {
        let modules_quiescent = table.modules.quiescent();
        let snapshot_active = table.snapshots.iter().any(|&owner| owner != 0);
        let sole_thread = table.threads.sole_thread(tid);
        if !modules_quiescent || snapshot_active || !sole_thread {
            return Err(Outcome::new(Error::Busy, Stage::Runtime));
        }
        match table.threads.begin_fork(tid) {
            Ok(()) => Ok(()),
            Err(error) => Err(error),
        }
    }))
}

unsafe extern "C" fn finish_fork(context: *mut c_void, child: u32) -> Outcome {
    let _tls = match LoaderThreadGuard::enter() {
        Ok(guard) => guard,
        Err(error) => return finish(error),
    };
    if !context_matches(context) {
        return UNSUPPORTED;
    }
    let tid = unsafe { naos_sys::_s_current_tid() };
    result_outcome(STATE.with(|table| {
        let parent = table.threads.finish_fork(tid, child != 0)?;
        if let Some(slot) = table.error_slot(parent) {
            if let Some(error) = &mut table.errors[slot] {
                error.tid = tid;
            }
        }
        if let Some(scratch) = table.addresses.iter_mut().find(|slot| slot.tid == parent) {
            scratch.tid = tid;
        }
        Ok(())
    }))
}

unsafe extern "C" fn open_name(
    context: *mut c_void,
    name: *const u8,
    length: usize,
    flags: u32,
    output: *mut Module,
) -> Outcome {
    let _tls = match LoaderThreadGuard::enter() {
        Ok(guard) => guard,
        Err(error) => return finish(error),
    };
    if !context_matches(context) {
        return finish(UNSUPPORTED);
    }
    if flags != abi::NOW {
        return finish(Outcome::new(Error::UnsupportedFeature, Stage::Source));
    }
    if name.is_null()
        || length == 0
        || length > abi::MAX_NAME
        || output.is_null()
        || !output.is_aligned()
    {
        return finish(Outcome::new(Error::InvalidArgument, Stage::Source));
    }
    let name = unsafe { core::slice::from_raw_parts(name, length) };
    if name.contains(&0) {
        return finish(Outcome::new(Error::InvalidArgument, Stage::Source));
    }
    let tid = unsafe { naos_sys::_s_current_tid() };
    let resolver = STATE.with(|table| {
        if !table.threads.contains(tid) {
            return Err(UNSUPPORTED);
        }
        if table.callbacks.contains(&tid) {
            return Err(Outcome::new(Error::ReentrantOperation, Stage::Init));
        }
        table.path_resolver.ok_or(UNSUPPORTED)
    });
    let resolver = match resolver {
        Ok(resolver) => resolver,
        Err(error) => return finish(error),
    };
    retry_release();
    let mut handle = naos_sys::HANDLE_INVALID;
    let mut source_identity = naos_sys::loader::SourceIdentity::default();
    let error = with_application_tls(|| unsafe {
        resolver(name.as_ptr(), name.len(), &mut handle, &mut source_identity)
    });
    if error != Outcome::OK {
        return finish(error);
    }
    let handle = unsafe { naos_idl::OwnedHandle::from_raw(handle) };
    let result = verified_snapshot(&handle, source_identity);
    let result = result.and_then(|source| open_verified(source, tid, name));
    match result {
        Ok(token) => {
            unsafe { output.write(token) };
            Outcome::OK
        }
        Err(error) => finish(error),
    }
}

pub(super) fn verified_snapshot(
    handle: &naos_idl::OwnedHandle,
    identity: naos_sys::loader::SourceIdentity,
) -> Result<VerifiedImage, Outcome> {
    if identity.reserved != 0 {
        return Err(Outcome::new(Error::InvalidArgument, Stage::Source));
    }
    match identity.kind {
        naos_sys::loader::SOURCE_SYSTEM_OBJECT
            if identity.device == 0 && identity.inode == 0 && identity.generation == 0 =>
        {
            VerifiedImage::from_system_snapshot(handle)
        }
        naos_sys::loader::SOURCE_FILESYSTEM_FILE => {
            if identity.device == 0 || identity.inode == 0 || identity.generation == 0 {
                return Err(Outcome::new(Error::InvalidArgument, Stage::Source));
            }
            VerifiedImage::from_path_snapshot(
                handle,
                identity.device,
                identity.inode,
                identity.generation,
            )
        }
        _ => Err(Outcome::new(Error::AccessDenied, Stage::Source)),
    }
}

unsafe extern "C" fn open_image(
    context: *mut c_void,
    image: *const abi::Image,
    flags: u32,
    output: *mut Module,
) -> Outcome {
    let _tls = match LoaderThreadGuard::enter() {
        Ok(guard) => guard,
        Err(error) => return finish(error),
    };
    if !context_matches(context) {
        return finish(UNSUPPORTED);
    }
    if flags != abi::NOW {
        return finish(Outcome::new(Error::UnsupportedFeature, Stage::Runtime));
    }
    if image.is_null()
        || !image.is_aligned()
        || output.is_null()
        || !output.is_aligned()
        || unsafe { image.cast::<u32>().read() } < size_of::<abi::Image>() as u32
    {
        return finish(Outcome::new(Error::InvalidArgument, Stage::Source));
    }
    let tid = unsafe { naos_sys::_s_current_tid() };
    if !STATE.with(|table| table.threads.contains(tid)) {
        return finish(UNSUPPORTED);
    }
    if STATE.with(|table| table.callbacks.contains(&tid)) {
        return finish(Outcome::new(Error::ReentrantOperation, Stage::Init));
    }
    retry_release();
    let result = VerifiedImage::new(unsafe { &*image })
        .and_then(|source| open_verified(source, tid, b"<sealed ELF>"));
    match result {
        Ok(token) => {
            unsafe { output.write(token) };
            Outcome::OK
        }
        Err(error) => finish(error),
    }
}

fn open_verified(source: VerifiedImage, tid: i64, name: &[u8]) -> Result<Module, Outcome> {
    if STATE.with(|table| table.exiting) {
        return Err(UNSUPPORTED);
    }
    match open_verified_inner(&source, tid, name, None, true, true)? {
        Reference::Handle(token) => Ok(token),
        Reference::Dependency(_) => unreachable!(),
    }
}

fn open_verified_inner(
    source: &VerifiedImage,
    tid: i64,
    name: &[u8],
    plan: Option<&dependencies::Plan>,
    top_level: bool,
    initialize_root: bool,
) -> Result<Reference, Outcome> {
    let transaction_root = top_level;
    let key = ImageKey {
        source_domain: source.source_domain(),
        image_id: source.id(),
        runtime_set: abi::BASE_RUNTIME_SET_ID,
    };
    let request = if top_level {
        Request::Handle
    } else {
        Request::Dependency
    };
    let decision = loop {
        let version = STATE.changed.load(Ordering::Acquire);
        source.revalidate()?;
        let decision =
            STATE.with(|table| table.modules.acquire(key, tid, source.soname(), request))?;
        if decision != Open::Retiring {
            break decision;
        }
        wait_for_change(version)?;
    };
    match decision {
        Open::Retiring => unreachable!("retirement was awaited before opening"),
        Open::Ready(token) => Ok(token),
        Open::Wait(instance) => wait_for_open(instance, source, tid, request),
        Open::Load(instance) => {
            let prepared;
            let plan = match plan {
                Some(plan) => plan,
                None => {
                    prepared = dependencies::Plan::prepare(source)
                        .inspect_err(|error| fail_open(instance, *error, None))?;
                    &prepared
                }
            };
            let needed_names = match source.needed_names() {
                Ok(names) => names,
                Err(error) => {
                    fail_open(instance, error, None);
                    return Err(error);
                }
            };
            let mut dependencies = dependency_buffer(needed_names.len())
                .inspect_err(|error| fail_open(instance, *error, None))?;
            for &dependency_name in &needed_names {
                let dependency = match plan.get(dependency_name).and_then(|child| {
                    open_verified_inner(child, tid, dependency_name, Some(plan), false, false)
                }) {
                    Ok(Reference::Dependency(instance)) => instance,
                    Ok(Reference::Handle(_)) => unreachable!(),
                    Err(error) => {
                        rollback_open(instance, error, None, dependencies, tid);
                        return Err(error);
                    }
                };
                dependencies.push(dependency);
            }
            // These private dependency references keep the complete imported
            // closures alive until rollback or final release of the root.
            let sources = match elf_dependencies(&dependencies) {
                Ok(sources) => sources,
                Err(error) => {
                    rollback_open(instance, error, None, dependencies, tid);
                    return Err(error);
                }
            };
            let mut module = match source.load(name, sources, &needed_names) {
                Ok(module) => module,
                Err((error, reservation)) => {
                    rollback_open(instance, error, reservation, dependencies, tid);
                    return Err(error);
                }
            };
            module.set_dependencies(dependencies);
            if let Err(error) = source.revalidate() {
                rollback_module(instance, error, module, tid);
                return Err(error);
            }
            STATE.with(|table| {
                table
                    .modules
                    .set_reserved_bytes(instance, module.reservation.reserved_length());
                table.finalizers.begin(instance, module.info());
            });
            let initialized = if transaction_root && initialize_root {
                initialize_dependencies(module.dependencies(), tid)
            } else {
                Ok(())
            }
            .and_then(|()| {
                if initialize_root {
                    with_callbacks(instance, tid, || module.init())
                } else {
                    Ok(())
                }
            });
            if let Err(error) = initialized.and_then(|()| source.revalidate()) {
                let mut module = Some(module);
                let retained_for_tls = STATE.with(|table| {
                    // Stop new pins before checking whether rollback can
                    // finalize the object immediately.
                    table.finalizers.stop_loading(instance);
                    if table.modules.loading_pin_count(instance) == 0 {
                        return false;
                    }
                    if let Some(tls) = module.as_ref().and_then(|module| module.tls_module()) {
                        table.stop_tls_module(tls);
                    }
                    table.modules.fail(
                        instance,
                        error,
                        Some(ModuleValue::Shared(module.take().unwrap())),
                    );
                    true
                });
                if retained_for_tls {
                    STATE.notify();
                    return Err(error);
                }
                let module = module.expect("unpinned failed module remains available");
                if let Some(tls) = module.tls_module() {
                    STATE.with(|table| table.stop_tls_module(tls));
                }
                finalize_module(instance, tid, &module);
                rollback_module(instance, error, module, tid);
                return Err(error);
            }
            let token = STATE.with(|table| {
                table.finalizers.stop_loading(instance);
                table
                    .modules
                    .publish_as(instance, ModuleValue::Shared(module), false, request)
            });
            STATE.notify();
            Ok(token)
        }
    }
}

fn initialize_dependencies(roots: &[Instance], tid: i64) -> Result<(), Outcome> {
    let mut visited = dependency_buffer::<Instance>(MODULE_LIMIT)?;
    let mut order = dependency_buffer::<(Instance, ModuleInitializer)>(MODULE_LIMIT)?;
    for &root in roots {
        collect_dependency_initializers(root, &mut visited, &mut order)?;
    }
    for (instance, initializer) in order {
        with_callbacks(instance, tid, || initializer.initialize())?;
    }
    Ok(())
}

fn collect_dependency_initializers(
    instance: Instance,
    visited: &mut Vec<Instance>,
    order: &mut Vec<(Instance, ModuleInitializer)>,
) -> Result<(), Outcome> {
    if visited.contains(&instance) {
        return Ok(());
    }
    if visited.len() == MODULE_LIMIT {
        return Err(Outcome::new(Error::LimitExceeded, Stage::Dependencies));
    }
    visited.push(instance);
    let (children, initializer) = STATE.with(|table| {
        let Some(ModuleValue::Shared(module)) = table.modules.value(instance) else {
            return Err(Outcome::new(Error::MissingDependency, Stage::Dependencies));
        };
        let mut children = dependency_buffer(module.dependencies().len())?;
        children.extend_from_slice(module.dependencies());
        Ok((children, module.initializer()))
    })?;
    for child in children {
        collect_dependency_initializers(child, visited, order)?;
    }
    order.push((instance, initializer));
    Ok(())
}

fn rollback_module(instance: Instance, error: Outcome, mut module: SharedModule, tid: i64) {
    let dependencies = module.take_dependencies();
    let reservation = module
        .reservation
        .release()
        .err()
        .map(|_| module.reservation);
    rollback_open(instance, error, reservation, dependencies, tid);
}

fn rollback_open(
    instance: Instance,
    error: Outcome,
    reservation: Option<ImageReservation>,
    dependencies: Vec<Instance>,
    tid: i64,
) {
    // Preserve dependencies until all stale mappings have been released,
    // including failures returned directly by the ELF mapping backend.
    let pending = if let Some(reservation) = reservation {
        Some(ModuleValue::Cleanup(Cleanup {
            reservation,
            dependencies,
        }))
    } else {
        release_dependencies(dependencies, tid);
        None
    };
    fail_open(instance, error, pending);
}

fn fail_open(instance: Instance, error: Outcome, unreleased: Option<ModuleValue>) {
    STATE.with(|table| {
        let bytes = match &unreleased {
            Some(ModuleValue::Cleanup(cleanup)) => cleanup.reservation.reserved_length(),
            _ => 0,
        };
        table.modules.set_reserved_bytes(instance, bytes);
        table.modules.fail(instance, error, unreleased)
    });
    STATE.notify();
}

fn dependency_buffer<T>(capacity: usize) -> Result<Vec<T>, Outcome> {
    let mut values = Vec::new();
    values
        .try_reserve_exact(capacity)
        .map_err(|_| Outcome::new(Error::OutOfMemory, Stage::Dependencies))?;
    Ok(values)
}

fn elf_dependencies(roots: &[Instance]) -> Result<Vec<ElfDependency>, Outcome> {
    let mut result = dependency_buffer(roots.len())?;
    STATE.with(|table| {
        for &instance in roots {
            let Some(ModuleValue::Shared(module)) = table.modules.value(instance) else {
                return Err(Outcome::new(Error::MissingDependency, Stage::Dependencies));
            };
            result.push(module.dependency());
        }
        Ok(result)
    })
}

fn pin_dependency_scope(
    roots: impl IntoIterator<Item = Reference>,
) -> Result<(Vec<Instance>, Vec<Option<ModuleHandle<NativeArch>>>), Outcome> {
    let mut queue = dependency_buffer(MODULE_LIMIT)?;
    for root in roots {
        if !queue.contains(&root) {
            if queue.len() == MODULE_LIMIT {
                return Err(Outcome::new(Error::LimitExceeded, Stage::Dependencies));
            }
            queue.push(root);
        }
    }
    let mut instances = dependency_buffer(MODULE_LIMIT)?;
    let mut elf_handles = Vec::new();
    elf_handles
        .try_reserve_exact(MODULE_LIMIT)
        .map_err(|_| Outcome::new(Error::OutOfMemory, Stage::Dependencies))?;
    let mut cursor = 0;
    while cursor < queue.len() {
        let reference = queue[cursor];
        cursor += 1;
        let pinned = STATE.with(|table| {
            let instance = match reference {
                Reference::Handle(token) => table.modules.pin_handle(token)?,
                Reference::Dependency(instance) => {
                    table.modules.pin(instance)?;
                    instance
                }
            };
            let Some(value) = table.modules.value(instance) else {
                table.modules.unpin(instance);
                return Err(Outcome::new(Error::InvalidHandle, Stage::Dependencies));
            };
            let elf_handle = value.elf_handle();
            let mut children = [instance; MODULE_LIMIT];
            let count = match value {
                ModuleValue::Shared(module) => {
                    let count = module.dependencies().len().min(children.len());
                    children[..count].copy_from_slice(&module.dependencies()[..count]);
                    count
                }
                _ => 0,
            };
            Ok((instance, children, count, elf_handle))
        });
        let (instance, children, child_count, elf_handle) = match pinned {
            Ok(result) => result,
            Err(error) => {
                unpin_instances(instances, unsafe { naos_sys::_s_current_tid() });
                return Err(error);
            }
        };
        instances.push(instance);
        elf_handles.push(elf_handle);
        for child in &children[..child_count] {
            let child = Reference::Dependency(*child);
            if !queue.contains(&child) {
                if queue.len() == MODULE_LIMIT {
                    unpin_instances(instances, unsafe { naos_sys::_s_current_tid() });
                    return Err(Outcome::new(Error::LimitExceeded, Stage::Dependencies));
                }
                queue.push(child);
            }
        }
    }
    Ok((instances, elf_handles))
}

fn unpin_instances(instances: Vec<Instance>, tid: i64) {
    for instance in instances.into_iter().rev() {
        if let Some(instance) = STATE.with(|table| table.modules.unpin(instance)) {
            retire(instance, tid);
        }
    }
}

fn release_dependencies(dependencies: Vec<Instance>, tid: i64) {
    for dependency in dependencies.into_iter().rev() {
        if let Some(instance) = STATE.with(|table| table.modules.release_dependency(dependency)) {
            retire(instance, tid);
        }
    }
}

fn wait_for_open(
    instance: Instance,
    source: &VerifiedImage,
    tid: i64,
    request: Request,
) -> Result<Reference, Outcome> {
    loop {
        let version = STATE.changed.load(Ordering::Acquire);
        if let Err(error) = source.revalidate() {
            abandon_wait(instance, tid);
            return Err(error);
        }
        match STATE.with(|table| table.modules.claim_waiter(instance, request)) {
            Wait::Ready(token) => return Ok(token),
            Wait::Failed(error) => return Err(error),
            Wait::FailedRetiring(error, instance) => {
                retire(instance, tid);
                return Err(error);
            }
            Wait::Pending => {}
        }
        if let Err(error) = wait_for_change(version) {
            abandon_wait(instance, tid);
            return Err(error);
        }
    }
}

fn wait_for_change(version: i32) -> Result<(), Outcome> {
    let status =
        unsafe { naos_sys::_s_futex(STATE.changed.as_ptr(), FUTEX_WAIT, version, ptr::null()) };
    if status == 0 || status == EAGAIN {
        Ok(())
    } else {
        Err(Outcome::new(Error::Busy, Stage::Dependencies))
    }
}

fn abandon_wait(instance: Instance, tid: i64) {
    if let Some(instance) = STATE.with(|table| table.modules.cancel_waiter(instance, tid)) {
        retire(instance, tid);
    }
}

fn with_callbacks<T>(instance: Instance, tid: i64, callback: impl FnOnce() -> T) -> T {
    STATE.with(|table| table.callbacks[instance.slot] = tid);
    let result = callback();
    STATE.with(|table| table.callbacks[instance.slot] = 0);
    result
}

fn finalize_module(instance: Instance, tid: i64, module: &SharedModule) {
    STATE.with(|table| table.callbacks[instance.slot] = tid);
    module.fini();
    finalizers::drain(instance, tid, None);
    STATE.with(|table| table.callbacks[instance.slot] = 0);
}

fn release_image(reservation: &mut ImageReservation) -> Result<(), MemoryError> {
    #[cfg(feature = "smoke-faults")]
    if faults::take(Stage::Release) {
        return Err(MemoryError::Io);
    }
    reservation.release()
}

fn retire(instance: Instance, tid: i64) {
    if STATE.with(|table| table.exiting) {
        return;
    }
    let value = STATE.with(|table| table.modules.take_retiring(instance));
    let Some(ModuleValue::Shared(mut module)) = value else {
        return;
    };
    if let Some(tls) = module.tls_module() {
        STATE.with(|table| table.stop_tls_module(tls));
    }
    finalize_module(instance, tid, &module);
    let mut dependencies = module.take_dependencies();
    let pending = match release_image(&mut module.reservation) {
        Ok(()) => None,
        Err(error) => {
            finish(memory_error(error, Stage::Release));
            Some(ModuleValue::Cleanup(Cleanup {
                reservation: module.reservation,
                dependencies: core::mem::take(&mut dependencies),
            }))
        }
    };
    let released = pending.is_none();
    STATE.with(|table| table.modules.released(instance, pending));
    if released {
        release_dependencies(dependencies, tid);
    }
    STATE.notify();
}

fn retry_release() {
    let work = STATE.with(|table| {
        let work = table.modules.retry_release(table.next_release)?;
        table.next_release = (work.0.slot + 1) % MODULE_LIMIT;
        Some(work)
    });
    let Some((instance, ModuleValue::Cleanup(mut cleanup))) = work else {
        return;
    };
    match cleanup.reservation.release() {
        Ok(()) => {
            STATE.with(|table| table.modules.released(instance, None));
            release_dependencies(cleanup.dependencies, unsafe { naos_sys::_s_current_tid() });
        }
        Err(_) => STATE.with(|table| {
            table
                .modules
                .released(instance, Some(ModuleValue::Cleanup(cleanup)))
        }),
    }
    STATE.notify();
}

unsafe extern "C" fn lookup(
    context: *mut c_void,
    token: Module,
    name: *const u8,
    length: usize,
    output: *mut usize,
) -> Outcome {
    let _tls = match LoaderThreadGuard::enter() {
        Ok(guard) => guard,
        Err(error) => return finish(error),
    };
    if !context_matches(context) {
        return finish(UNSUPPORTED);
    }
    if name.is_null()
        || length == 0
        || length > abi::MAX_NAME
        || output.is_null()
        || !output.is_aligned()
    {
        return finish(INVALID_ARGUMENT);
    }
    let name = unsafe { core::slice::from_raw_parts(name, length) };
    if name.contains(&0) {
        return finish(INVALID_ARGUMENT);
    }
    let tid = unsafe { naos_sys::_s_current_tid() };
    if !STATE.with(|table| table.threads.contains(tid)) {
        return finish(UNSUPPORTED);
    }
    let (instances, elf_handles) = match pin_dependency_scope([Reference::Handle(token)]) {
        Ok(scope) => scope,
        Err(error) => return finish(error),
    };
    if instances.len() != elf_handles.len() {
        unpin_instances(instances, tid);
        return finish(Outcome::new(Error::MissingDependency, Stage::Lookup));
    }
    let mut address = None;
    let mut lookup_failed = false;
    for module in elf_handles.iter().flatten() {
        let result = unsafe { module.get::<u8>(name) };
        match result {
            Ok(Some(symbol)) => {
                address = Some(symbol.into_raw() as usize);
                break;
            }
            Ok(None) => {}
            Err(_) => {
                lookup_failed = true;
                break;
            }
        }
    }
    unpin_instances(instances, tid);
    match address {
        Some(address) => {
            unsafe { output.write(address) };
            Outcome::OK
        }
        None if lookup_failed => finish(Outcome::new(Error::InvalidElf, Stage::Lookup)),
        None => finish(Outcome::new(Error::UnresolvedSymbol, Stage::Lookup)),
    }
}

unsafe extern "C" fn tls_get_addr(
    context: *mut c_void,
    module: u64,
    offset: u64,
    thread_tp: usize,
    output: *mut usize,
) -> Outcome {
    let _tls = match LoaderThreadGuard::enter() {
        Ok(guard) => guard,
        Err(error) => return finish(error),
    };
    if !context_matches(context)
        || output.is_null()
        || !output.is_aligned()
        || module == 0
        || thread_tp == 0
    {
        return finish(INVALID_ARGUMENT);
    }
    const TLS_MODULE_PREFIX: u64 = 1 << 63;
    let address = STATE.with(|table| {
        if !table.threads.contains_tp(thread_tp) {
            return None;
        }
        if module == 1 || module == (TLS_MODULE_PREFIX | 1) {
            let (base_offset, memory_size) = table.main_static_tls?;
            let offset = usize::try_from(offset).ok()?;
            if offset > memory_size {
                return None;
            }
            let address = (thread_tp as isize)
                .checked_add(base_offset)?
                .checked_add(isize::try_from(offset).ok()?)?;
            return usize::try_from(address).ok();
        }
        let token = if module & TLS_MODULE_PREFIX == 0 {
            TLS_MODULE_PREFIX | module
        } else {
            module
        };
        table.tls_address(thread_tp, token, offset)
    });
    match address {
        Some(address) => {
            unsafe { output.write(address) };
            Outcome::OK
        }
        None => finish(Outcome::new(Error::InvalidArgument, Stage::Tls)),
    }
}

unsafe extern "C" fn dso_retain(context: *mut c_void, address: usize, output: *mut u64) -> Outcome {
    let _tls = match LoaderThreadGuard::enter() {
        Ok(guard) => guard,
        Err(error) => return finish(error),
    };
    if !context_matches(context) || output.is_null() || !output.is_aligned() {
        return finish(INVALID_ARGUMENT);
    }
    let cookie = if address == 0 {
        None
    } else {
        STATE.with(|table| {
            table
                .modules
                .pin_matching(|module| module.contains_address(address))
                .or_else(|| {
                    let instance = table.finalizers.loading_instance(address)?;
                    table.modules.pin_loading(instance).ok()
                })
        })
    };
    match cookie {
        Some(cookie) => {
            unsafe { output.write(cookie) };
            Outcome::OK
        }
        None => finish(Outcome::new(Error::InvalidArgument, Stage::Close)),
    }
}

unsafe extern "C" fn dso_release(context: *mut c_void, cookie: u64) -> Outcome {
    let _tls = match LoaderThreadGuard::enter() {
        Ok(guard) => guard,
        Err(error) => return finish(error),
    };
    if !context_matches(context) {
        return finish(UNSUPPORTED);
    }
    if cookie == 0 {
        return Outcome::OK;
    }
    let tid = unsafe { naos_sys::_s_current_tid() };
    match STATE.with(|table| table.modules.release_cookie(cookie)) {
        CookieRelease::Retained => Outcome::OK,
        CookieRelease::Retired(instance) => {
            retire(instance, tid);
            Outcome::OK
        }
        CookieRelease::Invalid => finish(Outcome::new(Error::InvalidArgument, Stage::Close)),
    }
}

unsafe extern "C" fn close(context: *mut c_void, token: Module) -> Outcome {
    let _tls = match LoaderThreadGuard::enter() {
        Ok(guard) => guard,
        Err(error) => return finish(error),
    };
    if !context_matches(context) {
        return finish(UNSUPPORTED);
    }
    let tid = unsafe { naos_sys::_s_current_tid() };
    if !STATE.with(|table| table.threads.contains(tid)) {
        return finish(UNSUPPORTED);
    }
    if STATE.with(|table| table.callbacks.contains(&tid)) {
        return finish(Outcome::new(Error::ReentrantOperation, Stage::Close));
    }
    retry_release();
    match STATE.with(|table| table.modules.close(token)) {
        Ok(instance) => {
            if let Some(instance) = instance {
                retire(instance, tid);
            }
            Outcome::OK
        }
        Err(error) => finish(error),
    }
}

unsafe extern "C" fn diagnostics(
    context: *mut c_void,
    stats: *mut abi::Stats,
    rows: *mut abi::ModuleInfo,
    capacity: usize,
) -> Outcome {
    let _tls = match LoaderThreadGuard::enter() {
        Ok(guard) => guard,
        Err(error) => return finish(error),
    };
    if !context_matches(context)
        || stats.is_null()
        || !stats.is_aligned()
        || (capacity != 0 && (rows.is_null() || !rows.is_aligned()))
    {
        return finish(Outcome::new(Error::InvalidArgument, Stage::Snapshot));
    }
    // Do not touch caller memory or run application callbacks under STATE.
    let mut copy = [abi::ModuleInfo::default(); MODULE_LIMIT];
    let summary = STATE.with(|table| {
        let mut count = 0;
        for row in table.modules.diagnostics() {
            copy[count] = row;
            count += 1;
        }
        let mut summary = tls::stats();
        summary.module_count = count as u64;
        summary
    });
    unsafe { stats.write(summary) };
    let count = summary.module_count as usize;
    if count > capacity {
        return finish(Outcome::new(Error::BufferTooSmall, Stage::Snapshot));
    }
    if count != 0 {
        unsafe { ptr::copy_nonoverlapping(copy.as_ptr(), rows, count) };
    }
    Outcome::OK
}

struct Snapshot {
    instances: [Option<Instance>; MODULE_LIMIT],
    length: usize,
    slot: usize,
    tid: i64,
    adds: u64,
    subs: u64,
    loader: ImageInfo,
}

impl Snapshot {
    fn new() -> Result<Self, Outcome> {
        const LIMIT: Outcome = Outcome::new(Error::LimitExceeded, Stage::Snapshot);
        let tid = unsafe { naos_sys::_s_current_tid() };
        let mut instances = [None; MODULE_LIMIT];
        STATE.with(|table| {
            if !table.threads.contains(tid) {
                return Err(UNSUPPORTED);
            }
            let loader = table.loader_info.ok_or(UNSUPPORTED)?;
            if table
                .snapshots
                .iter()
                .filter(|&&owner| owner == tid)
                .count()
                >= MAX_SNAPSHOT_DEPTH
            {
                return Err(LIMIT);
            }
            let slot = table
                .snapshots
                .iter()
                .position(|&owner| owner == 0)
                .ok_or(LIMIT)?;
            let (length, adds, subs) = table.modules.pin_snapshot(&mut instances)?;
            table.snapshots[slot] = tid;
            Ok(Self {
                instances,
                length,
                slot,
                tid,
                adds: adds.saturating_add(1),
                subs,
                loader,
            })
        })
    }

    fn instances(&self) -> impl Iterator<Item = Instance> + '_ {
        self.instances[..self.length].iter().flatten().copied()
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        for instance in self.instances() {
            if let Some(instance) = STATE.with(|table| table.modules.unpin(instance)) {
                retire(instance, self.tid);
            }
        }
        STATE.with(|table| table.snapshots[self.slot] = 0);
    }
}

unsafe extern "C" fn iterate_phdr(
    context: *mut c_void,
    callback: Option<abi::PhdrCallback>,
    data: *mut c_void,
    result: *mut i32,
) -> Outcome {
    let _tls = match LoaderThreadGuard::enter() {
        Ok(guard) => guard,
        Err(error) => return finish(error),
    };
    if !context_matches(context) {
        return finish(UNSUPPORTED);
    }
    let Some(callback) = callback else {
        return finish(INVALID_ARGUMENT);
    };
    if result.is_null() || !result.is_aligned() {
        return finish(INVALID_ARGUMENT);
    }
    let snapshot = match Snapshot::new() {
        Ok(snapshot) => snapshot,
        Err(error) => return finish(error),
    };
    let call = |info: ImageInfo| {
        let tls_address = STATE.with(|table| {
            if info.tls_module() == 0 {
                None
            } else {
                table.tls_address(_tls.thread_pointer, info.tls_module(), 0)
            }
        });
        let phdr = info.phdr(
            snapshot.adds,
            snapshot.subs,
            tls_address.unwrap_or_default() as *mut c_void,
        );
        with_application_tls(|| unsafe { callback(&phdr, data) })
    };
    let mut code = 0;
    for (index, instance) in snapshot.instances().enumerate() {
        let info = STATE.with(|table| table.modules.value(instance).and_then(ModuleValue::info));
        if let Some(info) = info {
            code = call(info);
            if code != 0 {
                break;
            }
        }
        if index == 0 {
            code = call(snapshot.loader);
            if code != 0 {
                break;
            }
        }
    }
    drop(snapshot);
    unsafe { result.write(code) };
    Outcome::OK
}

unsafe extern "C" fn address_info(
    context: *mut c_void,
    address: usize,
    result: *mut abi::Address,
) -> Outcome {
    let _tls = match LoaderThreadGuard::enter() {
        Ok(guard) => guard,
        Err(error) => return finish(error),
    };
    if !context_matches(context) {
        return finish(UNSUPPORTED);
    }
    if result.is_null()
        || !result.is_aligned()
        || unsafe { result.cast::<u32>().read() } < size_of::<abi::Address>() as u32
    {
        return finish(INVALID_ARGUMENT);
    }
    let snapshot = match Snapshot::new() {
        Ok(snapshot) => snapshot,
        Err(error) => return finish(error),
    };
    let mut output = abi::Address {
        struct_size: size_of::<abi::Address>() as u32,
        reserved: 0,
        image_name: ptr::null(),
        image_base: 0,
        symbol_name: ptr::null(),
        symbol_address: 0,
    };
    let mut match_info = None;
    let mut symbol_name = [0; abi::MAX_NAME + 1];
    let mut symbol_address = 0;
    let mut has_symbol = false;
    for instance in snapshot.instances() {
        let view = STATE.with(|table| {
            let value = table.modules.value(instance)?;
            let info = value.info()?;
            Some((info, value.elf_handle()))
        });
        if let Some((info, module)) = view {
            if !info.contains(address as u64) {
                continue;
            }
            match_info = Some(info);
            if let Some(module) = module
                && let Some((name, start)) = symbol_containing_address(&module, address as u64)
                && name.len() <= abi::MAX_NAME
            {
                symbol_name[..name.len()].copy_from_slice(name);
                symbol_address = start as usize;
                has_symbol = true;
            }
            break;
        }
    }
    if match_info.is_none() && snapshot.loader.contains(address as u64) {
        match_info = Some(snapshot.loader);
    }
    let tid = snapshot.tid;
    let mut image_name = [0; abi::MAX_NAME + 1];
    let found = if let Some(info) = match_info {
        let name = unsafe { info.name() };
        image_name[..name.len()].copy_from_slice(name);
        output.image_base = info.base() as usize;
        if has_symbol {
            output.symbol_address = symbol_address;
        }
        true
    } else {
        false
    };
    // All accessible strings have been copied. Finishing the pin may run
    // finalizers, which can call dladdr on this thread in their own right.
    drop(snapshot);
    if found {
        let saved = STATE.with(|table| {
            let slot = table
                .addresses
                .iter()
                .position(|entry| entry.tid == tid)
                .or_else(|| table.addresses.iter().position(|entry| entry.tid == 0));
            let Some(slot) = slot else { return false };
            let scratch = &mut table.addresses[slot];
            scratch.tid = tid;
            scratch.image_name = image_name;
            output.image_name = scratch.image_name.as_ptr().cast();
            if has_symbol {
                scratch.symbol_name = symbol_name;
                output.symbol_name = scratch.symbol_name.as_ptr().cast();
            }
            true
        });
        if !saved {
            return finish(Outcome::new(Error::LimitExceeded, Stage::Snapshot));
        }
    }
    unsafe { result.write(output) };
    Outcome::OK
}

fn symbol_containing_address<'a>(
    module: &'a ModuleHandle<NativeArch>,
    address: u64,
) -> Option<(&'a [u8], u64)> {
    let mut closest = None;
    module.exports().for_each(&mut |symbol| {
        if !symbol.is_exported()
            || !matches!(symbol.bind(), ElfSymbolBind::GLOBAL | ElfSymbolBind::WEAK)
            || matches!(
                symbol.symbol_type(),
                ElfSymbolType::TLS | ElfSymbolType::GNU_IFUNC
            )
        {
            return;
        }
        let Ok(start) = module.resolve_symbol(symbol) else {
            return;
        };
        let start = start.get() as u64;
        let size = (symbol.st_size() as u64).max(1);
        if !address
            .checked_sub(start)
            .is_some_and(|offset| offset < size)
            || closest.is_some_and(|(_, previous)| start <= previous)
        {
            return;
        }
        let Some(name) = module.exports().symbol_name(symbol) else {
            return;
        };
        if !name.to_bytes().is_empty() {
            closest = Some((name.to_bytes(), start));
        }
    });
    closest
}

unsafe extern "C" fn take_error(
    context: *mut c_void,
    buffer: *mut u8,
    capacity: usize,
    needed: *mut usize,
) -> Outcome {
    let _tls = match LoaderThreadGuard::enter() {
        Ok(guard) => guard,
        Err(error) => return error,
    };
    if !context_matches(context) {
        return UNSUPPORTED;
    }
    if needed.is_null() || !needed.is_aligned() || (buffer.is_null() && capacity != 0) {
        return INVALID_ARGUMENT;
    }
    let tid = unsafe { naos_sys::_s_current_tid() };
    let result = STATE.with(|table| {
        let index = table.error_slot(tid)?;
        let error = table.errors[index]?.outcome;
        let message = error_text(error);
        if capacity >= message.len() {
            table.errors[index] = None;
        }
        Some(message)
    });
    let Some(message) = result else {
        unsafe { needed.write(0) };
        return Outcome::OK;
    };
    unsafe { needed.write(message.len()) };
    if capacity < message.len() {
        return Outcome::new(Error::BufferTooSmall, Stage::Runtime);
    }
    unsafe { ptr::copy_nonoverlapping(message.as_ptr(), buffer, message.len()) };
    Outcome::OK
}

fn error_text(outcome: Outcome) -> &'static [u8] {
    match outcome.error {
        value if value == Error::InvalidHandle as u32 => b"invalid module handle\0",
        value if value == Error::UnresolvedSymbol as u32 => b"symbol not found\0",
        value if value == Error::AccessDenied as u32 => b"image source denied\0",
        value if value == Error::DependencyCycle as u32 => b"cyclic ELF dependency\0",
        value if value == Error::MissingDependency as u32 => b"library or dependency not found\0",
        value if value == Error::ReentrantOperation as u32 => b"loader mutation from a callback\0",
        value if value == Error::Busy as u32 => b"loader operation is busy\0",
        value if value == Error::IdentityConflict as u32 => {
            b"library identity conflicts with a loaded SONAME\0"
        }
        value if value == Error::InvalidArgument as u32 => b"invalid loader argument\0",
        value if value == Error::UnsupportedFeature as u32 => b"unsupported loader feature\0",
        value if value == Error::LimitExceeded as u32 => b"loader limit exceeded\0",
        value if value == Error::InvalidElf as u32 => match outcome.stage {
            stage if stage == Stage::Parse as u32 => b"invalid ELF metadata while parsing\0",
            stage if stage == Stage::Dependencies as u32 => b"invalid ELF dependency metadata\0",
            stage if stage == Stage::Relocate as u32 => b"invalid ELF relocation metadata\0",
            stage if stage == Stage::Protect as u32 => b"invalid ELF protection metadata\0",
            stage if stage == Stage::Init as u32 => b"invalid ELF initializer metadata\0",
            _ => b"invalid ELF metadata\0",
        },
        _ => b"unsupported loader runtime\0",
    }
}

const _: () = assert!(size_of::<RuntimePublication>() <= ELF_PAGE_SIZE as usize);

/// Startup record placed in a target-writable AddressRegion for a managed
/// auxiliary attach thread. The first 4 u64 fields are populated atomically by
/// the kernel in ManagedThread.start() with target-local capability handles.
#[repr(C)]
pub struct AttachStartV1 {
    pub agent_module: u64,
    pub bpf_object: u64,
    pub event_reader: u64,
    pub result_channel: u64,
    pub version: u32,
    pub size: u32,
    pub agent_size: u64,
    pub bpf_size: u64,
    pub section_len: u32,
    pub flags: u32,
    pub section: [u8; 64],
}

type AgentEntryFn = unsafe extern "C" fn(*const AttachStartV1) -> i32;

/// Exported entry point for a managed auxiliary attach thread.
/// Kernel installs TP (FS_BASE) and aligns the auxiliary stack before entering here.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __naos_loader_attach_entry(args: *const AttachStartV1) -> ! {
    let rc = unsafe { run_attach_impl(args) };
    unsafe { naos_sys::_s_exit_thread(rc) }
}

unsafe fn run_attach_impl(args: *const AttachStartV1) -> i64 {
    if args.is_null() || !args.is_aligned() {
        return -1;
    }
    let start = unsafe { &*args };
    if start.version != 1
        || start.size as usize != size_of::<AttachStartV1>()
        || start.agent_module == naos_sys::HANDLE_INVALID
        || start.bpf_object == naos_sys::HANDLE_INVALID
        || start.event_reader == naos_sys::HANDLE_INVALID
        || start.result_channel == naos_sys::HANDLE_INVALID
        || start.agent_size == 0
    {
        return -1;
    }

    let tid = unsafe { naos_sys::_s_current_tid() };
    let tp = current_thread_pointer();
    if tp == 0 {
        return -2;
    }
    let Ok(loader_tls_block) = tls::bootstrap_attach_thread(tp) else {
        return -2;
    };
    let (module, entry_addr) = {
        if tls::prepare_thread(tp).is_err() {
            tls::release_attach_thread_loader_tls(tp, loader_tls_block);
            return -3;
        }
        if STATE.with(|table| table.threads.start(tid, tp)).is_err() {
            let retired = STATE.with(|table| {
                let _ = table.threads.cancel(tp);
                table.remove_thread_tls(tp)
            });
            drop(retired);
            tls::release_attach_thread_loader_tls(tp, loader_tls_block);
            return -4;
        }
        retry_release();
        let image = abi::Image {
            struct_size: size_of::<abi::Image>() as u32,
            reserved: 0,
            view: start.agent_module,
            offset: 0,
            length: start.agent_size,
        };
        let opened = VerifiedImage::new(&image)
            .and_then(|source| open_verified(source, tid, b"libnaos_bpf_agent.so"));
        let Ok(token) = opened else {
            let retired = STATE.with(|table| {
                let _ = table.threads.leave(tid);
                table.remove_thread_tls(tp)
            });
            drop(retired);
            tls::release_attach_thread_loader_tls(tp, loader_tls_block);
            return -5;
        };
        let mut symbol_addr = 0usize;
        if let Ok((instances, elf_handles)) = pin_dependency_scope([Reference::Handle(token)]) {
            for module_ref in elf_handles.iter().flatten() {
                if let Ok(Some(symbol)) =
                    unsafe { module_ref.get::<u8>(b"naos_bpf_agent_run_naos_v1") }
                {
                    symbol_addr = symbol.into_raw() as usize;
                    break;
                }
            }
            unpin_instances(instances, tid);
        }
        if symbol_addr == 0 {
            if let Ok(Some(instance)) = STATE.with(|table| table.modules.close(token)) {
                retire(instance, tid);
            }
            let retired = STATE.with(|table| {
                let _ = table.threads.leave(tid);
                table.remove_thread_tls(tp)
            });
            drop(retired);
            tls::release_attach_thread_loader_tls(tp, loader_tls_block);
            return -6;
        }
        (token, symbol_addr)
    };

    // Execute the agent on this auxiliary thread's own TP/TLS (outside LoaderThreadGuard).
    let agent_fn: AgentEntryFn = unsafe { core::mem::transmute(entry_addr) };
    let status = unsafe { agent_fn(args) };

    // Close the module reference first while loader TLS is still active, then
    // detach this auxiliary thread from the loader thread/TLS tables.
    let mut still_referenced = false;
    retry_release();
    if let Ok(closed) = STATE.with(|table| table.modules.close(module)) {
        if let Some(instance) = closed {
            retire(instance, tid);
        } else {
            still_referenced = true;
        }
    }
    let retired = STATE.with(|table| {
        let _ = table.threads.leave(tid);
        table.remove_thread_tls(tp)
    });
    drop(retired);

    // Close the 4 target-local handles transferred to this managed thread.
    unsafe {
        let _ = naos_sys::_na_handle_close(start.result_channel);
        let _ = naos_sys::_na_handle_close(start.event_reader);
        let _ = naos_sys::_na_handle_close(start.bpf_object);
        let _ = naos_sys::_na_handle_close(start.agent_module);
    }

    tls::release_attach_thread_loader_tls(tp, loader_tls_block);

    if status != 0 {
        status as i64
    } else if still_referenced {
        1
    } else {
        0
    }
}
