use core::mem::{ManuallyDrop, size_of};
use core::slice;
use core::sync::atomic::{AtomicU8, Ordering};

use naos_elf_loader_core::{
    AddressSpaceId, CodeContext, CodeExecutor, Domain, DynamicRelocatedEvent, ElfLoaderResult,
    ElfMetadataScanError, ElfReader, ElfSectionIndex, ElfSymbolBind, ElfSymbolType, FileBacking,
    IoError, KeyResolver, LinkContext, Linker, LinkerObserver, LoadObserver, LoadResult,
    LoadedExec, Loader, Module, ModuleHandle, ModuleId, ModuleKey, ModuleSourceId, NativeArch,
    NativeCodeExecutor, Path, PathBuf, PublishedLoad, RelocationObserver, Relocator, ResolveInput,
    ResolveRequest, ResolvedDependency, ResolvedKey, ScannedProgramHeader, ScannedProgramHeaders,
    SymbolName, SyntheticModule, SyntheticSymbol, TlsBinding, TlsIndex, TlsInfo, TlsModule,
    TlsModuleId, TlsRegistration, TlsRequest, TlsResolver, TlsTemplate, TlsTpOffset, VmAddr,
    encode_program_headers, scan_dynamic_dependencies, scan_program_headers, validate_image_policy,
};
use naos_idl::OwnedHandle;
use naos_memory::{ImageReservation, MappedMemory, MemoryError, MemoryObject};
use naos_sys::loader::{Error, Image, ImageId, Outcome, Stage};
use std::string::String;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::vec::Vec;

use crate::module_table::Instance;
use crate::runtime::elf_mmap::{MappingSource, NaosMmap, NaosRegion};
use crate::runtime::tls::NaosTlsResolver;
use crate::runtime_query::ImageInfo;

#[derive(Clone)]
struct CaptureModule(Arc<Mutex<Option<(ModuleHandle<NativeArch>, u64)>>>);

impl LoadObserver<(), NativeArch> for CaptureModule {}

impl LinkerObserver<(), NativeArch, NaosRegion, NaosTlsResolver> for CaptureModule {}

impl RelocationObserver<NativeArch> for CaptureModule {
    fn on_dynamic_relocated<D, R, Tls>(
        &mut self,
        event: &mut DynamicRelocatedEvent<'_, D, NativeArch, R, Tls>,
    ) -> ElfLoaderResult<()>
    where
        D: Send + Sync + 'static,
        R: naos_elf_loader_core::RegionAccess,
        Tls: TlsResolver<NativeArch>,
    {
        *lock(&self.0) = Some((ModuleHandle::from(event.core()), event.base().get() as u64));
        Ok(())
    }
}

struct ElfLoaded {
    core: ModuleHandle<NativeArch>,
    source: ElfDependency,
    _runtime_load: LoadResult,
    pending: Mutex<Option<PublishedLoad<NativeArch>>>,
    _load: Mutex<Option<LoadResult>>,
    init_state: AtomicU8,
    init_error: Mutex<Option<Outcome>>,
}

#[derive(Clone)]
pub(crate) struct ModuleInitializer(Arc<ElfLoaded>);

impl ElfLoaded {
    fn initialize(&self) -> Result<(), Outcome> {
        loop {
            match self.init_state.load(Ordering::Acquire) {
                2 => return Ok(()),
                3 => {
                    return Err((*lock(&self.init_error))
                        .unwrap_or(Outcome::new(Error::InvalidElf, Stage::Init)));
                }
                1 => unsafe {
                    naos_sys::_s_yield();
                },
                0 => {
                    if self
                        .init_state
                        .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                        .is_err()
                    {
                        continue;
                    }
                    let Some(pending) = lock(&self.pending).take() else {
                        let error = Outcome::new(Error::InvalidElf, Stage::Init);
                        *lock(&self.init_error) = Some(error);
                        self.init_state.store(3, Ordering::Release);
                        return Err(error);
                    };
                    match pending.initialize() {
                        Ok(load) => {
                            *lock(&self._load) = Some(load);
                            self.init_state.store(2, Ordering::Release);
                            return Ok(());
                        }
                        Err(failed) => {
                            let error = failed.rollback(&mut lock(&self.source.context));
                            log::error!("DSO initialization failed: {error:?}");
                            let error = Outcome::new(Error::InvalidElf, Stage::Init);
                            *lock(&self.init_error) = Some(error);
                            self.init_state.store(3, Ordering::Release);
                            return Err(error);
                        }
                    }
                }
                _ => return Err(Outcome::new(Error::InvalidElf, Stage::Init)),
            }
        }
    }
}

impl ModuleInitializer {
    pub(crate) fn initialize(&self) -> Result<(), Outcome> {
        self.0.initialize()
    }
}

type Context = LinkContext<(), NativeArch, NaosTlsResolver>;

#[derive(Clone)]
pub(crate) struct ElfDependency {
    context: Arc<Mutex<Context>>,
    root: ModuleId,
}

impl ElfDependency {
    fn import(&self, target: &mut Context, name: &[u8]) -> ElfLoaderResult<()> {
        // Import the exact provider instances chosen during relocation, including
        // bindings outside DT_NEEDED. Only the authorized name is added as an alias.
        let lease = target.import(&lock(&self.context), self.root)?;
        target.add_alias(lease.id(), ModuleKey::from(name))?;
        target.pin(lease)
    }
}

// All contexts in this process bind to the same runtime module instance.
struct RuntimeResolver {
    runtime: ModuleHandle<NativeArch>,
    main: Option<ModuleHandle<NativeArch>>,
    startup: Vec<ModuleHandle<NativeArch>>,
}

impl RuntimeResolver {
    fn new(domain: &Domain<NativeArch, NaosTlsResolver>) -> Result<Self, Outcome> {
        static RUNTIME: OnceLock<ModuleHandle<NativeArch>> = OnceLock::new();
        if let Some(module) = RUNTIME.get() {
            return Ok(Self {
                runtime: module.clone(),
                main: crate::runtime::main_export_scope_handle(),
                startup: crate::runtime::startup_dependency_handles()?,
            });
        }
        let exports = crate::runtime::exports::synthetic_symbols()
            .map_err(|_| Outcome::new(Error::OutOfMemory, Stage::Dependencies))?;
        Ok(Self {
            runtime: RUNTIME
                .get_or_init(|| {
                    ModuleHandle::from(SyntheticModule::new(domain, "__naos_runtime", exports))
                })
                .clone(),
            main: crate::runtime::main_export_scope_handle(),
            startup: crate::runtime::startup_dependency_handles()?,
        })
    }
}

