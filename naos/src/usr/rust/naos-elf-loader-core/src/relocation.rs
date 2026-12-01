//! A fail-closed helper for the first x86-64 ET_DYN relocation stage.
//!
//! The loader crate's general relocation engine is responsible for symbol-based
//! relocation. This helper covers only symbol-free `R_X86_64_RELATIVE` entries,
//! which are sufficient for an image to relocate itself before other runtime
//! services are available.

/// ELF x86-64 relocation kind `R_X86_64_RELATIVE`.
pub const R_X86_64_RELATIVE: u32 = 8;

/// Size of one ELF64 `Rela` record, in bytes.
pub const ELF64_RELA_ENTRY_SIZE: usize = 24;

const ELF64_DYN_ENTRY_SIZE: usize = 16;
const DT_NULL: i64 = 0;
const DT_RELA: i64 = 7;
const DT_RELASZ: i64 = 8;
const DT_RELAENT: i64 = 9;
const DT_REL: i64 = 17;
const DT_RELSZ: i64 = 18;
const DT_RELENT: i64 = 19;
const DT_RELR: i64 = 36;
const DT_RELRSZ: i64 = 35;
const DT_RELRENT: i64 = 37;
const DT_PLTRELSZ: i64 = 2;
const DT_PLTREL: i64 = 20;
const DT_JMPREL: i64 = 23;
const DT_TEXTREL: i64 = 22;
const DT_FLAGS: i64 = 30;
const DF_TEXTREL: u64 = 0x4;

/// One ELF64 Rela entry as decoded from the dynamic relocation table.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RelaEntry {
    /// Relocation target virtual address before applying the load bias.
    pub offset: u64,
    /// ELF `r_info` (symbol index in the high 32 bits, type in the low 32 bits).
    pub info: u64,
    /// Signed relocation addend.
    pub addend: i64,
}

/// Failure applying a restricted relative relocation table.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RelativeRelocationError {
    MalformedTable,
    MalformedDynamicTable,
    UnsupportedRelocation,
    UnsupportedRelocationFormat,
    RelocationTableOverlap,
    TargetOutsideImage,
    RelocationValueOverflow,
}

/// Apply only symbol-index-zero `R_X86_64_RELATIVE` relocations to an image.
///
/// `image` contains the contiguous mapped image bytes beginning at the original
/// (unbiased) virtual address `image_vaddr_start`. The load bias is applied to
/// relocation values, while `r_offset` is interpreted relative to that image.
/// The function validates the complete table before writing any target, so an
/// invalid entry leaves the image unchanged.
pub fn apply_relative_relocations(
    image: &mut [u8],
    image_vaddr_start: u64,
    load_bias: u64,
    relocations: &[RelaEntry],
) -> Result<(), RelativeRelocationError> {
    for relocation in relocations {
        validate_relocation(image.len(), image_vaddr_start, load_bias, *relocation)?;
    }

    for relocation in relocations {
        let target = (relocation.offset - image_vaddr_start) as usize;
        let value = relocation_value(load_bias, relocation.addend)
            .ok_or(RelativeRelocationError::RelocationValueOverflow)?;
        image[target..target + core::mem::size_of::<u64>()].copy_from_slice(&value.to_le_bytes());
    }
    Ok(())
}

/// Decode and apply a raw ELF64 Rela table containing only relative relocations.
///
/// The byte table must be a whole number of 24-byte records. Records are read
/// as little-endian x86-64 ELF fields and are validated in full before writes.
pub fn apply_relative_rela_table(
    image: &mut [u8],
    image_vaddr_start: u64,
    load_bias: u64,
    rela_table: &[u8],
) -> Result<(), RelativeRelocationError> {
    if rela_table.len() % ELF64_RELA_ENTRY_SIZE != 0 {
        return Err(RelativeRelocationError::MalformedTable);
    }

    for raw_rela in rela_table.chunks_exact(ELF64_RELA_ENTRY_SIZE) {
        validate_relocation(
            image.len(),
            image_vaddr_start,
            load_bias,
            decode_rela(raw_rela),
        )?;
    }

    for raw_rela in rela_table.chunks_exact(ELF64_RELA_ENTRY_SIZE) {
        let relocation = decode_rela(raw_rela);
        let target = (relocation.offset - image_vaddr_start) as usize;
        let value = relocation_value(load_bias, relocation.addend)
            .ok_or(RelativeRelocationError::RelocationValueOverflow)?;
        image[target..target + core::mem::size_of::<u64>()].copy_from_slice(&value.to_le_bytes());
    }
    Ok(())
}

