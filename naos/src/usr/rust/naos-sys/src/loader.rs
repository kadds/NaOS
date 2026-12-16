//! In-process loader ABI shared with <naos/loader.h>.

use core::ffi::{c_char, c_void};
use core::mem::{align_of, offset_of, size_of};

pub const AT_NAOS_RUNTIME: usize = 0x6000_0002;
pub const ABI_MAJOR: u16 = 1;
pub const ABI_MINOR: u16 = 0;
pub const BASE_RUNTIME_SET_ID: u64 = 1;
pub const NOW: u32 = 2;
pub const MAX_NAME: usize = 1024;
pub const IMAGE_ID_SIZE: usize = 48;

pub const FEATURE_NAME: u64 = 1 << 0;
pub const FEATURE_IMAGE: u64 = 1 << 1;
pub const FEATURE_MODULE_INFO: u64 = 1 << 2;
pub const FEATURE_THREAD_LIFECYCLE: u64 = 1 << 3;
pub const FEATURE_DYNAMIC_TLS: u64 = 1 << 4;
pub const FEATURE_DIAGNOSTICS: u64 = 1 << 5;

pub type Module = u64;
// Opaque runtime identity bytes. Filesystem sources encode device, inode,
// content generation, view range, and source domain. Other sources use the
// kernel object ID. This is not an image digest or authority.
// Capability handle generations are excluded because duplicating one object
// creates a different handle generation.
pub type ImageId = [u8; IMAGE_ID_SIZE];

#[repr(u32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Ok,
    UnsupportedRuntime,
    UnsupportedFeature,
    InvalidArgument,
    AccessDenied,
    InvalidElf,
    MissingDependency,
    UnresolvedSymbol,
    LimitExceeded,
    OutOfMemory,
    InvalidHandle,
    ReentrantOperation,
    Busy,
    IdentityConflict,
    DependencyCycle,
    BufferTooSmall,
    SystemError,
}

#[repr(u32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stage {
    None,
    Runtime,
    Source,
    Parse,
    Dependencies,
    Reserve,
    Map,
    Relocate,
    Protect,
    Tls,
    Init,
    Lookup,
    Snapshot,
    Close,
    Release,
}

// Keep raw enum values at the calling boundary so an unknown status from
// another build cannot produce an invalid Rust enum discriminant.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Outcome {
    pub error: u32,
    pub stage: u32,
    pub transport_status: u32,
    pub protocol_error: u32,
}

impl Outcome {
    pub const OK: Self = Self::new(Error::Ok, Stage::None);

    pub const fn new(error: Error, stage: Stage) -> Self {
        Self {
            error: error as u32,
            stage: stage as u32,
            transport_status: 0,
            protocol_error: 0,
        }
    }

    pub const fn into_result(self) -> Result<(), Self> {
        if self.error == Error::Ok as u32 {
            Ok(())
        } else {
            Err(self)
        }
    }
}

#[repr(C)]
pub struct Image {
    pub struct_size: u32,
    pub reserved: u32,
    pub view: crate::Handle,
    pub offset: u64,
    pub length: u64,
}

#[repr(C)]
pub struct Address {
    pub struct_size: u32,
    pub reserved: u32,
    pub image_name: *const c_char,
    pub image_base: usize,
    pub symbol_name: *const c_char,
    pub symbol_address: usize,
}

#[repr(C)]
pub struct Phdr {
    pub struct_size: u32,
    pub phnum: u32,
    pub load_bias: usize,
    pub name: *const c_char,
    pub phdr: *const c_void,
    pub adds: u64,
    pub subs: u64,
    pub tls_module: u64,
    pub tls_address: *mut c_void,
}

pub type PhdrCallback = unsafe extern "C" fn(*const Phdr, *mut c_void) -> i32;
pub type OpenName =
    unsafe extern "C" fn(*mut c_void, *const u8, usize, u32, *mut Module) -> Outcome;
pub type OpenImage = unsafe extern "C" fn(*mut c_void, *const Image, u32, *mut Module) -> Outcome;
pub type OpenMain = unsafe extern "C" fn(*mut c_void, u32, *mut Module) -> Outcome;
pub type Lookup =
    unsafe extern "C" fn(*mut c_void, Module, *const u8, usize, *mut usize) -> Outcome;
pub type Close = unsafe extern "C" fn(*mut c_void, Module) -> Outcome;
pub type AddressInfo = unsafe extern "C" fn(*mut c_void, usize, *mut Address) -> Outcome;
pub type IteratePhdr =
    unsafe extern "C" fn(*mut c_void, Option<PhdrCallback>, *mut c_void, *mut i32) -> Outcome;
