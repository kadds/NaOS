#![no_std]
#![allow(unexpected_cfgs)]

//! NaOS user-space ELF linker core facade.
//!
//! Platform mapping, dependency lookup, and TLS integration are layered on top
//! of this `no_std`-configured relocation/loading core.

extern crate alloc;

#[cfg(test)]
extern crate std;

pub use elf_loader::Result as ElfLoaderResult;
pub use elf_loader::arch::NativeArch;
pub use elf_loader::elf::{ElfSectionIndex, ElfSymbolBind, ElfSymbolType};
pub use elf_loader::error::IoError;
pub use elf_loader::error::MmapError;
pub use elf_loader::error::{CodeError, TlsError};
pub use elf_loader::image::{
    LoadedCore, LoadedExec, Module, ModuleHandle, SymbolName, SyntheticModule, SyntheticSymbol,
};
pub use elf_loader::input::{ElfBinary, ElfReader, FileBacking, ModuleSourceId, Path, PathBuf};
pub use elf_loader::linker::{
    KeyResolver, LoadResult, ModuleId, ModuleKey, PublishedLoad, ResolveInput, ResolveRequest,
    ResolvedDependency, ResolvedKey,
};
pub use elf_loader::memory::{
    ImageMemory, ImageMemoryExt, MappedRegion, RegionAccess, VmAddr, VmOffset,
};
pub use elf_loader::observer::{
    DynamicRelocatedEvent, LinkerObserver, LoadObserver, RelocationObserver,
};
pub use elf_loader::os::{
    MadviseAdvice, MapFlags, Mmap, PageSize, ProtFlags, SpaceInit, SpaceLayout,
};
pub use elf_loader::runtime::{CodeContext, CodeExecutor, NativeCodeExecutor};
pub use elf_loader::tls::{
    TlsBinding, TlsIndex, TlsInfo, TlsModule, TlsModuleId, TlsRegistration, TlsRequest,
    TlsResolver, TlsTemplate, TlsTpOffset,
};
pub use elf_loader::{
    AddressSpaceId, Domain, LinkContext, Linker, LinkerRun, Loader, LoaderRun, Relocator,
    RelocatorRun, Result,
};

#[cfg(all(target_arch = "x86_64", target_os = "naos"))]
mod image_enter;
mod initial_stack;
mod metadata_scan;
#[cfg(all(target_arch = "x86_64", target_os = "naos"))]
pub use image_enter::enter_sysv_image;
pub use initial_stack::{AT_NULL, AuxvEntry, InitialStackError, build_sysv_initial_stack};
pub use metadata_scan::{
    ElfMetadataScanError, ScannedDependencies, ScannedProgramHeader, ScannedProgramHeaders,
    encode_program_headers, scan_dynamic_dependencies, scan_program_headers, validate_image_policy,
};

/// Base page size used by the x86-64 NaOS image mapper.
pub const ELF_PAGE_SIZE: u64 = 4096;