/// Locate the standard ELF64 Rela table in a mapped `PT_DYNAMIC` table and
/// apply its symbol-free relative relocations in place.
///
/// All addresses in `image`, `PT_DYNAMIC`, and `DT_RELA` use pre-bias ELF
/// virtual addresses. The mapped image slice includes the full reserved span.
/// Unsupported REL/RELR/PLT formats, text relocations, and malformed dynamic metadata fail closed.
pub fn apply_pt_dynamic_relative_relocations(
    image: &mut [u8],
    image_vaddr_start: u64,
    load_bias: u64,
    dynamic_vaddr: u64,
    dynamic_size: u64,
) -> Result<(), RelativeRelocationError> {
    if dynamic_size == 0 || dynamic_size % ELF64_DYN_ENTRY_SIZE as u64 != 0 {
        return Err(RelativeRelocationError::MalformedDynamicTable);
    }
    let (dynamic_start, dynamic_end) =
        image_range(image.len(), image_vaddr_start, dynamic_vaddr, dynamic_size)?;

    let mut rela_address = None;
    let mut rela_size = None;
    let mut rela_entry_size = None;
    let mut terminated = false;
    for raw_entry in image[dynamic_start..dynamic_end].chunks_exact(ELF64_DYN_ENTRY_SIZE) {
        let tag = i64::from_le_bytes(raw_entry[0..8].try_into().unwrap());
        let value = u64::from_le_bytes(raw_entry[8..16].try_into().unwrap());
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
                return Err(RelativeRelocationError::UnsupportedRelocationFormat);
            }
            DT_FLAGS if value & DF_TEXTREL != 0 => {
                return Err(RelativeRelocationError::UnsupportedRelocationFormat);
            }
            _ => None,
        };
        if let Some(destination) = destination {
            if destination.replace(value).is_some() {
                return Err(RelativeRelocationError::MalformedDynamicTable);
            }
        }
    }
    if !terminated {
        return Err(RelativeRelocationError::MalformedDynamicTable);
    }

    let (rela_address, rela_size, rela_entry_size) =
        match (rela_address, rela_size, rela_entry_size) {
            (None, None, None) => return Ok(()),
            (Some(address), Some(size), Some(entry_size)) => (address, size, entry_size),
            _ => return Err(RelativeRelocationError::MalformedDynamicTable),
        };
    if rela_entry_size != ELF64_RELA_ENTRY_SIZE as u64 {
        return Err(RelativeRelocationError::UnsupportedRelocationFormat);
    }
    if rela_size % rela_entry_size != 0 {
        return Err(RelativeRelocationError::MalformedDynamicTable);
    }
    let (rela_start, rela_end) =
        image_range(image.len(), image_vaddr_start, rela_address, rela_size)?;

    // Validate every record and forbid self-modification of the relocation
    // table so the second pass reads the same records that were validated.
    for raw_rela in image[rela_start..rela_end].chunks_exact(ELF64_RELA_ENTRY_SIZE) {
        let relocation = decode_rela(raw_rela);
        validate_relocation(image.len(), image_vaddr_start, load_bias, relocation)?;
        let target_start = (relocation.offset - image_vaddr_start) as usize;
        let target_end = target_start + core::mem::size_of::<u64>();
        if target_start < rela_end && target_end > rela_start {
            return Err(RelativeRelocationError::RelocationTableOverlap);
        }
    }

    for index in 0..(rela_size as usize / ELF64_RELA_ENTRY_SIZE) {
        let record_start = rela_start + index * ELF64_RELA_ENTRY_SIZE;
        let relocation = decode_rela(&image[record_start..record_start + ELF64_RELA_ENTRY_SIZE]);
        let target = (relocation.offset - image_vaddr_start) as usize;
        let value = relocation_value(load_bias, relocation.addend)
            .ok_or(RelativeRelocationError::RelocationValueOverflow)?;
        image[target..target + core::mem::size_of::<u64>()].copy_from_slice(&value.to_le_bytes());
    }
    Ok(())
}