impl KeyResolver<NativeArch> for RuntimeResolver {
    type Root = ();

    fn root_key<'a>(&self, _: &'a ()) -> &'a [u8] {
        b"__naos_runtime"
    }

    fn resolve<'cfg>(
        &self,
        request: ResolveRequest<'_, ()>,
    ) -> ElfLoaderResult<ResolvedKey<'cfg, NativeArch>> {
        match request.input() {
            ResolveInput::Root { .. } => {
                let mut dependencies = Vec::new();
                if let Some(main) = &self.main {
                    dependencies.push(ResolvedDependency::new(
                        "__naos_main",
                        ResolvedKey::module(main.clone(), Vec::new()).pinned(),
                    ));
                }
                for (index, module) in self.startup.iter().enumerate() {
                    dependencies.push(ResolvedDependency::new(
                        std::format!("__naos_startup_{index}"),
                        ResolvedKey::module(module.clone(), Vec::new()).pinned(),
                    ));
                }
                Ok(ResolvedKey::module(self.runtime.clone(), dependencies).pinned())
            }
            ResolveInput::Dependency { .. } => Err(request.unresolved()),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

const MAX_BYTES: usize = naos_sys::MEMORY_OBJECT_MAX_BYTES as usize;
const MAX_NEEDED: usize = 64;
const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;

const SOURCE_INVALID: Outcome = Outcome::new(Error::InvalidArgument, Stage::Source);
const SOURCE_DENIED: Outcome = Outcome::new(Error::AccessDenied, Stage::Source);
const SYSTEM_IMAGE_DOMAIN: u64 = 1;
const LOCAL_IMAGE_DOMAIN: u64 = 2;
const FILE_IMAGE_DOMAIN: u64 = 3;

pub struct VerifiedImage {
    object: ManuallyDrop<MemoryObject>,
    authority: u64,
    elf: MappedMemory,
    identity: naos_sys::HandleInfo,
    offset: u64,
    source_domain: u64,
    id: ImageId,
    soname: Option<Vec<u8>>,
    needed: Vec<Vec<u8>>,
    layout: DynamicLayout,
    segments: Vec<ScannedProgramHeader>,
    program_headers: Vec<u8>,
}

impl MappingSource for VerifiedImage {
    fn handle(&self) -> &naos_idl::OwnedHandle {
        self.object.as_handle()
    }

    fn shared_offset(&self, offset: usize, relocated: &[u8]) -> Option<u64> {
        VerifiedImage::shared_offset(self, offset, relocated)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct DynamicLayout {
    pub(crate) image_vaddr_start: u64,
    pub(crate) image_size: u64,
    pub(crate) dynamic_size: u64,
}

fn dynamic_layout(headers: &[ScannedProgramHeader]) -> Result<DynamicLayout, Outcome> {
    let page_mask = crate::ELF_PAGE_SIZE - 1;
    let mut image_vaddr_start = u64::MAX;
    let mut image_vaddr_end = 0_u64;
    let mut dynamic = None;
    for header in headers {
        let virtual_address = u64::try_from(header.virtual_address)
            .map_err(|_| Outcome::new(Error::InvalidElf, Stage::Parse))?;
        if header.program_type == PT_LOAD && header.memory_size != 0 {
            let memory_size = u64::try_from(header.memory_size)
                .map_err(|_| Outcome::new(Error::InvalidElf, Stage::Parse))?;
            let end = virtual_address
                .checked_add(memory_size)
                .ok_or(Outcome::new(Error::InvalidElf, Stage::Parse))?;
            image_vaddr_start = image_vaddr_start.min(virtual_address & !page_mask);
            image_vaddr_end = image_vaddr_end.max(
                end.checked_add(page_mask)
                    .ok_or(Outcome::new(Error::InvalidElf, Stage::Parse))?
                    & !page_mask,
            );
        } else if header.program_type == PT_DYNAMIC {
            if dynamic.is_some() {
                return Err(Outcome::new(Error::InvalidElf, Stage::Parse));
            }
            let size = u64::try_from(header.file_size)
                .map_err(|_| Outcome::new(Error::InvalidElf, Stage::Parse))?;
            dynamic = Some((virtual_address, size));
        }
    }
    let (dynamic_vaddr, dynamic_size) = dynamic.unwrap_or((0, 0));
    let dynamic_end = dynamic_vaddr
        .checked_add(dynamic_size)
        .ok_or(Outcome::new(Error::InvalidElf, Stage::Parse))?;
    if image_vaddr_start == u64::MAX
        || (dynamic_size != 0
            && (dynamic_vaddr < image_vaddr_start || dynamic_end > image_vaddr_end))
    {
        return Err(Outcome::new(Error::InvalidElf, Stage::Parse));
    }
    Ok(DynamicLayout {
        image_vaddr_start,
        image_size: image_vaddr_end - image_vaddr_start,
        dynamic_size,
    })
}

#[derive(Clone, Default)]
struct ProcessTlsResolver {
    dynamic: NaosTlsResolver,
}

const STATIC_TLS_ID_PREFIX: usize = 1usize << (usize::BITS - 1);
static NEXT_STATIC_TLS_ID: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(1);

impl TlsResolver<NativeArch> for ProcessTlsResolver {
    const OVERRIDE_TLS_GET_ADDR: bool = true;

    fn register(
        &self,
        info: TlsInfo,
        request: TlsRequest,
    ) -> naos_elf_loader_core::Result<TlsRegistration> {
        match request {
            TlsRequest::Dynamic => self.dynamic.register(info, request),
            TlsRequest::Static(requested_offset) => {
                info.validate()?;
                let offset = match requested_offset {
                    Some(offset) => offset,
                    None => {
                        let alignment = info.align.max(1);
                        let size = info
                            .memsz
                            .checked_add(alignment - 1)
                            .ok_or(naos_elf_loader_core::TlsError::ResolverUnsupported)?
                            & !(alignment - 1);
                        let size = isize::try_from(size)
                            .map_err(|_| naos_elf_loader_core::TlsError::ResolverUnsupported)?;
                        TlsTpOffset::new(
                            size.checked_neg()
                                .ok_or(naos_elf_loader_core::TlsError::ResolverUnsupported)?,
                        )
                    }
                };
                let raw = NEXT_STATIC_TLS_ID
                    .fetch_update(
                        core::sync::atomic::Ordering::AcqRel,
                        core::sync::atomic::Ordering::Acquire,
                        |value| (value > 0 && value < STATIC_TLS_ID_PREFIX).then(|| value + 1),
                    )
                    .map_err(|_| naos_elf_loader_core::TlsError::ResolverUnsupported)?;
                let module_id = TlsModuleId::new(STATIC_TLS_ID_PREFIX | raw);
                let entry = self.bind_tls_get_addr()?;
                let module =
                    unsafe { TlsModule::new(TlsBinding::new(module_id, Some(offset)), entry) };
                Ok(unsafe { TlsRegistration::new(module, || {}) })
            }
        }
    }

    fn publish(
        &self,
        source: TlsTemplate,
        module: TlsModuleId,
    ) -> naos_elf_loader_core::Result<()> {
        if module.get() & STATIC_TLS_ID_PREFIX != 0 {
            Ok(())
        } else {
            self.dynamic.publish(source, module)
        }
    }

    fn bind_tls_get_addr(&self) -> naos_elf_loader_core::Result<VmAddr> {
        self.dynamic.bind_tls_get_addr()
    }
}

type ProcessExec = LoadedExec<(), NativeArch, NaosRegion, ProcessTlsResolver>;

#[derive(Clone, Copy, Default)]
struct NaosCodeExecutor;

impl CodeExecutor<NativeArch> for NaosCodeExecutor {
    fn call_lifecycle(
        &self,
        context: CodeContext<'_, NativeArch>,
        function: VmAddr,
    ) -> ElfLoaderResult<()> {
        crate::runtime::with_application_tls(|| {
            NativeCodeExecutor.call_lifecycle(context, function)
        })
    }

    fn resolve_ifunc(
        &self,
        _context: CodeContext<'_, NativeArch>,
        _resolver: VmAddr,
    ) -> ElfLoaderResult<VmAddr> {
        // Resolver code cannot run while relocation still owns a writable alias.
        Err(naos_elf_loader_core::CodeError::NativeUnsupported.into())
    }

    fn resolve_tls(
        &self,
        context: CodeContext<'_, NativeArch>,
        resolver: VmAddr,
        index: TlsIndex,
    ) -> ElfLoaderResult<VmAddr> {
        let address = crate::runtime::with_application_tls(|| {
            NativeCodeExecutor.resolve_tls(context, resolver, index)
        })?;
        if address.get() == 0 {
            return Err(naos_elf_loader_core::TlsError::ThreadStorageUnavailable.into());
        }
        Ok(address)
    }
}

pub(crate) struct ProcessImage {
    _image: ProcessExec,
    _reservation: ImageReservation,
    pub(crate) entry: u64,
    pub(crate) load_bias: u64,
    pub(crate) phdr: u64,
    pub(crate) phnum: usize,
}

impl ProcessImage {
    pub(crate) fn initialize(&self, initial_stack: u64) -> Result<(), String> {
        let module = self
            .module_handle()
            .ok_or("target executable has no dynamic image state")?;
        let prepare = unsafe {
            module.get::<unsafe extern "C" fn(*mut usize)>(b"__naos_crt_set_initial_stack")
        }
        .map_err(|error| format!("cannot resolve target CRT startup hook: {error:?}"))?;
        if let Some(prepare) = prepare {
            unsafe { (*prepare)(initial_stack as *mut usize) };
        }
        crate::runtime::initialize_startup_dependencies()
            .map_err(|error| format!("startup dependency initialization failed: {error:?}"))?;
        module
            .initialize()
            .map_err(|error| format!("target image initialization failed: {error:?}"))
    }

    pub(crate) fn module_handle(&self) -> Option<ModuleHandle<NativeArch>> {
        self._image.core_ref().map(ModuleHandle::from)
    }
}

pub(crate) fn load_process_image(
    elf: &[u8],
    backing: Option<MemoryObject>,
    load_startup_dependencies: bool,
) -> Result<ProcessImage, String> {
    if elf.len() > crate::MAX_IMAGE_BYTES {
        return Err(format!(
            "target file exceeds {} bytes",
            crate::MAX_IMAGE_BYTES
        ));
    }
    validate_image_policy(elf, false)
        .map_err(|error| format!("target ELF uses an unsupported feature: {error:?}"))?;
    let headers = scan_program_headers(elf)
        .map_err(|error| format!("invalid target program headers: {error:?}"))?;
    let layout = dynamic_layout(&headers.entries)
        .map_err(|error| format!("invalid target image: {error:?}"))?;
    let tls = ProcessTlsResolver::default();
    let domain = Domain::native(AddressSpaceId::PROCESS)
        .with_tls(tls)
        .map_err(|_| "target image TLS configuration failed")?;
    let mapper = NaosMmap::new();
    let source = if let Some(object) = backing {
        // ProcessStart transfers a read-only image capability without
        // DUPLICATE. Move that owned handle into the mapper instead of
        // trying to mint another capability.
        let source = object.as_handle().get();
        mapper
            .use_file_source(
                object.into_handle(),
                source as isize,
                0,
                elf.len() as u64,
                true,
                &headers.entries,
            )
            .map_err(|_| "cannot configure executable image backing")?;
        Some(source)
    } else {
        None
    };
    let loader = Loader::new().with_mmap(mapper.clone());
    let reader = ProcessImageReader {
        bytes: elf,
        source,
        path: PathBuf::from("<process image>"),
        source_id: ModuleSourceId::fresh(),
    };
    let raw = match loader.run(domain.clone()).load_exec(reader) {
        Ok(raw) => raw,
        Err(error) => {
            release_failed_mapping(&mapper);
            return Err(format!("target image parse/map failed: {error:?}"));
        }
    };
    if raw.interp() != Some("/bin/ld-naos")
        || (!load_startup_dependencies && !raw.needed_libs().is_empty())
    {
        release_failed_mapping(&mapper);
        return Err("target interpreter or dependencies are unsupported".into());
    }
    let entry = raw.entry() as u64;
    let load_bias = raw.base().get() as u64;
    let startup_dependencies = if load_startup_dependencies {
        let main_tls = raw.tls().cloned();
        let phdr_bytes = match encode_program_headers(&headers.entries) {
            Ok(bytes) => bytes,
            Err(error) => {
                release_failed_mapping(&mapper);
                return Err(format!("cannot read main program headers: {error:?}"));
            }
        };
        if let Err(error) = crate::runtime::install_main_static_tls_layout(&phdr_bytes) {
            release_failed_mapping(&mapper);
            return Err(format!("cannot install main TLS layout: {error}"));
        }
        let main_exports = match main_export_module(elf, load_bias, main_tls) {
            Ok(exports) => exports,
            Err(error) => {
                release_failed_mapping(&mapper);
                return Err(error);
            }
        };
        if let Err(error) = crate::runtime::install_boot_main_exports(main_exports) {
            release_failed_mapping(&mapper);
            return Err(format!(
                "cannot install main executable export scope: {error:?}"
            ));
        }
        match crate::runtime::preload_startup_dependencies(raw.needed_libs()) {
            Ok(dependencies) => dependencies,
            Err(error) => {
                release_failed_mapping(&mapper);
                return Err(format!("target startup dependencies failed: {error:?}"));
            }
        }
    } else {
        Vec::new()
    };
    let runtime_symbols = match crate::runtime::exports::synthetic_symbols() {
        Ok(symbols) => symbols,
        Err(()) => {
            release_failed_mapping(&mapper);
            return Err("cannot allocate runtime symbol table".into());
        }
    };
    let runtime = ModuleHandle::from(SyntheticModule::new(
        &domain,
        "__naos_runtime",
        runtime_symbols,
    ));
    let mut modules = Vec::new();
    modules
        .try_reserve_exact(startup_dependencies.len() + 1)
        .map_err(|_| {
            release_failed_mapping(&mapper);
            "cannot allocate target dependency scope"
        })?;
    modules.push(runtime);
    modules.extend(startup_dependencies);
    let relocator = Relocator::new().defer_init();
    let relocation = match relocator.run(raw).with_modules(modules) {
        Ok(relocation) => relocation,
        Err(error) => {
            release_failed_mapping(&mapper);
            return Err(format!("target relocation scope failed: {error:?}"));
        }
    };
    let loaded = match relocation.relocate() {
        Ok(loaded) => loaded,
        Err(error) => {
            release_failed_mapping(&mapper);
            return Err(format!("target image relocation failed: {error:?}"));
        }
    };
    // ProcessStart images use direct file mappings, installed while the ELF
    // core loads. There are no alias pages to compare or copy back here.
    let reservation = match mapper.finish(None) {
        Ok(loaded) => loaded,
        Err(error) => {
            release_failed_mapping(&mapper);
            return Err(format!("cannot finalize target mappings: {error:?}"));
        }
    };
    let phdr = program_headers_address(&headers, layout, load_bias)?;
    Ok(ProcessImage {
        _image: loaded,
        _reservation: reservation,
        entry,
        load_bias,
        phdr,
        phnum: headers.entries.len(),
    })
}

fn main_export_module(
    elf: &[u8],
    load_bias: u64,
    main_tls: Option<TlsModule>,
) -> Result<ModuleHandle<NativeArch>, String> {
    use object::{Object, ObjectSymbol, SymbolKind, SymbolScope};

    let file = object::File::parse(elf)
        .map_err(|error| format!("cannot read main executable exports: {error}"))?;
    let mut symbols = Vec::new();
    for symbol in file.dynamic_symbols() {
        if symbol.is_undefined() || !symbol.is_global() || symbol.scope() != SymbolScope::Dynamic
        {
            continue;
        }
        let symbol_type = match symbol.kind() {
            SymbolKind::Text => ElfSymbolType::FUNC,
            SymbolKind::Data => ElfSymbolType::OBJECT,
            SymbolKind::Tls if main_tls.is_some() => ElfSymbolType::TLS,
            SymbolKind::Tls | SymbolKind::Unknown => continue,
            _ => continue,
        };
        let name = symbol
            .name_bytes()
            .map_err(|_| "main executable has a malformed dynamic symbol name")?;
        if name.is_empty() {
            continue;
        }
        let address = if symbol_type == ElfSymbolType::TLS
            || symbol.section() == object::SymbolSection::Absolute
        {
            symbol.address()
        } else {
            load_bias
                .checked_add(symbol.address())
                .ok_or("main executable export address overflows")?
        };
        let address = usize::try_from(address).map_err(|_| "main executable export overflows")?;
        let mut owned_name = Vec::new();
        owned_name
            .try_reserve_exact(name.len())
            .map_err(|_| "cannot allocate main executable export names")?;
        owned_name.extend_from_slice(name);
        let name = SymbolName::try_from(owned_name)
            .map_err(|_| "main executable has an invalid dynamic symbol name")?;
        let bind = if symbol.is_weak() {
            ElfSymbolBind::WEAK
        } else {
            ElfSymbolBind::GLOBAL
        };
        let size =
            usize::try_from(symbol.size()).map_err(|_| "main executable export size overflows")?;
        symbols
            .try_reserve(1)
            .map_err(|_| "cannot allocate main executable exports")?;
        symbols.push(SyntheticSymbol::from_fields(
            name,
            address,
            size,
            bind,
            symbol_type,
            0,
            if symbol_type == ElfSymbolType::TLS {
                ElfSectionIndex::new(1)
            } else {
                ElfSectionIndex::ABS
            },
            None,
        ));
    }
    let domain = Domain::new(AddressSpaceId::PROCESS, NaosCodeExecutor)
        .with_tls(NaosTlsResolver::default())
        .map_err(|error| format!("cannot configure main executable TLS scope: {error:?}"))?;
    let module = SyntheticModule::new(&domain, "__naos_main_exports", symbols);
    let module = match main_tls {
        Some(main_tls) => {
            let registration = unsafe { TlsRegistration::new(main_tls, || {}) };
            module
                .with_tls(registration)
                .map_err(|error| format!("cannot bind main executable TLS exports: {error:?}"))?
        }
        None => module,
    };
    Ok(ModuleHandle::from(module))
}

fn release_failed_mapping(mapper: &NaosMmap) {
    if let Err((error, reservation)) = mapper.release_pending() {
        log::error!("cannot release failed image reservation: {error:?}");
        core::mem::forget(reservation);
    }
}

fn program_headers_address(
    table: &ScannedProgramHeaders,
    layout: DynamicLayout,
    load_bias: u64,
) -> Result<u64, String> {
    let phoff = table.file_offset;
    let table_size = table
        .entries
        .len()
        .checked_mul(56)
        .ok_or("program-header table overflows")?;
    let table_end = phoff
        .checked_add(table_size)
        .ok_or("program-header table overflows")?;
    let image_start = layout
        .image_vaddr_start
        .checked_add(load_bias)
        .ok_or("runtime image start overflows")?;
    let image_end = image_start
        .checked_add(layout.image_size)
        .ok_or("runtime image end overflows")?;
    for header in table
        .entries
        .iter()
        .filter(|header| header.program_type == PT_LOAD)
    {
        let file_end = header
            .file_offset
            .checked_add(header.file_size)
            .ok_or("PT_LOAD file range overflows")?;
        if phoff < header.file_offset || table_end > file_end {
            continue;
        }
        let table_delta = u64::try_from(phoff - header.file_offset)
            .map_err(|_| "program-header delta overflows")?;
        let address = u64::try_from(header.virtual_address)
            .map_err(|_| "program-header address overflows")?
            .checked_add(table_delta)
            .and_then(|address| address.checked_add(load_bias))
            .ok_or("runtime program-header address overflows")?;
        let table_size = u64::try_from(table_size).map_err(|_| "program-header size overflows")?;
        if address < image_start || address > image_end || table_size > image_end - address {
            return Err("target AT_PHDR lies outside the mapped image span".into());
        }
        return Ok(address);
    }
    Err("target program-header table is not mapped by a PT_LOAD segment".into())
}

struct ProcessImageReader<'a> {
    bytes: &'a [u8],
    source: Option<naos_sys::Handle>,
    path: PathBuf,
    source_id: ModuleSourceId,
}

impl ElfReader for ProcessImageReader<'_> {
    fn path(&self) -> &Path {
        self.path.as_ref()
    }

    fn len(&self) -> usize {
        self.bytes.len()
    }

    fn read(&self, buffer: &mut [u8], offset: usize) -> ElfLoaderResult<()> {
        let end = offset
            .checked_add(buffer.len())
            .filter(|end| *end <= self.bytes.len())
            .ok_or(IoError::FailedToFillBuffer)?;
        buffer.copy_from_slice(&self.bytes[offset..end]);
        Ok(())
    }

    fn source_id(&self) -> ModuleSourceId {
        self.source_id
    }

    fn borrow_bytes(&self, offset: usize, length: usize) -> ElfLoaderResult<Option<&[u8]>> {
        let Some(end) = offset
            .checked_add(length)
            .filter(|end| *end <= self.bytes.len())
        else {
            return Ok(None);
        };
        Ok(Some(&self.bytes[offset..end]))
    }

    fn file_backing(&self) -> Option<FileBacking> {
        Some(FileBacking {
            fd: self.source? as isize,
            offset: 0,
            len: self.bytes.len(),
        })
    }
}

struct MemoryObjectReader {
    mapping: MappedMemory,
    source: OwnedHandle,
    source_offset: u64,
    path: PathBuf,
    source_id: ModuleSourceId,
}

impl ElfReader for MemoryObjectReader {
    fn path(&self) -> &Path {
        self.path.as_ref()
    }

    fn len(&self) -> usize {
        self.mapping.as_slice().len()
    }

    fn read(&self, buffer: &mut [u8], offset: usize) -> ElfLoaderResult<()> {
        let end = offset
            .checked_add(buffer.len())
            .filter(|end| *end <= self.mapping.as_slice().len())
            .ok_or(IoError::FailedToFillBuffer)?;
        buffer.copy_from_slice(&self.mapping.as_slice()[offset..end]);
        Ok(())
    }

    fn source_id(&self) -> ModuleSourceId {
        self.source_id
    }

    fn file_backing(&self) -> Option<FileBacking> {
        if !self
            .source_offset
            .is_multiple_of(naos_elf_loader_core::ELF_PAGE_SIZE)
        {
            return None;
        }
        Some(FileBacking {
            fd: self.source.get() as isize,
            offset: usize::try_from(self.source_offset).ok()?,
            len: self.mapping.as_slice().len(),
        })
    }

    fn borrow_bytes(&self, offset: usize, length: usize) -> ElfLoaderResult<Option<&[u8]>> {
        let Some(end) = offset
            .checked_add(length)
            .filter(|end| *end <= self.mapping.as_slice().len())
        else {
            return Ok(None);
        };
        Ok(Some(&self.mapping.as_slice()[offset..end]))
    }
}

impl VerifiedImage {
    pub fn new(request: &Image) -> Result<Self, Outcome> {
        if request.struct_size < size_of::<Image>() as u32 || request.reserved != 0 {
            return Err(SOURCE_INVALID);
        }
        let image = Self::map(
            request.view,
            request.offset,
            Some(request.length),
            naos_sys::MEMORY_RIGHT_LOAD_IMAGE,
            LOCAL_IMAGE_DOMAIN,
            None,
        )?;
        Ok(image)
    }

    pub fn from_path_snapshot(
        handle: &OwnedHandle,
        device: u64,
        inode: u64,
        generation: u64,
    ) -> Result<Self, Outcome> {
        Self::map(
            handle.get(),
            0,
            None,
            0,
            FILE_IMAGE_DOMAIN,
            Some((device, inode, generation)),
        )
    }

    pub fn from_system_snapshot(handle: &OwnedHandle) -> Result<Self, Outcome> {
        Self::map(handle.get(), 0, None, 0, SYSTEM_IMAGE_DOMAIN, None)
    }

    fn map(
        handle: naos_sys::Handle,
        offset: u64,
        length: Option<u64>,
        authority: u64,
        source_domain: u64,
        filesystem_identity: Option<(u64, u64, u64)>,
    ) -> Result<Self, Outcome> {
        let identity = image_authority(handle, authority)?;
        let length = length.unwrap_or(identity.view_length);
        if length == 0
            || length > MAX_BYTES as u64
            || offset > identity.view_length
            || length > identity.view_length - offset
        {
            return Err(SOURCE_INVALID);
        }
        // The caller retains ownership of the borrowed capability. The
        // immutable VMA independently holds the backing.
        let object = ManuallyDrop::new(MemoryObject::from_owned(unsafe {
            OwnedHandle::from_raw(handle)
        }));
        let flags = naos_sys::MEMORY_MAP_READ
            | naos_sys::MEMORY_MAP_SHARED
            | naos_sys::MEMORY_MAP_IMMUTABLE;
        let elf = object
            .map(offset, length as usize, flags)
            .map_err(|error| memory_error(error, Stage::Source))?;
        validate_image_policy(elf.as_slice(), true)
            .map_err(|_| Outcome::new(Error::InvalidElf, Stage::Parse))?;
        let id = image_id(
            &identity,
            filesystem_identity,
            offset,
            length,
            source_domain,
        )?;
        // Let the same ELF parser used by loading provide dependency and
        // program-header metadata. A second mapping lets it scan without
        // copying the image bytes.
        let scan_mapping = object
            .map(offset, length as usize, flags)
            .map_err(|error| memory_error(error, Stage::Source))?;
        let scanned = scan_dynamic_dependencies(
            MemoryObjectReader {
                mapping: scan_mapping,
                source: object
                    .as_handle()
                    .duplicate(0)
                    .map_err(|_| Outcome::new(Error::AccessDenied, Stage::Source))?,
                source_offset: offset,
                path: PathBuf::from("<memory-object>"),
                source_id: ModuleSourceId::fresh(),
            },
            MAX_NEEDED,
        )
        .map_err(|error| match error {
            ElfMetadataScanError::InvalidElf => Outcome::new(Error::InvalidElf, Stage::Parse),
            ElfMetadataScanError::TooManyDependencies => {
                Outcome::new(Error::LimitExceeded, Stage::Dependencies)
            }
            ElfMetadataScanError::OutOfMemory => {
                Outcome::new(Error::OutOfMemory, Stage::Dependencies)
            }
        })?;
        let layout = dynamic_layout(&scanned.program_headers)?;
        let program_headers = scanned
            .program_header_bytes()
            .map_err(|error| match error {
                ElfMetadataScanError::OutOfMemory => Outcome::new(Error::OutOfMemory, Stage::Parse),
                _ => Outcome::new(Error::InvalidElf, Stage::Parse),
            })?;

        let soname = scanned.soname;
        if soname
            .as_deref()
            .is_some_and(|name| name.len() > naos_sys::loader::MAX_NAME || name.contains(&b'/'))
        {
            return Err(Outcome::new(Error::InvalidElf, Stage::Parse));
        }
        Ok(Self {
            object,
            elf,
            identity,
            offset,
            source_domain,
            id,
            authority,
            soname,
            needed: scanned.needed,
            layout,
            segments: scanned.program_headers,
            program_headers,
        })
    }

    pub(crate) fn handle(&self) -> &OwnedHandle {
        self.object.as_handle()
    }

    // Only unchanged, complete file pages of immutable read-only segments
    // can be shared. RELRO, BSS and partial tails stay private.
    pub(crate) fn shared_offset(&self, offset: usize, relocated: &[u8]) -> Option<u64> {
        if self.authority == 0 && self.source_domain != SYSTEM_IMAGE_DOMAIN {
            return None;
        }
        let vaddr = (self.layout.image_vaddr_start as usize).checked_add(offset)?;
        self.segments.iter().find_map(|segment| {
            if segment.program_type != PT_LOAD || segment.flags & 2 != 0 {
                return None;
            }
            let delta = vaddr.checked_sub(segment.virtual_address)?;
            if delta.checked_add(relocated.len())? > segment.file_size {
                return None;
            }
            let file = segment.file_offset.checked_add(delta)?;
            let object = self.offset.checked_add(file as u64)?;
            if !self
                .identity
                .view_offset
                .checked_add(object)?
                .is_multiple_of(crate::ELF_PAGE_SIZE)
                || self
                    .elf
                    .as_slice()
                    .get(file..file.checked_add(relocated.len())?)?
                    != relocated
            {
                return None;
            }
            Some(object)
        })
    }

    pub fn byte_len(&self) -> usize {
        self.elf.as_slice().len()
    }

    pub fn soname(&self) -> Option<&[u8]> {
        self.soname.as_deref()
    }

    pub fn id(&self) -> ImageId {
        self.id
    }

    pub fn source_domain(&self) -> u64 {
        self.source_domain
    }

    pub fn needed_names(&self) -> Result<Vec<&[u8]>, Outcome> {
        if self.needed.is_empty() {
            return Ok(Vec::new());
        }
        let mut names = Vec::new();
        names
            .try_reserve_exact(self.needed.len())
            .map_err(|_| Outcome::new(Error::OutOfMemory, Stage::Dependencies))?;
        for name in &self.needed {
            if name.is_empty()
                || name.len() > naos_sys::loader::MAX_NAME
                || name.contains(&b'/')
                || name.contains(&0)
            {
                return Err(Outcome::new(Error::InvalidElf, Stage::Dependencies));
            }
            if !names.iter().any(|current| *current == name.as_slice()) {
                names.push(name.as_slice());
            }
        }
        Ok(names)
    }

    pub fn revalidate(&self) -> Result<(), Outcome> {
        let current = image_authority(self.object.as_handle().get(), self.authority)?;
        if current.object_id != self.identity.object_id
            || current.generation != self.identity.generation
            || current.view_offset != self.identity.view_offset
            || current.view_length != self.identity.view_length
        {
            return Err(SOURCE_DENIED);
        }
        Ok(())
    }

    pub fn load(
        &self,
        name: &[u8],
        elf_dependencies: Vec<ElfDependency>,
        needed_names: &[&[u8]],
    ) -> Result<SharedModule, (Outcome, Option<ImageReservation>)> {
        let mapper = NaosMmap::new();
        let result = self.load_with_elf_loader(name, elf_dependencies, needed_names, &mapper);
        match result {
            Err(error) => match mapper.release_pending() {
                Ok(()) => Err(match error {
                    LoadError::Preparation(error) => (error, None),
                    LoadError::Mapping { error, reservation } => (error, reservation),
                }),
                Err((release, reservation)) => {
                    Err((memory_error(release, Stage::Release), Some(reservation)))
                }
            },
            Ok(module) => Ok(module),
        }
    }

    fn load_with_elf_loader(
        &self,
        name: &[u8],
        dependencies: Vec<ElfDependency>,
        needed: &[&[u8]],
        mapper: &NaosMmap,
    ) -> Result<SharedModule, LoadError> {
        let tls = NaosTlsResolver::default();
        let domain = Domain::new(AddressSpaceId::PROCESS, NaosCodeExecutor)
            .with_tls(tls.clone())
            .map_err(|_| Outcome::new(Error::UnsupportedFeature, Stage::Tls))?;
        let mapping = self
            .object
            .map(
                self.offset,
                self.elf.as_slice().len(),
                naos_sys::MEMORY_MAP_READ | naos_sys::MEMORY_MAP_SHARED,
            )
            .map_err(|error| memory_error(error, Stage::Source))?;
        let source = self
            .object
            .as_handle()
            .duplicate(0)
            .map_err(|_| LoadError::Preparation(SOURCE_DENIED))?;
        if self
            .offset
            .is_multiple_of(naos_elf_loader_core::ELF_PAGE_SIZE)
        {
            let backing_descriptor = source.get() as isize;
            mapper
                .use_file_source(
                    source
                        .duplicate(0)
                        .map_err(|_| LoadError::Preparation(SOURCE_DENIED))?,
                    backing_descriptor,
                    self.offset,
                    self.elf.as_slice().len() as u64,
                    self.authority != 0 || self.source_domain == SYSTEM_IMAGE_DOMAIN,
                    &self.segments,
                )
                .map_err(|_| LoadError::Preparation(SOURCE_INVALID))?;
        }
        let reader = MemoryObjectReader {
            mapping,
            source,
            source_offset: self.offset,
            path: PathBuf::from(String::from_utf8_lossy(name).into_owned()),
            source_id: ModuleSourceId::fresh(),
        };
        let loader = Loader::new().with_mmap((*mapper).clone());
        let mut loader_run = loader.run(domain.clone());
        let raw = loader_run.load_dylib(reader).map_err(|error| {
            log::error!("elf_loader parse failed: {error:?}");
            mapper
                .failure()
                .or_else(|| tls.failure())
                .unwrap_or(Outcome::new(Error::InvalidElf, Stage::Parse))
        })?;

        let resolver = RuntimeResolver::new(&domain)?;
        let linker = Linker::new()
            .with_loader(loader.clone())
            .with_resolver(resolver);
        let mut context = LinkContext::new(domain.clone());
        let runtime_load = linker
            .run::<NaosTlsResolver>()
            .load(&mut context, ())
            .map_err(|error| {
                log::error!("elf_loader runtime module load failed: {error:?}");
                Outcome::new(Error::MissingDependency, Stage::Dependencies)
            })?;
        context
            .promote_global(runtime_load.root())
            .map_err(|error| {
                log::error!("elf_loader runtime promotion failed: {error:?}");
                Outcome::new(Error::InvalidElf, Stage::Dependencies)
            })?;
        for (dependency, key) in dependencies.iter().zip(needed) {
            dependency.import(&mut context, key).map_err(|error| {
                log::error!("elf_loader dependency import failed: {error:?}");
                Outcome::new(Error::MissingDependency, Stage::Dependencies)
            })?;
        }
        #[cfg(feature = "smoke-faults")]
        if crate::runtime::faults::take(Stage::Dependencies) {
            return Err(Outcome::new(Error::OutOfMemory, Stage::Dependencies).into());
        }
        let captured = Arc::new(Mutex::new(None));
        let observer = CaptureModule(captured.clone());
        let mut linker_run = linker.run::<NaosTlsResolver>().with_observer(observer);
        let prepared = linker_run
            .prepare_mapped(&mut context, ModuleKey::from(name.to_vec()), raw.into())
            .map_err(|error| {
                log::error!("elf_loader DSO preparation failed: {error:?}");
                tls.failure()
                    .unwrap_or(Outcome::new(Error::InvalidElf, Stage::Relocate))
            })?;
        let relocated = linker_run.relocate(prepared).map_err(|error| {
            log::error!("elf_loader DSO relocation failed: {error:?}");
            tls.failure()
                .unwrap_or(Outcome::new(Error::UnresolvedSymbol, Stage::Relocate))
        })?;
        let phdr = self.program_headers.as_slice();
        let mut summary = Workspace::new(phdr.len() + name.len() + 1, 0_u8)?;
        summary.as_mut_slice()[..phdr.len()].copy_from_slice(phdr);
        summary.as_mut_slice()[phdr.len()..phdr.len() + name.len()].copy_from_slice(name);
        let reservation = mapper.finish(Some(self)).map_err(|error| {
            log::error!("elf_loader DSO mapping finalization failed: {error:?}");
            Outcome::new(Error::SystemError, Stage::Protect)
        })?;
        let published = match relocated.publish(&mut context) {
            Ok(published) => published,
            Err(error) => {
                log::error!("elf_loader DSO publication failed: {error:?}");
                return Err(release_or_retain(
                    reservation,
                    tls.failure()
                        .unwrap_or(Outcome::new(Error::InvalidElf, Stage::Relocate)),
                ));
            }
        };
        let Some((core, load_bias)) = lock(&captured).take() else {
            if let Err(error) = published.rollback(&mut context) {
                log::error!("elf_loader module rollback failed: {error:?}");
            }
            return Err(release_or_retain(
                reservation,
                Outcome::new(Error::InvalidElf, Stage::Relocate),
            ));
        };
        let tls_module = core
            .tls()
            .map(|module| NaosTlsResolver::runtime_module(module.mod_id()));
        Ok(SharedModule {
            load_bias,
            reservation,
            summary,
            phdr_len: phdr.len(),
            dependencies: Vec::new(),
            elf: Arc::new(ElfLoaded {
                core,
                source: ElfDependency {
                    context: Arc::new(Mutex::new(context)),
                    root: published.root(),
                },
                _runtime_load: runtime_load,
                pending: Mutex::new(Some(published)),
                _load: Mutex::new(None),
                init_state: AtomicU8::new(0),
                init_error: Mutex::new(None),
            }),
            elf_tls_module: tls_module.unwrap_or(0),
        })
    }
}

fn release_or_retain(mut reservation: ImageReservation, error: Outcome) -> LoadError {
    match reservation.release() {
        Ok(()) => LoadError::Preparation(error),
        Err(release) => LoadError::Mapping {
            error: memory_error(release, Stage::Release),
            reservation: Some(reservation),
        },
    }
}

fn image_authority(
    handle: naos_sys::Handle,
    authority: u64,
) -> Result<naos_sys::HandleInfo, Outcome> {
    let mut info = naos_sys::HandleInfo {
        struct_size: size_of::<naos_sys::HandleInfo>() as u32,
        ..Default::default()
    };
    let status = unsafe { naos_sys::_na_handle_get_info(handle, &mut info) };
    if status != naos_sys::STATUS_OK {
        return Err(Outcome {
            transport_status: status,
            ..SOURCE_DENIED
        });
    }
    let required = naos_sys::MEMORY_RIGHT_READ | naos_sys::MEMORY_RIGHT_MAP | authority;
    if info.binding != naos_sys::BINDING_MEMORY_OBJECT
        || info.scope != naos_sys::SCOPE_MEMORY_OBJECT
        || info.protocol_rights & required != required
        || info.signals & naos_sys::SIGNAL_OBJECT_REVOKED != 0
        || info.protocol_uuid.bytes != naos_idl::memory_object::PROTOCOL_UUID
        || info.revision != naos_idl::memory_object::PROTOCOL_REVISION
    {
        return Err(SOURCE_DENIED);
    }
    Ok(info)
}

fn image_id(
    identity: &naos_sys::HandleInfo,
    filesystem_identity: Option<(u64, u64, u64)>,
    offset: u64,
    length: u64,
    source_domain: u64,
) -> Result<ImageId, Outcome> {
    let object_offset = identity
        .view_offset
        .checked_add(offset)
        .ok_or(SOURCE_INVALID)?;
    let mut id = [0; naos_sys::loader::IMAGE_ID_SIZE];
    let (device, inode, generation) = filesystem_identity.unwrap_or((identity.object_id, 0, 0));
    // File snapshots are new MemoryObjects on each materialize call, so their
    // kernel object IDs cannot identify the source file. Use the filesystem's
    // stable device/inode and content version instead. Other sources have no
    // filesystem identity and use the kernel object ID.
    id[0..8].copy_from_slice(&device.to_le_bytes());
    id[8..16].copy_from_slice(&inode.to_le_bytes());
    id[16..24].copy_from_slice(&generation.to_le_bytes());
    id[24..32].copy_from_slice(&object_offset.to_le_bytes());
    id[32..40].copy_from_slice(&length.to_le_bytes());
    id[40..48].copy_from_slice(&source_domain.to_le_bytes());
    Ok(id)
}

#[cfg(test)]
mod identity_tests {
    use super::*;

    #[test]
    fn module_identity_uses_file_identity_generation_and_view() {
        let mut source = naos_sys::HandleInfo::default();
        source.object_id = 0x1234;
        source.view_offset = 0x2000;

        let file = Some((7, 11, 9));
        let id = image_id(&source, file, 0x1000, 0x4000, FILE_IMAGE_DOMAIN).unwrap();
        assert_eq!(
            id,
            image_id(&source, file, 0x1000, 0x4000, FILE_IMAGE_DOMAIN).unwrap()
        );

        let mut other_object = source;
        other_object.object_id += 1;
        assert_eq!(
            id,
            image_id(&other_object, file, 0x1000, 0x4000, FILE_IMAGE_DOMAIN).unwrap()
        );
        assert_ne!(
            id,
            image_id(
                &source,
                Some((7, 11, 10)),
                0x1000,
                0x4000,
                FILE_IMAGE_DOMAIN
            )
            .unwrap()
        );
        assert_ne!(
            id,
            image_id(&source, Some((7, 12, 9)), 0x1000, 0x4000, FILE_IMAGE_DOMAIN).unwrap()
        );
        assert_ne!(
            id,
            image_id(&source, file, 0x2000, 0x4000, FILE_IMAGE_DOMAIN).unwrap()
        );
        assert_ne!(
            id,
            image_id(&source, file, 0x1000, 0x4000, SYSTEM_IMAGE_DOMAIN).unwrap()
        );

        let system_id = image_id(&source, None, 0x1000, 0x4000, SYSTEM_IMAGE_DOMAIN).unwrap();
        assert_ne!(
            system_id,
            image_id(&other_object, None, 0x1000, 0x4000, SYSTEM_IMAGE_DOMAIN).unwrap()
        );
    }
}

enum LoadError {
    Preparation(Outcome),
    Mapping {
        error: Outcome,
        reservation: Option<ImageReservation>,
    },
}

impl From<Outcome> for LoadError {
    fn from(error: Outcome) -> Self {
        Self::Preparation(error)
    }
}

pub struct SharedModule {
    load_bias: u64,
    pub reservation: ImageReservation,
    summary: Workspace<u8>,
    phdr_len: usize,
    dependencies: Vec<Instance>,
    elf: Arc<ElfLoaded>,
    elf_tls_module: u64,
}

#[derive(Clone)]
pub struct ModuleFinalizer(Arc<ElfLoaded>);

impl ModuleFinalizer {
    pub fn finalize(&self) {
        if self.0.init_state.load(Ordering::Acquire) != 2 {
            return;
        }
        let module = &*self.0.core;
        if let Err(error) = module.state().finalize(|| Module::finalize(module)) {
            log::error!("DSO finalization failed: {error:?}");
        }
    }
}

pub struct ModuleTlsTemplate {
    pub module: u64,
    pub initializer: Vec<u8>,
    pub memory_size: usize,
    pub alignment: usize,
}

impl SharedModule {
    pub fn set_dependencies(&mut self, dependencies: Vec<Instance>) {
        self.dependencies = dependencies;
    }

    pub fn dependencies(&self) -> &[Instance] {
        &self.dependencies
    }

    pub fn dependency(&self) -> ElfDependency {
        self.elf.source.clone()
    }

    pub fn take_dependencies(&mut self) -> Vec<Instance> {
        core::mem::take(&mut self.dependencies)
    }

    pub fn info(&self) -> ImageInfo {
        let (phdr, name) = self.summary.as_slice().split_at(self.phdr_len);
        ImageInfo::new(self.load_bias, phdr, name).with_tls_module(self.tls_module_id())
    }

    pub fn init(&self) -> Result<(), Outcome> {
        self.elf.initialize()
    }

    pub(crate) fn initializer(&self) -> ModuleInitializer {
        ModuleInitializer(self.elf.clone())
    }

    pub fn fini(&self) {
        self.exit_finalizer().finalize();
    }

    pub fn exit_finalizer(&self) -> ModuleFinalizer {
        ModuleFinalizer(self.elf.clone())
    }

    pub fn tls_module(&self) -> Option<u64> {
        let module = self.tls_module_id();
        (module != 0).then_some(module)
    }

    pub fn elf_handle(&self) -> Option<ModuleHandle<NativeArch>> {
        Some(self.elf.core.clone())
    }

    fn tls_module_id(&self) -> u64 {
        self.elf_tls_module
    }
}

/// Typed private scratch backed by VM rather than an allocator requiring the
/// loader's private thread pointer. Only initialized Copy values are exposed.
struct Workspace<T> {
    mapping: Option<MappedMemory>,
    count: usize,
    marker: core::marker::PhantomData<T>,
}

impl<T: Copy> Workspace<T> {
    fn new(count: usize, value: T) -> Result<Self, Outcome> {
        let mapping = if count != 0 {
            let size = count
                .checked_mul(size_of::<T>())
                .ok_or(Outcome::new(Error::LimitExceeded, Stage::Map))?;
            let mut mapping =
                MappedMemory::anonymous(size).map_err(|e| memory_error(e, Stage::Map))?;
            let base = mapping.as_mut_ptr().cast::<T>();
            for index in 0..count {
                unsafe { base.add(index).write(value) };
            }
            Some(mapping)
        } else {
            None
        };
        Ok(Self {
            mapping,
            count,
            marker: core::marker::PhantomData,
        })
    }

    fn as_mut_slice(&mut self) -> &mut [T] {
        self.mapping.as_mut().map_or(&mut [], |mapping| unsafe {
            slice::from_raw_parts_mut(mapping.as_mut_ptr().cast(), self.count)
        })
    }

    fn as_slice(&self) -> &[T] {
        self.mapping.as_ref().map_or(&[], |mapping| unsafe {
            slice::from_raw_parts(mapping.as_ptr().cast(), self.count)
        })
    }
}

pub fn memory_error(error: MemoryError, stage: Stage) -> Outcome {
    let error = match error {
        MemoryError::AccessDenied => Error::AccessDenied,
        MemoryError::InvalidArgument => Error::InvalidArgument,
        MemoryError::Unsupported => Error::UnsupportedFeature,
        _ => Error::SystemError,
    };
    Outcome::new(error, stage)
}
