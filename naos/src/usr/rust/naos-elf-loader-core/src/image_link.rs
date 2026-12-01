//! Transactional, single-image ET_DYN relocation orchestration.

use crate::symbols::{DynamicSymbolObject, resolve_sysv_rela_symbols};
use crate::{DynamicSymbolError, SymbolRelocationError, apply_pt_dynamic_x86_64_relocations};

const ELF64_DYN_ENTRY_SIZE: usize = 16;
const ELF64_RELA_ENTRY_SIZE: usize = 24;
const DT_NULL: i64 = 0;
const DT_PLTRELSZ: i64 = 2;
const DT_RELA: i64 = 7;
const DT_RELASZ: i64 = 8;
const DT_RELAENT: i64 = 9;
const DT_REL: i64 = 17;
const DT_RELSZ: i64 = 18;
const DT_RELENT: i64 = 19;
const DT_PLTREL: i64 = 20;
const DT_JMPREL: i64 = 23;
const DT_TEXTREL: i64 = 22;
const DT_RELRSZ: i64 = 35;
const DT_RELR: i64 = 36;
const DT_RELRENT: i64 = 37;
const DT_FLAGS: i64 = 30;
const DF_TEXTREL: u64 = 0x4;

/// Errors returned by [`link_sysv_et_dyn_image`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageLinkError {
    /// Source metadata and the mutable image do not describe the same span.
    ImageSpanMismatch,
    /// Caller-provided symbol workspaces do not have matching capacities.
    WorkspaceMismatch,
    /// Dynamic metadata or the Rela table is malformed or unsupported.
    Relocation(SymbolRelocationError),
    /// A symbol could not be looked up in the supplied scope.
    Symbol(DynamicSymbolError),
}

/// Resolve and apply one mapped ELF64 x86-64 ET_DYN image's `PT_DYNAMIC` Rela table.
///
/// `image` is the private writable copy that will receive relocations. `requester`
/// is an immutable metadata/symbol view of the same image before relocation (it
/// may be backed by the original file bytes), and `scope` is the ordered SysV
/// lookup scope, including the requester view at its normal precedence position.
/// All views must use the same pre-bias virtual-address coordinate system;
/// `requester.load_bias` is applied to the image's own symbols and relative
/// relocations.
///
/// `resolved_symbols` receives the symbol-indexed values only on success.
/// `symbol_workspace` is scratch storage and may be changed on failure. Both
/// slices must be large enough for every symbol index referenced by the Rela
/// table. The image is unchanged on any returned error: symbol resolution is
/// completed before relocation, and the underlying Rela applier validates every
/// record before its first write. This routine does not map memory, apply final
/// page protections, invoke an entry point, or perform process handoff.
pub fn link_sysv_et_dyn_image(
    image: &mut [u8],
    requester: &DynamicSymbolObject<'_>,
    scope: &[DynamicSymbolObject<'_>],
    resolved_symbols: &mut [Option<u64>],
    symbol_workspace: &mut [Option<u64>],
) -> Result<(), ImageLinkError> {
    if image.len() != requester.image.len() {
        return Err(ImageLinkError::ImageSpanMismatch);
    }
    if resolved_symbols.len() != symbol_workspace.len() {
        return Err(ImageLinkError::WorkspaceMismatch);
    }

    let rela_table = find_dynamic_rela_table(
        image,
        requester.image_vaddr_start,
        requester.dynamic_vaddr,
        requester.dynamic_size,
    )?;
    symbol_workspace.fill(None);
    resolve_sysv_rela_symbols(requester, rela_table, scope, symbol_workspace)
        .map_err(ImageLinkError::Symbol)?;
    apply_pt_dynamic_x86_64_relocations(
        image,
        requester.image_vaddr_start,
        requester.load_bias,
        requester.dynamic_vaddr,
        requester.dynamic_size,
        symbol_workspace,
    )
    .map_err(ImageLinkError::Relocation)?;
    resolved_symbols.copy_from_slice(symbol_workspace);
    Ok(())
}

fn find_dynamic_rela_table<'a>(
    image: &'a [u8],
    image_vaddr_start: u64,
    dynamic_vaddr: u64,
    dynamic_size: u64,
) -> Result<&'a [u8], ImageLinkError> {
    if dynamic_size == 0 || dynamic_size % ELF64_DYN_ENTRY_SIZE as u64 != 0 {
        return Err(ImageLinkError::Relocation(
            SymbolRelocationError::MalformedDynamicTable,
        ));
    }
    let (dynamic_start, dynamic_end) = range(image, image_vaddr_start, dynamic_vaddr, dynamic_size)
        .ok_or(ImageLinkError::Relocation(
            SymbolRelocationError::MalformedDynamicTable,
        ))?;

    let mut rela_address = None;
    let mut rela_size = None;
    let mut rela_entry_size = None;
    let mut terminated = false;
    for entry in image[dynamic_start..dynamic_end].chunks_exact(ELF64_DYN_ENTRY_SIZE) {
        let tag = i64::from_le_bytes(entry[..8].try_into().unwrap());
        let value = u64::from_le_bytes(entry[8..].try_into().unwrap());
        if tag == DT_NULL {
            terminated = true;
            break;
        }
        let slot = match tag {
            DT_RELA => Some(&mut rela_address),
            DT_RELASZ => Some(&mut rela_size),
            DT_RELAENT => Some(&mut rela_entry_size),
            DT_REL | DT_RELSZ | DT_RELENT | DT_RELR | DT_RELRSZ | DT_RELRENT | DT_PLTRELSZ
            | DT_PLTREL | DT_JMPREL | DT_TEXTREL => {
                return Err(ImageLinkError::Relocation(
                    SymbolRelocationError::UnsupportedRelocationFormat,
                ));
            }
            DT_FLAGS if value & DF_TEXTREL != 0 => {
                return Err(ImageLinkError::Relocation(
                    SymbolRelocationError::UnsupportedRelocationFormat,
                ));
            }
            _ => None,
        };
        if let Some(slot) = slot {
            if slot.replace(value).is_some() {
                return Err(ImageLinkError::Relocation(
                    SymbolRelocationError::MalformedDynamicTable,
                ));
            }
        }
    }
    if !terminated {
        return Err(ImageLinkError::Relocation(
            SymbolRelocationError::MalformedDynamicTable,
        ));
    }
    let (address, size, entry_size) = match (rela_address, rela_size, rela_entry_size) {
        (None, None, None) => return Ok(&image[0..0]),
        (Some(address), Some(size), Some(entry_size)) => (address, size, entry_size),
        _ => {
            return Err(ImageLinkError::Relocation(
                SymbolRelocationError::MalformedDynamicTable,
            ));
        }
    };
    if entry_size != ELF64_RELA_ENTRY_SIZE as u64 || size % entry_size != 0 {
        return Err(ImageLinkError::Relocation(
            SymbolRelocationError::UnsupportedRelocationFormat,
        ));
    }
    let (rela_start, rela_end) = range(image, image_vaddr_start, address, size).ok_or(
        ImageLinkError::Relocation(SymbolRelocationError::MalformedTable),
    )?;
    if rela_start < dynamic_end && rela_end > dynamic_start {
        return Err(ImageLinkError::Relocation(
            SymbolRelocationError::RelocationTableOverlap,
        ));
    }
    Ok(&image[rela_start..rela_end])
}

