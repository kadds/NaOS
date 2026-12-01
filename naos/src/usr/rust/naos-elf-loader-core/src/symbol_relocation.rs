//! Transactional ELF64 x86-64 Rela application with caller-resolved symbols.

const ELF64_RELA_ENTRY_SIZE: usize = 24;
const R_X86_64_64: u32 = 1;
const R_X86_64_GLOB_DAT: u32 = 6;
const R_X86_64_JUMP_SLOT: u32 = 7;
const R_X86_64_RELATIVE: u32 = 8;
const ELF64_DYN_ENTRY_SIZE: usize = 16;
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

/// Failures applying the supported x86-64 Rela relocation subset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SymbolRelocationError {
    MalformedTable,
    MalformedDynamicTable,
    UnsupportedRelocationFormat,
    RelocationTableOverlap,
    UnsupportedRelocation,
    UnresolvedSymbol,
    TargetOutsideImage,
    ValueOverflow,
}

/// Apply a bounded Rela table using symbol values resolved by the caller.
///
/// `image` is the writable private mapping of one ELF object. Relocation targets
/// and the image span use pre-bias ELF virtual addresses. `symbol_values` is
/// indexed by the ELF relocation symbol index and must contain each resolved
/// symbol's final runtime `S` address (for ET_DYN, the defining object's load
/// bias has already been applied; `SHN_ABS` values are unchanged). Do not pass
/// raw `st_value` for a biased object. `None` represents an unresolved symbol.
/// The supported set is `R_X86_64_RELATIVE`, `R_X86_64_64`,
/// `R_X86_64_GLOB_DAT`, and `R_X86_64_JUMP_SLOT`. Every entry is validated and
/// resolved before any target is mutated.
pub fn apply_x86_64_rela_table(
    image: &mut [u8],
    image_vaddr_start: u64,
    load_bias: u64,
    rela_table: &[u8],
    symbol_values: &[Option<u64>],
) -> Result<(), SymbolRelocationError> {
    if rela_table.len() % ELF64_RELA_ENTRY_SIZE != 0 {
        return Err(SymbolRelocationError::MalformedTable);
    }

    for record in rela_table.chunks_exact(ELF64_RELA_ENTRY_SIZE) {
        let (target, kind, symbol_index, addend) = decode(record);
        validate_and_value(
            image.len(),
            image_vaddr_start,
            load_bias,
            target,
            kind,
            symbol_index,
            addend,
            symbol_values,
        )?;
    }
    for record in rela_table.chunks_exact(ELF64_RELA_ENTRY_SIZE) {
        let (target_vaddr, kind, symbol_index, addend) = decode(record);
        let target = (target_vaddr - image_vaddr_start) as usize;
        let value = relocation_value(load_bias, kind, symbol_index, addend, symbol_values)?;
        image[target..target + 8].copy_from_slice(&value.to_le_bytes());
    }
    Ok(())
}