fn image_range(
    image_len: usize,
    image_vaddr_start: u64,
    address: u64,
    size: u64,
) -> Result<(usize, usize), RelativeRelocationError> {
    let start = address
        .checked_sub(image_vaddr_start)
        .ok_or(RelativeRelocationError::TargetOutsideImage)?;
    let end = start
        .checked_add(size)
        .ok_or(RelativeRelocationError::TargetOutsideImage)?;
    if end > image_len as u64 {
        return Err(RelativeRelocationError::TargetOutsideImage);
    }
    Ok((start as usize, end as usize))
}

fn decode_rela(raw_rela: &[u8]) -> RelaEntry {
    let offset = u64::from_le_bytes(raw_rela[0..8].try_into().unwrap());
    let info = u64::from_le_bytes(raw_rela[8..16].try_into().unwrap());
    let addend = i64::from_le_bytes(raw_rela[16..24].try_into().unwrap());
    RelaEntry {
        offset,
        info,
        addend,
    }
}

fn validate_relocation(
    image_len: usize,
    image_vaddr_start: u64,
    load_bias: u64,
    relocation: RelaEntry,
) -> Result<(), RelativeRelocationError> {
    let symbol = relocation.info >> 32;
    let kind = relocation.info as u32;
    if symbol != 0 || kind != R_X86_64_RELATIVE {
        return Err(RelativeRelocationError::UnsupportedRelocation);
    }

    let target = relocation
        .offset
        .checked_sub(image_vaddr_start)
        .ok_or(RelativeRelocationError::TargetOutsideImage)?;
    let end = target
        .checked_add(core::mem::size_of::<u64>() as u64)
        .ok_or(RelativeRelocationError::TargetOutsideImage)?;
    if end > image_len as u64 {
        return Err(RelativeRelocationError::TargetOutsideImage);
    }
    if relocation_value(load_bias, relocation.addend).is_none() {
        return Err(RelativeRelocationError::RelocationValueOverflow);
    }
    Ok(())
}