fn range(image: &[u8], image_vaddr_start: u64, address: u64, size: u64) -> Option<(usize, usize)> {
    let start = address.checked_sub(image_vaddr_start)?;
    let end = start.checked_add(size)?;
    if end > image.len() as u64 || end > usize::MAX as u64 {
        return None;
    }
    Some((start as usize, end as usize))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DynamicSymbolObject;
    use std::vec;
    use std::vec::Vec;

    const DT_HASH: i64 = 4;
    const IMAGE_START: u64 = 0x1000;
    const DYNAMIC_VADDR: u64 = 0x1000;
    const DYNAMIC_SIZE: u64 = 10 * ELF64_DYN_ENTRY_SIZE as u64;
    const IMAGE_SIZE: usize = 0x600;
    const HASH_VADDR: u64 = 0x1100;
    const SYMTAB_VADDR: u64 = 0x1120;
    const STRTAB_VADDR: u64 = 0x1180;
    const RELA_VADDR: u64 = 0x1200;
    const TARGET_VADDR: u64 = 0x1300;

    fn put(image: &mut [u8], vaddr: u64, bytes: &[u8]) {
        let start = (vaddr - IMAGE_START) as usize;
        image[start..start + bytes.len()].copy_from_slice(bytes);
    }

    fn dyn_entry(tag: i64, value: u64) -> [u8; ELF64_DYN_ENTRY_SIZE] {
        let mut entry = [0; ELF64_DYN_ENTRY_SIZE];
        entry[..8].copy_from_slice(&tag.to_le_bytes());
        entry[8..].copy_from_slice(&value.to_le_bytes());
        entry
    }

    fn symbol(name: u32, info: u8, section: u16, value: u64) -> [u8; 24] {
        let mut entry = [0; 24];
        entry[..4].copy_from_slice(&name.to_le_bytes());
        entry[4] = info;
        entry[6..8].copy_from_slice(&section.to_le_bytes());
        entry[8..16].copy_from_slice(&value.to_le_bytes());
        entry
    }

    fn rela(target: u64, symbol_index: u32, kind: u32, addend: i64) -> [u8; 24] {
        let mut entry = [0; 24];
        entry[..8].copy_from_slice(&target.to_le_bytes());
        let info = ((symbol_index as u64) << 32) | kind as u64;
        entry[8..16].copy_from_slice(&info.to_le_bytes());
        entry[16..24].copy_from_slice(&addend.to_le_bytes());
        entry
    }

    fn object_image(is_provider: bool, second_reloc_kind: u32) -> Vec<u8> {
        let mut image = vec![0; IMAGE_SIZE];
        let rela_size = if is_provider {
            0
        } else {
            3 * ELF64_RELA_ENTRY_SIZE
        };
        let entries = [
            dyn_entry(DT_HASH, HASH_VADDR),
            dyn_entry(5, STRTAB_VADDR),
            dyn_entry(6, SYMTAB_VADDR),
            dyn_entry(10, 9),
            dyn_entry(11, 24),
            dyn_entry(DT_RELA, RELA_VADDR),
            dyn_entry(DT_RELASZ, rela_size as u64),
            dyn_entry(DT_RELAENT, ELF64_RELA_ENTRY_SIZE as u64),
            dyn_entry(DT_NULL, 0),
            dyn_entry(DT_NULL, 0),
        ];
        for (index, entry) in entries.iter().enumerate() {
            put(
                &mut image,
                DYNAMIC_VADDR + (index * ELF64_DYN_ENTRY_SIZE) as u64,
                entry,
            );
        }
        let mut hash = [0u8; 8 + 1 * 4 + 3 * 4];
        hash[..4].copy_from_slice(&1u32.to_le_bytes());
        hash[4..8].copy_from_slice(&3u32.to_le_bytes());
        hash[8..12].copy_from_slice(&1u32.to_le_bytes());
        hash[16..20].copy_from_slice(&2u32.to_le_bytes());
        hash[20..24].copy_from_slice(&0u32.to_le_bytes());
        put(&mut image, HASH_VADDR, &hash);

        let mut symbols = [0u8; 3 * 24];
        symbols[24..48].copy_from_slice(&symbol(
            1,
            0x12,
            1,
            if is_provider { 0x1500 } else { 0x1400 },
        ));
        symbols[48..72].copy_from_slice(&symbol(
            5,
            0x11,
            if is_provider { 1 } else { 0 },
            if is_provider { 0x1500 } else { 0 },
        ));
        put(&mut image, SYMTAB_VADDR, &symbols);
        put(&mut image, STRTAB_VADDR, b"\0foo\0ext\0");
        if !is_provider {
            put(&mut image, RELA_VADDR, &rela(TARGET_VADDR, 2, 1, 5));
            put(
                &mut image,
                RELA_VADDR + ELF64_RELA_ENTRY_SIZE as u64,
                &rela(TARGET_VADDR + 8, 1, second_reloc_kind, 0),
            );
            put(
                &mut image,
                RELA_VADDR + 2 * ELF64_RELA_ENTRY_SIZE as u64,
                &rela(TARGET_VADDR + 16, 0, 8, 0x1300),
            );
        }
        image
    }

    fn object<'a>(image: &'a [u8], load_bias: u64, dynamic_size: u64) -> DynamicSymbolObject<'a> {
        DynamicSymbolObject {
            image,
            image_vaddr_start: IMAGE_START,
            dynamic_vaddr: DYNAMIC_VADDR,
            dynamic_size,
            load_bias,
        }
    }

    #[test]
    fn resolves_scope_and_relocates_one_image_transactionally() {
        let source = object_image(false, 1);
        let mut destination = source.clone();
        let provider = object_image(true, 8);
        let requester = object(&source, 0x400000, DYNAMIC_SIZE);
        let provider = object(&provider, 0x500000, DYNAMIC_SIZE);
        let resolved_ext = crate::find_sysv_dynamic_symbol(
            provider.image,
            provider.image_vaddr_start,
            provider.dynamic_vaddr,
            provider.dynamic_size,
            b"ext",
        )
        .unwrap();
        assert_eq!(resolved_ext.value, 0x1500);
        let scope = [requester, provider];
        let mut resolved = [Some(0xaaaa); 3];
        let mut scratch = [None; 3];

        link_sysv_et_dyn_image(
            &mut destination,
            &requester,
            &scope,
            &mut resolved,
            &mut scratch,
        )
        .unwrap();

        let first = (TARGET_VADDR - IMAGE_START) as usize;
        assert_eq!(
            u64::from_le_bytes(destination[first..first + 8].try_into().unwrap()),
            0x501505
        );
        assert_eq!(
            u64::from_le_bytes(destination[first + 8..first + 16].try_into().unwrap()),
            0x401400
        );
        assert_eq!(
            u64::from_le_bytes(destination[first + 16..first + 24].try_into().unwrap()),
            0x401300
        );
        assert_eq!(resolved[0], Some(0));
        assert_eq!(resolved[1], Some(0x401400));
        assert_eq!(resolved[2], Some(0x501500));
    }

    #[test]
    fn unsupported_relocation_leaves_image_and_committed_symbols_unchanged() {
        let source = object_image(false, 5);
        let mut destination = source.clone();
        let provider = object_image(true, 8);
        let requester = object(&source, 0x400000, DYNAMIC_SIZE);
        let provider = object(&provider, 0x500000, DYNAMIC_SIZE);
        let scope = [requester, provider];
        let original = destination.clone();
        let mut resolved = [Some(0xaaaa); 3];
        let mut scratch = [Some(0xbbbb); 3];

        assert!(matches!(
            link_sysv_et_dyn_image(
                &mut destination,
                &requester,
                &scope,
                &mut resolved,
                &mut scratch
            ),
            Err(ImageLinkError::Relocation(
                SymbolRelocationError::UnsupportedRelocation
            ))
        ));
        assert_eq!(destination, original);
        assert_eq!(resolved, [Some(0xaaaa); 3]);
    }

    #[test]
    fn missing_provider_fails_closed_without_mutating_image_or_results() {
        let source = object_image(false, 8);
        let mut destination = source.clone();
        let requester = object(&source, 0x400000, DYNAMIC_SIZE);
        let scope = [requester];
        let original = destination.clone();
        let mut resolved = [Some(0xaaaa); 3];
        let mut scratch = [None; 3];

        assert_eq!(
            link_sysv_et_dyn_image(
                &mut destination,
                &requester,
                &scope,
                &mut resolved,
                &mut scratch
            ),
            Err(ImageLinkError::Symbol(DynamicSymbolError::NotFound))
        );
        assert_eq!(destination, original);
        assert_eq!(resolved, [Some(0xaaaa); 3]);
    }

    #[test]
    fn malformed_dynamic_metadata_fails_before_any_image_update() {
        let mut source = object_image(false, 8);
        let mut destination = source.clone();
        // Remove the DT_NULL terminator from the declared dynamic table.
        put(
            &mut source,
            DYNAMIC_VADDR + 8 * ELF64_DYN_ENTRY_SIZE as u64,
            &dyn_entry(99, 0),
        );
        put(
            &mut source,
            DYNAMIC_VADDR + 9 * ELF64_DYN_ENTRY_SIZE as u64,
            &dyn_entry(99, 0),
        );
        put(
            &mut destination,
            DYNAMIC_VADDR + 8 * ELF64_DYN_ENTRY_SIZE as u64,
            &dyn_entry(99, 0),
        );
        put(
            &mut destination,
            DYNAMIC_VADDR + 9 * ELF64_DYN_ENTRY_SIZE as u64,
            &dyn_entry(99, 0),
        );
        let requester = object(&source, 0x400000, DYNAMIC_SIZE);
        let scope = [requester];
        let original = destination.clone();
        let mut resolved = [Some(0xaaaa); 3];
        let mut scratch = [None; 3];

        assert!(matches!(
            link_sysv_et_dyn_image(
                &mut destination,
                &requester,
                &scope,
                &mut resolved,
                &mut scratch
            ),
            Err(ImageLinkError::Relocation(
                SymbolRelocationError::MalformedDynamicTable
            ))
        ));
        assert_eq!(destination, original);
        assert_eq!(resolved, [Some(0xaaaa); 3]);
    }

    #[test]
    fn rejects_mismatched_symbol_workspaces_without_mutation() {
        let source = object_image(false, 8);
        let mut destination = source.clone();
        let requester = object(&source, 0x400000, DYNAMIC_SIZE);
        let scope = [requester];
        let original = destination.clone();
        let mut resolved = [Some(0xaaaa); 3];
        let mut scratch = [None; 2];

        assert_eq!(
            link_sysv_et_dyn_image(
                &mut destination,
                &requester,
                &scope,
                &mut resolved,
                &mut scratch
            ),
            Err(ImageLinkError::WorkspaceMismatch)
        );
        assert_eq!(destination, original);
        assert_eq!(resolved, [Some(0xaaaa); 3]);
    }
}