/// Locate `DT_RELA` in a mapped `PT_DYNAMIC` and apply its supported entries.
///
/// This combines the bounded dynamic metadata parser with the symbol-value
/// table used by [`apply_x86_64_rela_table`]. It rejects REL/RELR/PLT and text
/// relocations, requires a terminating `DT_NULL`, and forbids relocation
/// targets from modifying either the dynamic metadata or Rela source table.
pub fn apply_pt_dynamic_x86_64_relocations(
    image: &mut [u8],
    image_vaddr_start: u64,
    load_bias: u64,
    dynamic_vaddr: u64,
    dynamic_size: u64,
    symbol_values: &[Option<u64>],
) -> Result<(), SymbolRelocationError> {
    if dynamic_size == 0 || dynamic_size % ELF64_DYN_ENTRY_SIZE as u64 != 0 {
        return Err(SymbolRelocationError::MalformedDynamicTable);
    }
    let (dynamic_start, dynamic_end) =
        image_range(image.len(), image_vaddr_start, dynamic_vaddr, dynamic_size)
            .map_err(|_| SymbolRelocationError::MalformedDynamicTable)?;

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
        let destination = match tag {
            DT_RELA => Some(&mut rela_address),
            DT_RELASZ => Some(&mut rela_size),
            DT_RELAENT => Some(&mut rela_entry_size),
            DT_REL | DT_RELSZ | DT_RELENT | DT_RELR | DT_RELRSZ | DT_RELRENT | DT_PLTRELSZ
            | DT_PLTREL | DT_JMPREL | DT_TEXTREL => {
                return Err(SymbolRelocationError::UnsupportedRelocationFormat);
            }
            DT_FLAGS if value & DF_TEXTREL != 0 => {
                return Err(SymbolRelocationError::UnsupportedRelocationFormat);
            }
            _ => None,
        };
        if let Some(destination) = destination {
            if destination.replace(value).is_some() {
                return Err(SymbolRelocationError::MalformedDynamicTable);
            }
        }
    }
    if !terminated {
        return Err(SymbolRelocationError::MalformedDynamicTable);
    }
    let (rela_address, rela_size, rela_entry_size) =
        match (rela_address, rela_size, rela_entry_size) {
            (None, None, None) => return Ok(()),
            (Some(address), Some(size), Some(entry_size)) => (address, size, entry_size),
            _ => return Err(SymbolRelocationError::MalformedDynamicTable),
        };
    if rela_entry_size != ELF64_RELA_ENTRY_SIZE as u64 {
        return Err(SymbolRelocationError::UnsupportedRelocationFormat);
    }
    if rela_size % rela_entry_size != 0 {
        return Err(SymbolRelocationError::MalformedDynamicTable);
    }
    let (rela_start, rela_end) =
        image_range(image.len(), image_vaddr_start, rela_address, rela_size)
            .map_err(|_| SymbolRelocationError::MalformedTable)?;
    if rela_start < dynamic_end && rela_end > dynamic_start {
        return Err(SymbolRelocationError::RelocationTableOverlap);
    }

    for record in image[rela_start..rela_end].chunks_exact(ELF64_RELA_ENTRY_SIZE) {
        let (target_vaddr, kind, symbol_index, addend) = decode(record);
        validate_and_value(
            image.len(),
            image_vaddr_start,
            load_bias,
            target_vaddr,
            kind,
            symbol_index,
            addend,
            symbol_values,
        )?;
        let target_start = (target_vaddr - image_vaddr_start) as usize;
        let target_end = target_start + 8;
        if (target_start < rela_end && target_end > rela_start)
            || (target_start < dynamic_end && target_end > dynamic_start)
        {
            return Err(SymbolRelocationError::RelocationTableOverlap);
        }
    }

    for index in 0..(rela_size as usize / ELF64_RELA_ENTRY_SIZE) {
        let record_start = rela_start + index * ELF64_RELA_ENTRY_SIZE;
        let (target_vaddr, kind, symbol_index, addend) =
            decode(&image[record_start..record_start + ELF64_RELA_ENTRY_SIZE]);
        let target = (target_vaddr - image_vaddr_start) as usize;
        let value = relocation_value(load_bias, kind, symbol_index, addend, symbol_values)?;
        image[target..target + 8].copy_from_slice(&value.to_le_bytes());
    }
    Ok(())
}

fn image_range(
    image_len: usize,
    image_vaddr_start: u64,
    address: u64,
    size: u64,
) -> Result<(usize, usize), ()> {
    let start = address.checked_sub(image_vaddr_start).ok_or(())?;
    let end = start.checked_add(size).ok_or(())?;
    if end > image_len as u64 || end > usize::MAX as u64 {
        return Err(());
    }
    Ok((start as usize, end as usize))
}

fn decode(record: &[u8]) -> (u64, u32, u32, i64) {
    let target = u64::from_le_bytes(record[0..8].try_into().unwrap());
    let info = u64::from_le_bytes(record[8..16].try_into().unwrap());
    let addend = i64::from_le_bytes(record[16..24].try_into().unwrap());
    (target, info as u32, (info >> 32) as u32, addend)
}

