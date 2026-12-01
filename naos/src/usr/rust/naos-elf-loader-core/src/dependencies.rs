//! Dependency names from the file-backed dynamic table of a NaOS ELF image.

use core::convert::Infallible;

use crate::etdyn_image::{
    DYNAMIC_ENTRY_SIZE, EtDynImageError, et_dyn_program_headers, file_backing, file_dynamic_table,
};
use crate::symbols::terminated_string;

const DT_NULL: i64 = 0;
const DT_NEEDED: i64 = 1;
const DT_STRTAB: i64 = 5;
const DT_STRSZ: i64 = 10;
const DT_SONAME: i64 = 14;

/// Failures while locating or parsing shared-object dependency metadata.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ElfDependencyError {
    Layout(EtDynImageError<Infallible>),
    UnterminatedDynamicTable,
    DuplicateMetadata,
    MissingStringTable,
    MalformedStringTable,
    InvalidName,
}

/// Validated dependency names borrowed from an ELF image.
#[derive(Clone, Copy, Debug)]
pub struct ElfDependencies<'a> {
    entries: &'a [u8],
    strings: &'a [u8],
    needed_count: usize,
    soname: Option<&'a [u8]>,
}

impl<'a> ElfDependencies<'a> {
    /// Number of DT_NEEDED entries, including repeated names.
    pub fn needed_count(&self) -> usize {
        self.needed_count
    }

    /// Iterate over DT_NEEDED names in their declared order.
    pub fn needed(&self) -> impl Iterator<Item = &'a [u8]> + use<'a> {
        let strings = self.strings;
        dynamic_entries(self.entries).filter_map(move |(tag, value)| {
            (tag == DT_NEEDED).then(|| table_name(strings, value as usize))
        })
    }

    /// Optional DT_SONAME of this image.
    pub fn soname(&self) -> Option<&'a [u8]> {
        self.soname
    }
}

/// Read dependency names directly from an ELF64 x86-64 ET_DYN file.
///
/// PT_DYNAMIC and the full string table must each lie within one file-backed
/// PT_LOAD. This check can run before address reservation and also accepts
/// shared objects without an executable entry. Names are raw bytes and
/// construction allocates no memory. A resolver must enforce its key policy.
pub fn parse_elf_dependencies(elf: &[u8]) -> Result<ElfDependencies<'_>, ElfDependencyError> {
    let headers = et_dyn_program_headers(elf).map_err(ElfDependencyError::Layout)?;
    let (_, dynamic) = file_dynamic_table(elf, headers).map_err(ElfDependencyError::Layout)?;

    let mut strtab = None;
    let mut strsz = None;
    let mut soname = None;
    let mut needed_count = 0;
    let mut terminator = None;
    for (index, (tag, value)) in dynamic_entries(dynamic).enumerate() {
        let slot = match tag {
            DT_NULL => {
                terminator = Some(index);
                break;
            }
            DT_NEEDED => {
                needed_count += 1;
                continue;
            }
            DT_STRTAB => &mut strtab,
            DT_STRSZ => &mut strsz,
            DT_SONAME => &mut soname,
            _ => continue,
        };
        if slot.replace(value).is_some() {
            return Err(ElfDependencyError::DuplicateMetadata);
        }
    }
    let terminator = terminator.ok_or(ElfDependencyError::UnterminatedDynamicTable)?;
    let entries = &dynamic[..terminator * DYNAMIC_ENTRY_SIZE];
    let strings = match (strtab, strsz) {
        (Some(addr), Some(size)) => {
            let range = file_backing(elf, headers, addr, size)
                .ok_or(ElfDependencyError::MalformedStringTable)?;
            let strings = &elf[range];
            // The ELF string table starts and ends with NUL. The final NUL
            // bounds every name, so validating offsets need not scan names.
            if strings.first() != Some(&0) || strings.last() != Some(&0) {
                return Err(ElfDependencyError::MalformedStringTable);
            }
            strings
        }
        (None, None) if needed_count == 0 && soname.is_none() => &[],
        _ => return Err(ElfDependencyError::MissingStringTable),
    };
    for (tag, value) in dynamic_entries(entries) {
        if matches!(tag, DT_NEEDED | DT_SONAME) {
            let offset = usize::try_from(value).map_err(|_| ElfDependencyError::InvalidName)?;
            if !matches!(strings.get(offset), Some(byte) if *byte != 0) {
                return Err(ElfDependencyError::InvalidName);
            }
        }
    }
    Ok(ElfDependencies {
        entries,
        strings,
        needed_count,
        soname: soname.map(|offset| table_name(strings, offset as usize)),
    })
}