fn relocation_value(load_bias: u64, addend: i64) -> Option<u64> {
    if addend >= 0 {
        load_bias.checked_add(addend as u64)
    } else {
        load_bias.checked_sub(addend.unsigned_abs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RELATIVE: u64 = R_X86_64_RELATIVE as u64;

    fn rela(offset: u64, info: u64, addend: i64) -> RelaEntry {
        RelaEntry {
            offset,
            info,
            addend,
        }
    }

    fn raw_rela(offset: u64, info: u64, addend: i64) -> [u8; ELF64_RELA_ENTRY_SIZE] {
        let mut bytes = [0; ELF64_RELA_ENTRY_SIZE];
        bytes[0..8].copy_from_slice(&offset.to_le_bytes());
        bytes[8..16].copy_from_slice(&info.to_le_bytes());
        bytes[16..24].copy_from_slice(&addend.to_le_bytes());
        bytes
    }

    fn raw_dyn(tag: i64, value: u64) -> [u8; ELF64_DYN_ENTRY_SIZE] {
        let mut bytes = [0; ELF64_DYN_ENTRY_SIZE];
        bytes[0..8].copy_from_slice(&tag.to_le_bytes());
        bytes[8..16].copy_from_slice(&value.to_le_bytes());
        bytes
    }

    fn install_dynamic_table(
        image: &mut [u8],
        offset: usize,
        entries: &[[u8; ELF64_DYN_ENTRY_SIZE]],
    ) {
        for (index, entry) in entries.iter().enumerate() {
            let start = offset + index * ELF64_DYN_ENTRY_SIZE;
            image[start..start + ELF64_DYN_ENTRY_SIZE].copy_from_slice(entry);
        }
    }

    #[test]
    fn applies_positive_and_negative_addends_with_load_bias() {
        let mut image = [0xaa; 32];
        let entries = [
            rela(0x1000, RELATIVE, 0x1234),
            rela(0x1008, RELATIVE, -0x10),
        ];

        apply_relative_relocations(&mut image, 0x1000, 0x4000, &entries).unwrap();

        assert_eq!(&image[0..8], &0x5234u64.to_le_bytes());
        assert_eq!(&image[8..16], &0x3ff0u64.to_le_bytes());
        assert_eq!(&image[16..], &[0xaa; 16]);
    }

    #[test]
    fn rejects_symbol_and_non_relative_relocations_without_mutation() {
        for bad_info in [RELATIVE | (1u64 << 32), 1] {
            let mut image = [0x5a; 16];
            let before = image;
            let result = apply_relative_relocations(&mut image, 0, 0x1000, &[rela(0, bad_info, 0)]);
            assert_eq!(result, Err(RelativeRelocationError::UnsupportedRelocation));
            assert_eq!(image, before);
        }
    }

    #[test]
    fn rejects_out_of_range_targets_and_preserves_prior_bytes() {
        let mut image = [0x5a; 16];
        let before = image;
        let entries = [rela(0, RELATIVE, 1), rela(9, RELATIVE, 2)];

        assert_eq!(
            apply_relative_relocations(&mut image, 0, 0x1000, &entries),
            Err(RelativeRelocationError::TargetOutsideImage)
        );
        assert_eq!(image, before);
    }

    #[test]
    fn applies_little_endian_raw_rela_table() {
        let mut image = [0xaa; 16];
        let first = raw_rela(0x2000, RELATIVE, 0x40);
        let second = raw_rela(0x2008, RELATIVE, -8);
        let table = [first.as_slice(), second.as_slice()].concat();

        apply_relative_rela_table(&mut image, 0x2000, 0x8000, &table).unwrap();

        assert_eq!(&image[0..8], &0x8040u64.to_le_bytes());
        assert_eq!(&image[8..16], &0x7ff8u64.to_le_bytes());
    }

    #[test]
    fn malformed_raw_rela_table_does_not_mutate_image() {
        let mut image = [0x5a; 16];
        let before = image;
        let mut table = raw_rela(0, RELATIVE, 1).to_vec();
        table.push(0);

        assert_eq!(
            apply_relative_rela_table(&mut image, 0, 0x1000, &table),
            Err(RelativeRelocationError::MalformedTable)
        );
        assert_eq!(image, before);
    }

    #[test]
    fn locates_and_applies_rela_table_from_pt_dynamic() {
        const IMAGE_START: u64 = 0x4000;
        let mut image = [0; 256];
        let dynamic = [
            raw_dyn(DT_RELA, IMAGE_START + 0x80),
            raw_dyn(DT_RELASZ, ELF64_RELA_ENTRY_SIZE as u64),
            raw_dyn(DT_RELAENT, ELF64_RELA_ENTRY_SIZE as u64),
            raw_dyn(DT_NULL, 0),
        ];
        install_dynamic_table(&mut image, 0x40, &dynamic);
        image[0x80..0x80 + ELF64_RELA_ENTRY_SIZE].copy_from_slice(&raw_rela(
            IMAGE_START + 0x20,
            RELATIVE,
            0x1234,
        ));

        apply_pt_dynamic_relative_relocations(
            &mut image,
            IMAGE_START,
            0x10000,
            IMAGE_START + 0x40,
            (dynamic.len() * ELF64_DYN_ENTRY_SIZE) as u64,
        )
        .unwrap();

        assert_eq!(&image[0x20..0x28], &0x11234u64.to_le_bytes());
    }

    #[test]
    fn accepts_empty_relocation_metadata_and_rejects_bad_dynamic_extent() {
        const IMAGE_START: u64 = 0x4000;
        let mut image = [0x5a; 128];
        let dynamic = [raw_dyn(DT_FLAGS, 0x1), raw_dyn(DT_NULL, 0)];
        install_dynamic_table(&mut image, 0x20, &dynamic);
        let before = image;

        apply_pt_dynamic_relative_relocations(
            &mut image,
            IMAGE_START,
            0x10000,
            IMAGE_START + 0x20,
            (dynamic.len() * ELF64_DYN_ENTRY_SIZE) as u64,
        )
        .unwrap();
        assert_eq!(image, before);
        assert_eq!(
            apply_pt_dynamic_relative_relocations(
                &mut image,
                IMAGE_START,
                0x10000,
                IMAGE_START + 0x20,
                (ELF64_DYN_ENTRY_SIZE - 1) as u64,
            ),
            Err(RelativeRelocationError::MalformedDynamicTable)
        );
    }

    #[test]
    fn rejects_malformed_dynamic_metadata_without_mutation() {
        const IMAGE_START: u64 = 0x4000;
        let mut image = [0x5a; 256];
        let dynamic = [
            raw_dyn(DT_RELA, IMAGE_START + 0x80),
            raw_dyn(DT_RELASZ, ELF64_RELA_ENTRY_SIZE as u64),
            raw_dyn(DT_RELAENT, ELF64_RELA_ENTRY_SIZE as u64),
        ];
        install_dynamic_table(&mut image, 0x40, &dynamic);
        let before = image;

        assert_eq!(
            apply_pt_dynamic_relative_relocations(
                &mut image,
                IMAGE_START,
                0x10000,
                IMAGE_START + 0x40,
                (dynamic.len() * ELF64_DYN_ENTRY_SIZE) as u64,
            ),
            Err(RelativeRelocationError::MalformedDynamicTable)
        );
        assert_eq!(image, before);
    }

    #[test]
    fn rejects_duplicate_or_incomplete_dynamic_metadata() {
        const IMAGE_START: u64 = 0x4000;
        let duplicate = [
            raw_dyn(DT_RELA, IMAGE_START + 0x80),
            raw_dyn(DT_RELA, IMAGE_START + 0x88),
            raw_dyn(DT_RELASZ, ELF64_RELA_ENTRY_SIZE as u64),
            raw_dyn(DT_RELAENT, ELF64_RELA_ENTRY_SIZE as u64),
            raw_dyn(DT_NULL, 0),
        ];
        let incomplete = [
            raw_dyn(DT_RELA, IMAGE_START + 0x80),
            raw_dyn(DT_RELAENT, ELF64_RELA_ENTRY_SIZE as u64),
            raw_dyn(DT_NULL, 0),
        ];
        for dynamic in [&duplicate[..], &incomplete[..]] {
            let mut image = [0x5a; 256];
            install_dynamic_table(&mut image, 0x40, dynamic);
            let before = image;
            assert_eq!(
                apply_pt_dynamic_relative_relocations(
                    &mut image,
                    IMAGE_START,
                    0x10000,
                    IMAGE_START + 0x40,
                    (dynamic.len() * ELF64_DYN_ENTRY_SIZE) as u64,
                ),
                Err(RelativeRelocationError::MalformedDynamicTable)
            );
            assert_eq!(image, before);
        }
    }

    #[test]
    fn rejects_unsupported_rel_and_relocation_table_overlap() {
        const IMAGE_START: u64 = 0x4000;
        for (unsupported_tag, value) in [
            (DT_REL, IMAGE_START + 0x80),
            (DT_RELR, IMAGE_START + 0x80),
            (DT_PLTRELSZ, ELF64_RELA_ENTRY_SIZE as u64),
            (DT_JMPREL, IMAGE_START + 0x80),
            (DT_TEXTREL, 0),
            (DT_FLAGS, DF_TEXTREL),
        ] {
            let mut image = [0; 256];
            let dynamic = [raw_dyn(unsupported_tag, value), raw_dyn(DT_NULL, 0)];
            install_dynamic_table(&mut image, 0x40, &dynamic);
            assert_eq!(
                apply_pt_dynamic_relative_relocations(
                    &mut image,
                    IMAGE_START,
                    0x10000,
                    IMAGE_START + 0x40,
                    (dynamic.len() * ELF64_DYN_ENTRY_SIZE) as u64,
                ),
                Err(RelativeRelocationError::UnsupportedRelocationFormat)
            );
        }

        let mut image = [0; 256];
        let dynamic = [
            raw_dyn(DT_RELA, IMAGE_START + 0x80),
            raw_dyn(DT_RELASZ, ELF64_RELA_ENTRY_SIZE as u64),
            raw_dyn(DT_RELAENT, ELF64_RELA_ENTRY_SIZE as u64),
            raw_dyn(DT_NULL, 0),
        ];
        install_dynamic_table(&mut image, 0x40, &dynamic);
        image[0x80..0x80 + ELF64_RELA_ENTRY_SIZE].copy_from_slice(&raw_rela(
            IMAGE_START + 0x80,
            RELATIVE,
            0x1234,
        ));
        let before = image;
        assert_eq!(
            apply_pt_dynamic_relative_relocations(
                &mut image,
                IMAGE_START,
                0x10000,
                IMAGE_START + 0x40,
                (dynamic.len() * ELF64_DYN_ENTRY_SIZE) as u64,
            ),
            Err(RelativeRelocationError::RelocationTableOverlap)
        );
        assert_eq!(image, before);
    }

    #[test]
    fn rejects_late_invalid_pt_dynamic_relocation_transactionally() {
        const IMAGE_START: u64 = 0x4000;
        let mut image = [0x5a; 256];
        let dynamic = [
            raw_dyn(DT_RELA, IMAGE_START + 0x80),
            raw_dyn(DT_RELASZ, (2 * ELF64_RELA_ENTRY_SIZE) as u64),
            raw_dyn(DT_RELAENT, ELF64_RELA_ENTRY_SIZE as u64),
            raw_dyn(DT_NULL, 0),
        ];
        install_dynamic_table(&mut image, 0x40, &dynamic);
        image[0x80..0x80 + ELF64_RELA_ENTRY_SIZE].copy_from_slice(&raw_rela(
            IMAGE_START + 0x20,
            RELATIVE,
            0x1234,
        ));
        image[0x80 + ELF64_RELA_ENTRY_SIZE..0x80 + 2 * ELF64_RELA_ENTRY_SIZE]
            .copy_from_slice(&raw_rela(IMAGE_START + 0x1fc, RELATIVE, 0x5678));
        let before = image;

        assert_eq!(
            apply_pt_dynamic_relative_relocations(
                &mut image,
                IMAGE_START,
                0x10000,
                IMAGE_START + 0x40,
                (dynamic.len() * ELF64_DYN_ENTRY_SIZE) as u64,
            ),
            Err(RelativeRelocationError::TargetOutsideImage)
        );
        assert_eq!(image, before);
    }

    #[test]
    fn rejects_positive_and_negative_value_overflow_before_mutation() {
        for (load_bias, addend) in [(u64::MAX, 1), (0, -1), (i64::MAX as u64, i64::MIN)] {
            let mut image = [0x5a; 8];
            let before = image;
            let result =
                apply_relative_relocations(&mut image, 0, load_bias, &[rela(0, RELATIVE, addend)]);

            assert_eq!(
                result,
                Err(RelativeRelocationError::RelocationValueOverflow)
            );
            assert_eq!(image, before);
        }
    }

    #[test]
    fn accepts_i64_min_when_load_bias_cancels_the_negative_addend() {
        let mut image = [0x5a; 8];

        apply_relative_relocations(&mut image, 0, 1u64 << 63, &[rela(0, RELATIVE, i64::MIN)])
            .unwrap();

        assert_eq!(&image, &0u64.to_le_bytes());
    }
}