pub type TakeError = unsafe extern "C" fn(*mut c_void, *mut u8, usize, *mut usize) -> Outcome;
pub type TlsGetAddr = unsafe extern "C" fn(*mut c_void, u64, u64, usize, *mut usize) -> Outcome;
pub type DsoRetain = unsafe extern "C" fn(*mut c_void, usize, *mut u64) -> Outcome;
pub type DsoRelease = unsafe extern "C" fn(*mut c_void, u64) -> Outcome;
pub type Diagnostics =
    unsafe extern "C" fn(*mut c_void, *mut Stats, *mut ModuleInfo, usize) -> Outcome;

#[repr(u32)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ModuleState {
    #[default]
    Loading,
    Live,
    Failed,
    Retiring,
    ReleasePending,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ModuleInfo {
    pub image_id: ImageId,
    pub generation: u64,
    pub reserved_bytes: u64,
    pub state: ModuleState,
    pub last_failure_stage: u32,
    pub resident: u32,
    pub opens: u32,
    pub dependents: u32,
    pub waiters: u32,
    pub pins: u32,
    pub reserved: u32,
}

impl Default for ModuleInfo {
    fn default() -> Self {
        Self {
            image_id: [0; IMAGE_ID_SIZE],
            generation: 0,
            reserved_bytes: 0,
            state: ModuleState::default(),
            last_failure_stage: 0,
            resident: 0,
            opens: 0,
            dependents: 0,
            waiters: 0,
            pins: 0,
            reserved: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct Stats {
    pub module_count: u64,
    pub tls_blocks: u64,
    pub tls_mapped_bytes: u64,
    pub tls_peak_bytes: u64,
    pub tls_maps: u64,
    pub tls_unmaps: u64,
}

#[repr(C)]
pub struct Api {
    pub header: TableHeader,
    pub features: u64,
    pub context: *mut c_void,
    pub open_name: Option<OpenName>,
    pub open_image: Option<OpenImage>,
    pub open_main: Option<OpenMain>,
    pub lookup: Option<Lookup>,
    pub close: Option<Close>,
    pub address_info: Option<AddressInfo>,
    pub iterate_phdr: Option<IteratePhdr>,
    pub take_error: Option<TakeError>,
    pub tls_get_addr: Option<TlsGetAddr>,
    pub dso_retain: Option<DsoRetain>,
    pub dso_release: Option<DsoRelease>,
    pub diagnostics: Option<Diagnostics>,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct TableHeader {
    pub struct_size: u32,
    pub abi_major: u16,
    pub abi_minor: u16,
}

impl TableHeader {
    pub const fn for_type<T>() -> Self {
        Self {
            struct_size: size_of::<T>() as u32,
            abi_major: ABI_MAJOR,
            abi_minor: ABI_MINOR,
        }
    }

    fn covers<T>(self) -> bool {
        self.struct_size >= size_of::<T>() as u32
    }
}

pub type ThreadExitRegister = unsafe extern "C" fn(
    Option<unsafe extern "C" fn(*mut c_void)>,
    *mut c_void,
    *mut c_void,
) -> i32;
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SourceIdentity {
    pub kind: u32,
    pub reserved: u32,
    pub device: u64,
    pub inode: u64,
    pub generation: u64,
}

pub const SOURCE_SYSTEM_OBJECT: u32 = 0;
pub const SOURCE_FILESYSTEM_FILE: u32 = 1;

pub type SnapshotPath =
    unsafe extern "C" fn(*const u8, usize, *mut crate::Handle, *mut SourceIdentity) -> Outcome;
pub type InstallPathResolver = unsafe extern "C" fn(*mut c_void, Option<SnapshotPath>) -> Outcome;

pub const THREAD_PREPARE: u32 = 1;
pub const THREAD_START: u32 = 2;
pub const THREAD_CANCEL: u32 = 3;
pub const THREAD_EXIT: u32 = 4;
pub const PROCESS_EXIT: u32 = 5;

#[repr(C)]
pub struct LifecycleApi {
    pub header: TableHeader,
    pub install_path_resolver: Option<InstallPathResolver>,
    pub thread_event: Option<unsafe extern "C" fn(*mut c_void, u32, usize) -> Outcome>,
    pub begin_fork: Option<unsafe extern "C" fn(*mut c_void) -> Outcome>,
    pub finish_fork: Option<unsafe extern "C" fn(*mut c_void, u32) -> Outcome>,
    pub install_thread_exit:
        Option<unsafe extern "C" fn(*mut c_void, Option<ThreadExitRegister>) -> Outcome>,
}

#[repr(C)]
pub struct RuntimeDescriptor {
    pub header: TableHeader,
    pub required_features: u64,
    pub supported_features: u64,
    pub exec_generation: u64,
    pub runtime_set_id: u64,
    pub loader_api: *const Api,
    pub tls_provider: *const TableHeader,
    pub lifecycle_api: *const LifecycleApi,
    pub tls_layout_id: u32,
    pub allocator_abi: u32,
    pub main_image_id: ImageId,
}

/// Validate the known V1 prefixes, startup identity, and feature negotiation.
///
/// # Safety
///
/// The caller must establish the descriptor and table provenance with the CRT
/// handoff and check that their prefixes are readable and their entry points
/// are executable in the loader mapping. The tables must remain immutable
/// for the lifetime of the returned reference.
pub unsafe fn validate<'a>(
    descriptor: *const RuntimeDescriptor,
    exec_generation: u64,
    runtime_set_id: u64,
    consumer_features: u64,
    required_features: u64,
) -> Result<&'a Api, Outcome> {
    let unsupported = Outcome::new(Error::UnsupportedRuntime, Stage::Runtime);
    if descriptor.is_null() || !descriptor.is_aligned() {
        return Err(unsupported);
    }
    let header = unsafe { descriptor.cast::<TableHeader>().read() };
    if !header.covers::<RuntimeDescriptor>() {
        return Err(unsupported);
    }
    let descriptor = unsafe { &*descriptor };
    if exec_generation == 0
        || runtime_set_id == 0
        || descriptor.exec_generation != exec_generation
        || descriptor.runtime_set_id != runtime_set_id
        || descriptor.required_features & !consumer_features != 0
        || required_features & !descriptor.supported_features != 0
        || descriptor.loader_api.is_null()
        || !descriptor.loader_api.is_aligned()
    {
        return Err(unsupported);
    }
    let header = unsafe { descriptor.loader_api.cast::<TableHeader>().read() };
    if !header.covers::<Api>() {
        return Err(unsupported);
    }
    let api = unsafe { &*descriptor.loader_api };
    if api.features & !descriptor.supported_features != 0
        || required_features & !api.features != 0
        || api.context.is_null()
        || api.open_main.is_none()
        || api.lookup.is_none()
        || api.close.is_none()
        || api.take_error.is_none()
        || (api.features & FEATURE_NAME != 0 && api.open_name.is_none())
        || (api.features & FEATURE_IMAGE != 0 && api.open_image.is_none())
        || (api.features & FEATURE_DIAGNOSTICS != 0 && api.diagnostics.is_none())
        || (api.features & FEATURE_MODULE_INFO != 0
            && (api.address_info.is_none() || api.iterate_phdr.is_none()))
        || (api.features & FEATURE_DYNAMIC_TLS != 0
            && (api.tls_get_addr.is_none()
                || api.dso_retain.is_none()
                || api.dso_release.is_none()))
    {
        return Err(unsupported);
    }
    Ok(api)
}

const _: () = {
    assert!(size_of::<Outcome>() == 16);
    assert!(size_of::<TableHeader>() == 8);
};

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<LifecycleApi>() == 48);
    assert!(offset_of!(LifecycleApi, thread_event) == 16);
    assert!(size_of::<Image>() == 32);
    assert!(size_of::<Address>() == 40);
    assert!(size_of::<Phdr>() == 64);
    assert!(size_of::<ModuleInfo>() == 96);
    assert!(size_of::<Stats>() == 48);
    assert!(size_of::<Api>() == 120);
    assert!(offset_of!(Api, diagnostics) == 112);
    assert!(size_of::<RuntimeDescriptor>() == 120);
    assert!(align_of::<Api>() == 8);
    assert!(align_of::<RuntimeDescriptor>() == 8);
    assert!(offset_of!(Image, view) == 8);
    assert!(offset_of!(Image, offset) == 16);
    assert!(offset_of!(Image, length) == 24);
    assert!(offset_of!(Address, image_name) == 8);
    assert!(offset_of!(Phdr, tls_address) == 56);
    assert!(offset_of!(Api, context) == 16);
    assert!(offset_of!(Api, open_name) == 24);
    assert!(offset_of!(Api, take_error) == 80);
    assert!(offset_of!(Api, tls_get_addr) == 88);
    assert!(offset_of!(RuntimeDescriptor, exec_generation) == 24);
    assert!(offset_of!(RuntimeDescriptor, loader_api) == 40);
    assert!(offset_of!(RuntimeDescriptor, main_image_id) == 72);
};

const _: () = {
    assert!(size_of::<SourceIdentity>() == 32);
    assert!(IMAGE_ID_SIZE == 48);
    assert!(offset_of!(SourceIdentity, device) == 8);
    assert!(offset_of!(SourceIdentity, inode) == 16);
    assert!(offset_of!(SourceIdentity, generation) == 24);
};