fn dynamic_entries(bytes: &[u8]) -> impl Iterator<Item = (i64, u64)> + '_ {
    bytes.chunks_exact(DYNAMIC_ENTRY_SIZE).map(|entry| {
        (
            i64::from_le_bytes(entry[..8].try_into().unwrap()),
            u64::from_le_bytes(entry[8..].try_into().unwrap()),
        )
    })
}

fn table_name(strings: &[u8], offset: usize) -> &[u8] {
    // parse_elf_dependencies validated the offset and terminal NUL.
    terminated_string(strings, offset).expect("validated dependency name")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::vec::Vec;

    const LOAD_VADDR: u64 = 0x4000;
    const DYNAMIC_OFFSET: usize = 0x100;
    const STRING_OFFSET: usize = 0x200;
    const STRINGS: &[u8] = b"\0libbeta.so\0libalpha.so\0libmain.so\0";
    const BETA: u64 = 1;
    const ALPHA: u64 = BETA + b"libbeta.so\0".len() as u64;
    const MAIN: u64 = ALPHA + b"libalpha.so\0".len() as u64;
    const LOAD: usize = 64;
    const DYNAMIC: usize = LOAD + 56;

    fn set_u16(file: &mut [u8], offset: usize, value: u16) {
        file[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn set_u32(file: &mut [u8], offset: usize, value: u32) {
        file[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn set_u64(file: &mut [u8], offset: usize, value: u64) {
        file[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
    }

    fn set_entry(file: &mut [u8], index: usize, tag: i64, value: u64) {
        let offset = DYNAMIC_OFFSET + index * DYNAMIC_ENTRY_SIZE;
        set_u64(file, offset, tag as u64);
        set_u64(file, offset + 8, value);
    }

    fn fixture() -> [u8; 0x300] {
        let mut file = [0; 0x300];
        file[..7].copy_from_slice(b"\x7fELF\x02\x01\x01");
        set_u16(&mut file, 16, 3); // ET_DYN
        set_u16(&mut file, 18, 62); // EM_X86_64
        set_u32(&mut file, 20, 1); // ELF version
        set_u64(&mut file, 32, LOAD as u64); // e_phoff
        set_u16(&mut file, 52, 64);
        set_u16(&mut file, 54, 56);
        set_u16(&mut file, 56, 2);
        set_u32(&mut file, LOAD, 1); // PT_LOAD
        set_u64(&mut file, LOAD + 16, LOAD_VADDR);
        set_u64(&mut file, LOAD + 32, 0x300);
        set_u64(&mut file, LOAD + 40, 0x400);
        set_u64(&mut file, LOAD + 48, 0x1000);
        set_u32(&mut file, DYNAMIC, 2); // PT_DYNAMIC
        set_u64(&mut file, DYNAMIC + 8, DYNAMIC_OFFSET as u64);
        set_u64(&mut file, DYNAMIC + 16, LOAD_VADDR + DYNAMIC_OFFSET as u64);
        set_u64(&mut file, DYNAMIC + 32, 7 * DYNAMIC_ENTRY_SIZE as u64);
        set_u64(&mut file, DYNAMIC + 40, 7 * DYNAMIC_ENTRY_SIZE as u64);
        for (index, (tag, value)) in [
            (DT_NEEDED, BETA),
            (DT_SONAME, MAIN),
            (DT_STRTAB, LOAD_VADDR + STRING_OFFSET as u64),
            (DT_NEEDED, ALPHA),
            (DT_NEEDED, BETA),
            (DT_STRSZ, STRINGS.len() as u64),
            (DT_NULL, 0),
        ]
        .into_iter()
        .enumerate()
        {
            set_entry(&mut file, index, tag, value);
        }
        file[STRING_OFFSET..STRING_OFFSET + STRINGS.len()].copy_from_slice(STRINGS);
        file
    }

    #[test]
    fn preserves_needed_order_and_borrows_names_without_an_entry_point() {
        let file = fixture();
        let dependencies = parse_elf_dependencies(&file).unwrap();
        let needed = dependencies.needed().collect::<Vec<_>>();
        assert_eq!(
            needed,
            [b"libbeta.so".as_slice(), b"libalpha.so", b"libbeta.so"]
        );
        assert_eq!(dependencies.needed_count(), 3);
        assert_eq!(dependencies.soname(), Some(b"libmain.so".as_slice()));
        assert_eq!(
            needed[0].as_ptr(),
            file[STRING_OFFSET + BETA as usize..].as_ptr()
        );
    }

    #[test]
    fn stops_at_the_first_null_tag() {
        let mut file = fixture();
        set_entry(&mut file, 0, DT_NULL, 0);
        let dependencies = parse_elf_dependencies(&file).unwrap();
        assert_eq!(dependencies.needed_count(), 0);
        assert_eq!(dependencies.needed().next(), None);
        assert_eq!(dependencies.soname(), None);
    }

    #[test]
    fn rejects_bad_name_offsets_and_a_missing_final_nul() {
        for invalid_offset in [0, STRINGS.len() as u64, u64::MAX] {
            let mut file = fixture();
            set_entry(&mut file, 3, DT_NEEDED, invalid_offset);
            assert_eq!(
                parse_elf_dependencies(&file).unwrap_err(),
                ElfDependencyError::InvalidName
            );
        }
        let mut file = fixture();
        file[STRING_OFFSET + STRINGS.len() - 1] = b'!';
        assert_eq!(
            parse_elf_dependencies(&file).unwrap_err(),
            ElfDependencyError::MalformedStringTable,
        );
    }

    #[test]
    fn rejects_missing_or_duplicate_metadata() {
        for tag in [DT_STRTAB, DT_STRSZ, DT_SONAME] {
            let mut file = fixture();
            set_entry(&mut file, 4, tag, 0);
            assert_eq!(
                parse_elf_dependencies(&file).unwrap_err(),
                ElfDependencyError::DuplicateMetadata,
            );
        }
        let mut file = fixture();
        set_entry(&mut file, 5, 0x6fff_fef5, 0);
        assert_eq!(
            parse_elf_dependencies(&file).unwrap_err(),
            ElfDependencyError::MissingStringTable,
        );
        set_entry(&mut file, 6, 0x6fff_fef5, 0);
        assert_eq!(
            parse_elf_dependencies(&file).unwrap_err(),
            ElfDependencyError::UnterminatedDynamicTable,
        );
    }

    #[test]
    fn rejects_a_string_table_in_bss_outside_the_image_or_with_overflow() {
        for addr in [LOAD_VADDR + 0x300, LOAD_VADDR + 0x500, u64::MAX - 1] {
            let mut file = fixture();
            set_entry(&mut file, 2, DT_STRTAB, addr);
            assert_eq!(
                parse_elf_dependencies(&file).unwrap_err(),
                ElfDependencyError::MalformedStringTable,
            );
        }
    }

    #[test]
    fn rejects_dynamic_table_without_matching_file_backing() {
        let mut file = fixture();
        set_u64(&mut file, DYNAMIC + 8, DYNAMIC_OFFSET as u64 + 16);
        assert_eq!(
            parse_elf_dependencies(&file).unwrap_err(),
            ElfDependencyError::Layout(EtDynImageError::DynamicOutsideLoadSegment),
        );
    }

    #[test]
    fn rejects_an_overlapping_load_that_can_replace_string_bytes() {
        let mut file = fixture();
        let overlap = DYNAMIC + 56;
        set_u16(&mut file, 56, 3);
        set_u32(&mut file, overlap, 1); // PT_LOAD with only zero-fill bytes.
        set_u64(
            &mut file,
            overlap + 16,
            LOAD_VADDR + STRING_OFFSET as u64 + 8,
        );
        set_u64(&mut file, overlap + 40, 0x40);
        assert_eq!(
            parse_elf_dependencies(&file).unwrap_err(),
            ElfDependencyError::MalformedStringTable,
        );
    }
}