#[allow(clippy::too_many_arguments)]
fn validate_and_value(
    image_len: usize,
    image_vaddr_start: u64,
    load_bias: u64,
    target: u64,
    kind: u32,
    symbol_index: u32,
    addend: i64,
    symbol_values: &[Option<u64>],
) -> Result<(), SymbolRelocationError> {
    let offset = target
        .checked_sub(image_vaddr_start)
        .ok_or(SymbolRelocationError::TargetOutsideImage)?;
    let end = offset
        .checked_add(8)
        .ok_or(SymbolRelocationError::TargetOutsideImage)?;
    if end > image_len as u64 {
        return Err(SymbolRelocationError::TargetOutsideImage);
    }
    relocation_value(load_bias, kind, symbol_index, addend, symbol_values).map(|_| ())
}

fn relocation_value(
    load_bias: u64,
    kind: u32,
    symbol_index: u32,
    addend: i64,
    symbol_values: &[Option<u64>],
) -> Result<u64, SymbolRelocationError> {
    match kind {
        R_X86_64_RELATIVE => {
            if symbol_index != 0 {
                return Err(SymbolRelocationError::UnsupportedRelocation);
            }
            add_signed(load_bias, addend).ok_or(SymbolRelocationError::ValueOverflow)
        }
        R_X86_64_64 => {
            let symbol = resolve(symbol_index, symbol_values)?;
            add_signed(symbol, addend).ok_or(SymbolRelocationError::ValueOverflow)
        }
        R_X86_64_GLOB_DAT | R_X86_64_JUMP_SLOT => resolve(symbol_index, symbol_values),
        _ => Err(SymbolRelocationError::UnsupportedRelocation),
    }
}

fn resolve(symbol_index: u32, symbol_values: &[Option<u64>]) -> Result<u64, SymbolRelocationError> {
    symbol_values
        .get(symbol_index as usize)
        .copied()
        .flatten()
        .ok_or(SymbolRelocationError::UnresolvedSymbol)
}

