#![no_std]
#![allow(unexpected_cfgs)]

//! NaOS user-space ELF linker core facade.
//!
//! Platform mapping, dependency lookup, and TLS integration are layered on top
//! of this `no_std`-configured relocation/loading core.

#[cfg(test)]
extern crate std;

pub use elf_loader::error::MmapError;
pub use elf_loader::memory::{
    ImageMemory, ImageMemoryExt, MappedRegion, RegionAccess, VmAddr, VmOffset,
};
pub use elf_loader::os::{MapFlags, Mmap, PageSize, ProtFlags, SpaceInit, SpaceLayout};
pub use elf_loader::tls::{TlsModule, TlsRegistration, TlsResolver, TlsTemplate};
pub use elf_loader::{
    AddressSpaceId, Domain, LinkContext, Linker, LinkerRun, Loader, LoaderRun, Relocator,
    RelocatorRun, Result,
};

mod dependencies;
mod etdyn_image;
#[cfg(all(target_arch = "x86_64", target_os = "naos"))]
mod image_enter;
mod image_link;
mod initial_stack;
#[cfg(target_os = "naos")]
mod naos_image_mapping;
mod relocation;
mod symbol_relocation;
mod symbols;
pub use dependencies::{ElfDependencies, ElfDependencyError, parse_elf_dependencies};
pub use etdyn_image::{
    ELF_PAGE_SIZE, EtDynImageError, ImageMapping, ImagePlan, LoadedImage, PagePermissions, PageRun,
    group_page_runs, load_sysv_et_dyn_image, plan_sysv_et_dyn_image,
};
#[cfg(all(target_arch = "x86_64", target_os = "naos"))]
pub use image_enter::enter_loaded_sysv_image;
pub use image_link::{ImageLinkError, link_sysv_et_dyn_image};
pub use initial_stack::{AT_NULL, AuxvEntry, InitialStackError, build_sysv_initial_stack};
#[cfg(target_os = "naos")]
pub use naos_image_mapping::{NaosImageMapping, SealedImageSource};
pub use relocation::{
    ELF64_RELA_ENTRY_SIZE, R_X86_64_RELATIVE, RelaEntry, RelativeRelocationError,
    apply_pt_dynamic_relative_relocations, apply_relative_rela_table, apply_relative_relocations,
};
pub use symbol_relocation::{
    SymbolRelocationError, apply_pt_dynamic_x86_64_relocations, apply_x86_64_rela_table,
};
pub use symbols::{
    DynamicSymbol, DynamicSymbolError, DynamicSymbolObject, ResolvedDynamicSymbol,
    find_sysv_dynamic_symbol, find_sysv_dynamic_symbol_in_scope, resolve_sysv_dynamic_symbol_index,
    resolve_sysv_rela_symbols, resolve_sysv_undefined_symbol,
};