fn add_signed(value: u64, addend: i64) -> Option<u64> {
    if addend >= 0 {
        value.checked_add(addend as u64)
    } else {
        value.checked_sub(addend.unsigned_abs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IMAGE_START: u64 = 0x4000;

    const DYNAMIC_OFFSET: usize = 0x20;
    const RELA_OFFSET: usize = 0x100;
    const TARGET_OFFSET: usize = 0x180;

    fn rela(target: u64, symbol: u32, kind: u32, addend: i64) -> [u8; ELF64_RELA_ENTRY_SIZE] {
        let mut bytes = [0; ELF64_RELA_ENTRY_SIZE];
        bytes[..8].copy_from_slice(&target.to_le_bytes());
        let info = ((symbol as u64) << 32) | kind as u64;
        bytes[8..16].copy_from_slice(&info.to_le_bytes());
        bytes[16..24].copy_from_slice(&addend.to_le_bytes());
        bytes
    }

    fn dyn_entry(tag: i64, value: u64) -> [u8; ELF64_DYN_ENTRY_SIZE] {
        let mut bytes = [0; ELF64_DYN_ENTRY_SIZE];
        bytes[..8].copy_from_slice(&tag.to_le_bytes());
        bytes[8..].copy_from_slice(&value.to_le_bytes());
        bytes
    }

    fn dynamic_image(records: &[[u8; ELF64_RELA_ENTRY_SIZE]]) -> [u8; 0x200] {
        let mut image = [0; 0x200];
        let rela_size = records.len() * ELF64_RELA_ENTRY_SIZE;
        for (index, record) in records.iter().enumerate() {
            let start = RELA_OFFSET + index * ELF64_RELA_ENTRY_SIZE;
            image[start..start + ELF64_RELA_ENTRY_SIZE].copy_from_slice(record);
        }
        let dynamic = [
            dyn_entry(DT_RELA, IMAGE_START + RELA_OFFSET as u64),
            dyn_entry(DT_RELASZ, rela_size as u64),
            dyn_entry(DT_RELAENT, ELF64_RELA_ENTRY_SIZE as u64),
            dyn_entry(DT_NULL, 0),
        ];
        for (index, entry) in dynamic.iter().enumerate() {
            let start = DYNAMIC_OFFSET + index * ELF64_DYN_ENTRY_SIZE;
            image[start..start + ELF64_DYN_ENTRY_SIZE].copy_from_slice(entry);
        }
        image
    }

    #[test]
    fn applies_relative_absolute_global_and_plt_relocations() {
        let table = [
            rela(IMAGE_START, 0, R_X86_64_RELATIVE, -0x10),
            rela(IMAGE_START + 8, 1, R_X86_64_64, 0x20),
            rela(IMAGE_START + 16, 2, R_X86_64_GLOB_DAT, 0),
            rela(IMAGE_START + 24, 1, R_X86_64_JUMP_SLOT, 0),
        ]
        .concat();
        let mut image = [0u8; 32];
        apply_x86_64_rela_table(
            &mut image,
            IMAGE_START,
            0x10000,
            &table,
            &[Some(0), Some(0x2000), Some(0x3000)],
        )
        .unwrap();
        let values: [u64; 4] = core::array::from_fn(|index| {
            u64::from_le_bytes(image[index * 8..index * 8 + 8].try_into().unwrap())
        });
        assert_eq!(values, [0xfff0, 0x2020, 0x3000, 0x2000]);
    }

    #[test]
    fn rejects_late_missing_or_unsupported_symbol_without_partial_writes() {
        for bad_record in [
            rela(IMAGE_START + 8, 9, R_X86_64_64, 0),
            rela(IMAGE_START + 8, 1, 99, 0),
        ] {
            let mut table = rela(IMAGE_START, 0, R_X86_64_RELATIVE, 0).to_vec();
            table.extend_from_slice(&bad_record);
            let mut image = [0xa5; 16];
            let before = image;
            assert!(
                apply_x86_64_rela_table(
                    &mut image,
                    IMAGE_START,
                    0x1000,
                    &table,
                    &[Some(0), Some(0x2000)]
                )
                .is_err()
            );
            assert_eq!(image, before);
        }
    }

    #[test]
    fn locates_dynamic_rela_table_and_applies_symbolic_relocations() {
        let mut image = dynamic_image(&[
            rela(IMAGE_START + TARGET_OFFSET as u64, 1, R_X86_64_64, 5),
            rela(
                IMAGE_START + TARGET_OFFSET as u64 + 8,
                0,
                R_X86_64_RELATIVE,
                7,
            ),
        ]);
        apply_pt_dynamic_x86_64_relocations(
            &mut image,
            IMAGE_START,
            0x10000,
            IMAGE_START + DYNAMIC_OFFSET as u64,
            4 * ELF64_DYN_ENTRY_SIZE as u64,
            &[Some(0), Some(0x4000)],
        )
        .unwrap();
        assert_eq!(
            u64::from_le_bytes(image[TARGET_OFFSET..TARGET_OFFSET + 8].try_into().unwrap()),
            0x4005
        );
        assert_eq!(
            u64::from_le_bytes(
                image[TARGET_OFFSET + 8..TARGET_OFFSET + 16]
                    .try_into()
                    .unwrap()
            ),
            0x10007
        );
    }

    #[test]
    fn rejects_dynamic_metadata_and_late_symbol_errors_transactionally() {
        let mut image = dynamic_image(&[
            rela(IMAGE_START + TARGET_OFFSET as u64, 0, R_X86_64_RELATIVE, 1),
            rela(IMAGE_START + TARGET_OFFSET as u64 + 8, 9, R_X86_64_64, 0),
        ]);
        let before = image;
        assert_eq!(
            apply_pt_dynamic_x86_64_relocations(
                &mut image,
                IMAGE_START,
                0x10000,
                IMAGE_START + DYNAMIC_OFFSET as u64,
                4 * ELF64_DYN_ENTRY_SIZE as u64,
                &[Some(0)]
            ),
            Err(SymbolRelocationError::UnresolvedSymbol)
        );
        assert_eq!(image, before);

        let mut malformed = dynamic_image(&[]);
        malformed[DYNAMIC_OFFSET..DYNAMIC_OFFSET + ELF64_DYN_ENTRY_SIZE]
            .copy_from_slice(&dyn_entry(DT_REL, IMAGE_START + RELA_OFFSET as u64));
        assert_eq!(
            apply_pt_dynamic_x86_64_relocations(
                &mut malformed,
                IMAGE_START,
                0,
                IMAGE_START + DYNAMIC_OFFSET as u64,
                4 * ELF64_DYN_ENTRY_SIZE as u64,
                &[Some(0)]
            ),
            Err(SymbolRelocationError::UnsupportedRelocationFormat)
        );

        let mut duplicate = dynamic_image(&[]);
        duplicate[DYNAMIC_OFFSET + ELF64_DYN_ENTRY_SIZE..DYNAMIC_OFFSET + 2 * ELF64_DYN_ENTRY_SIZE]
            .copy_from_slice(&dyn_entry(DT_RELA, 0));
        assert_eq!(
            apply_pt_dynamic_x86_64_relocations(
                &mut duplicate,
                IMAGE_START,
                0,
                IMAGE_START + DYNAMIC_OFFSET as u64,
                4 * ELF64_DYN_ENTRY_SIZE as u64,
                &[Some(0)]
            ),
            Err(SymbolRelocationError::MalformedDynamicTable)
        );
        let mut textrel = dynamic_image(&[]);
        textrel[DYNAMIC_OFFSET + ELF64_DYN_ENTRY_SIZE..DYNAMIC_OFFSET + 2 * ELF64_DYN_ENTRY_SIZE]
            .copy_from_slice(&dyn_entry(DT_FLAGS, DF_TEXTREL));
        assert_eq!(
            apply_pt_dynamic_x86_64_relocations(
                &mut textrel,
                IMAGE_START,
                0,
                IMAGE_START + DYNAMIC_OFFSET as u64,
                4 * ELF64_DYN_ENTRY_SIZE as u64,
                &[Some(0)]
            ),
            Err(SymbolRelocationError::UnsupportedRelocationFormat)
        );
    }

    #[test]
    fn rejects_dynamic_table_overlap_and_missing_terminator() {
        for target in [
            IMAGE_START + RELA_OFFSET as u64,
            IMAGE_START + DYNAMIC_OFFSET as u64,
        ] {
            let mut image = dynamic_image(&[rela(target, 0, R_X86_64_RELATIVE, 0)]);
            assert_eq!(
                apply_pt_dynamic_x86_64_relocations(
                    &mut image,
                    IMAGE_START,
                    0x10000,
                    IMAGE_START + DYNAMIC_OFFSET as u64,
                    4 * ELF64_DYN_ENTRY_SIZE as u64,
                    &[Some(0)]
                ),
                Err(SymbolRelocationError::RelocationTableOverlap)
            );
        }

        let mut no_null = dynamic_image(&[]);
        no_null
            [DYNAMIC_OFFSET + 3 * ELF64_DYN_ENTRY_SIZE..DYNAMIC_OFFSET + 4 * ELF64_DYN_ENTRY_SIZE]
            .copy_from_slice(&dyn_entry(DT_RELAENT, ELF64_RELA_ENTRY_SIZE as u64));
        assert_eq!(
            apply_pt_dynamic_x86_64_relocations(
                &mut no_null,
                IMAGE_START,
                0,
                IMAGE_START + DYNAMIC_OFFSET as u64,
                4 * ELF64_DYN_ENTRY_SIZE as u64,
                &[Some(0)]
            ),
            Err(SymbolRelocationError::MalformedDynamicTable)
        );
    }

    #[test]
    fn rejects_malformed_extent_target_overflow_and_wrong_relative_symbol() {
        let mut image = [0xa5; 8];
        assert_eq!(
            apply_x86_64_rela_table(&mut image, IMAGE_START, 0x1000, &[0; 23], &[Some(0)]),
            Err(SymbolRelocationError::MalformedTable)
        );
        for (record, bias, expected) in [
            (
                rela(IMAGE_START + 1, 0, R_X86_64_RELATIVE, 0),
                0,
                SymbolRelocationError::TargetOutsideImage,
            ),
            (
                rela(IMAGE_START, 1, R_X86_64_RELATIVE, 0),
                0,
                SymbolRelocationError::UnsupportedRelocation,
            ),
            (
                rela(IMAGE_START, 0, R_X86_64_RELATIVE, -1),
                0,
                SymbolRelocationError::ValueOverflow,
            ),
        ] {
            let before = image;
            assert_eq!(
                apply_x86_64_rela_table(
                    &mut image,
                    IMAGE_START,
                    bias,
                    &record,
                    &[Some(0), Some(1)]
                ),
                Err(expected)
            );
            assert_eq!(image, before);
        }
    }
}
