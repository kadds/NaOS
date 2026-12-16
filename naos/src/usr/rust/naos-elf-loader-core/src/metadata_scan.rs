//! Dynamic metadata discovery through the shared `elf_loader` parser.

use alloc::vec::Vec;

use elf_loader::{
    AddressSpaceId, Domain, Loader,
    input::{ElfBinary, ElfReader},
};

const PT_LOAD: u32 = 1;
const PT_DYNAMIC: u32 = 2;
const PT_INTERP: u32 = 3;
const PT_GNU_STACK: u32 = 0x6474_e551;
const PF_X: u32 = 1;

const DT_NULL: i64 = 0;
const DT_PLTRELSZ: i64 = 2;
const DT_RELA: i64 = 7;
const DT_RELASZ: i64 = 8;
const DT_RELAENT: i64 = 9;
const DT_REL: i64 = 17;
const DT_RELSZ: i64 = 18;
const DT_RELENT: i64 = 19;
const DT_TEXTREL: i64 = 22;
const DT_JMPREL: i64 = 23;
const DT_PLTREL: i64 = 20;
const DT_PREINIT_ARRAY: i64 = 32;
const DT_PREINIT_ARRAYSZ: i64 = 33;
const DT_RELRSZ: i64 = 35;
const DT_RELR: i64 = 36;
const DT_RELRENT: i64 = 37;
const DT_ANDROID_RELR: i64 = 0x6fff_e000;
const DT_ANDROID_RELRSZ: i64 = 0x6fff_e001;
const DT_ANDROID_RELRENT: i64 = 0x6fff_e003;

const R_X86_64_COPY: u32 = 5;
const R_X86_64_TLSDESC: u32 = 36;
const R_X86_64_IRELATIVE: u32 = 37;

/// Metadata scan failures that are meaningful to a runtime loader.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ElfMetadataScanError {
    InvalidElf,
    TooManyDependencies,
    OutOfMemory,
}

/// Owned dependency metadata parsed by `elf_loader`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScannedDependencies {
    pub needed: Vec<Vec<u8>>,
    pub soname: Option<Vec<u8>>,
    pub program_headers: Vec<ScannedProgramHeader>,
}

/// Program headers decoded by `elf_loader`, together with their file offset.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScannedProgramHeaders {
    pub file_offset: usize,
    pub entries: Vec<ScannedProgramHeader>,
}

/// Program-header fields decoded by `elf_loader` for NaOS policy checks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScannedProgramHeader {
    pub program_type: u32,
    pub flags: u32,
    pub file_offset: usize,
    pub virtual_address: usize,
    pub physical_address: usize,
    pub file_size: usize,
    pub memory_size: usize,
    pub alignment: usize,
}

impl ScannedDependencies {
    /// Encode parsed headers in the ELF64 little-endian wire layout used by
    /// `dl_iterate_phdr` snapshots.
    pub fn program_header_bytes(&self) -> Result<Vec<u8>, ElfMetadataScanError> {
        encode_program_headers(&self.program_headers)
    }
}

/// Encode validated ELF64 program headers in the process linker API layout.
pub fn encode_program_headers(
    headers: &[ScannedProgramHeader],
) -> Result<Vec<u8>, ElfMetadataScanError> {
    const ELF64_PHDR_SIZE: usize = 56;
    let byte_len = headers
        .len()
        .checked_mul(ELF64_PHDR_SIZE)
        .ok_or(ElfMetadataScanError::OutOfMemory)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(byte_len)
        .map_err(|_| ElfMetadataScanError::OutOfMemory)?;
    for header in headers {
        bytes.extend_from_slice(&header.program_type.to_le_bytes());
        bytes.extend_from_slice(&header.flags.to_le_bytes());
        bytes.extend_from_slice(&(header.file_offset as u64).to_le_bytes());
        bytes.extend_from_slice(&(header.virtual_address as u64).to_le_bytes());
        bytes.extend_from_slice(&(header.physical_address as u64).to_le_bytes());
        bytes.extend_from_slice(&(header.file_size as u64).to_le_bytes());
        bytes.extend_from_slice(&(header.memory_size as u64).to_le_bytes());
        bytes.extend_from_slice(&(header.alignment as u64).to_le_bytes());
    }
    Ok(bytes)
}

/// Decode an ELF program-header table through `elf_loader` without mapping
/// the image. This also accepts static executables with no dynamic section.
pub fn scan_program_headers(elf: &[u8]) -> Result<ScannedProgramHeaders, ElfMetadataScanError> {
    let reader = ElfBinary::new("<memory>", elf);
    let loader = Loader::new();
    let mut run = loader.run(Domain::native(AddressSpaceId::PROCESS));
    let ehdr = run
        .read_ehdr(&reader)
        .map_err(|_| ElfMetadataScanError::InvalidElf)?;
    let headers = run
        .read_phdrs(&reader, &ehdr)
        .map_err(|_| ElfMetadataScanError::InvalidElf)?
        .ok_or(ElfMetadataScanError::InvalidElf)?;
    if headers.is_empty() || headers.len() > 128 {
        return Err(ElfMetadataScanError::InvalidElf);
    }
    let mut program_headers = Vec::new();
    program_headers
        .try_reserve_exact(headers.len())
        .map_err(|_| ElfMetadataScanError::OutOfMemory)?;
    program_headers.extend(headers.iter().map(scanned_program_header));
    Ok(ScannedProgramHeaders {
        file_offset: ehdr.e_phoff(),
        entries: program_headers,
    })
}

/// Enforce the NaOS runtime's supported ELF subset before it maps any load
/// segment. This is a policy check around the shared parser; relocation and
/// mapping remain owned by `elf_loader`.
pub fn validate_image_policy(elf: &[u8], shared_object: bool) -> Result<(), ElfMetadataScanError> {
    let headers = scan_program_headers(elf)?;
    if shared_object
        && headers
            .entries
            .iter()
            .any(|header| header.program_type == PT_INTERP)
    {
        return Err(ElfMetadataScanError::InvalidElf);
    }
    if headers
        .entries
        .iter()
        .any(|header| header.program_type == PT_GNU_STACK && header.flags & PF_X != 0)
    {
        return Err(ElfMetadataScanError::InvalidElf);
    }

    let mut dynamic = None;
    for header in headers
        .entries
        .iter()
        .filter(|header| header.program_type == PT_DYNAMIC)
    {
        if dynamic.replace(header).is_some()
            || header.file_size % 16 != 0
            || header.file_offset > elf.len()
            || header.file_size > elf.len() - header.file_offset
        {
            return Err(ElfMetadataScanError::InvalidElf);
        }
    }
    let Some(dynamic) = dynamic else {
        return Ok(());
    };

    let entries = &elf[dynamic.file_offset..dynamic.file_offset + dynamic.file_size];
    let mut rela = (0_u64, 0_u64, 24_u64);
    let mut rel = (0_u64, 0_u64, 16_u64);
    let mut plt = (0_u64, 0_u64, 0_u64);
    let mut terminated = false;
    for entry in entries.chunks_exact(16) {
        let tag = i64::from_le_bytes(entry[..8].try_into().unwrap());
        let value = u64::from_le_bytes(entry[8..].try_into().unwrap());
        match tag {
            DT_NULL => {
                terminated = true;
                break;
            }
            DT_TEXTREL | DT_RELR | DT_RELRSZ | DT_RELRENT | DT_ANDROID_RELR | DT_ANDROID_RELRSZ
            | DT_ANDROID_RELRENT => return Err(ElfMetadataScanError::InvalidElf),
            DT_PREINIT_ARRAY | DT_PREINIT_ARRAYSZ if shared_object => {
                return Err(ElfMetadataScanError::InvalidElf);
            }
            DT_RELA => rela.0 = value,
            DT_RELASZ => rela.1 = value,
            DT_RELAENT => rela.2 = value,
            DT_REL => rel.0 = value,
            DT_RELSZ => rel.1 = value,
            DT_RELENT => rel.2 = value,
            DT_JMPREL => plt.0 = value,
            DT_PLTRELSZ => plt.1 = value,
            DT_PLTREL => plt.2 = value,
            _ => {}
        }
    }
    if !terminated {
        return Err(ElfMetadataScanError::InvalidElf);
    }

    check_relocations(elf, &headers.entries, rela.0, rela.1, rela.2, 24)?;
    check_relocations(elf, &headers.entries, rel.0, rel.1, rel.2, 16)?;
    if plt.1 != 0 {
        match plt.2 as i64 {
            DT_RELA => check_relocations(elf, &headers.entries, plt.0, plt.1, 24, 24)?,
            DT_REL => check_relocations(elf, &headers.entries, plt.0, plt.1, 16, 16)?,
            _ => return Err(ElfMetadataScanError::InvalidElf),
        }
    }
    Ok(())
}

fn check_relocations(
    elf: &[u8],
    headers: &[ScannedProgramHeader],
    address: u64,
    size: u64,
    entry_size: u64,
    expected_entry_size: u64,
) -> Result<(), ElfMetadataScanError> {
    if size == 0 {
        return Ok(());
    }
    if address == 0 || entry_size != expected_entry_size || !size.is_multiple_of(entry_size) {
        return Err(ElfMetadataScanError::InvalidElf);
    }
    let target_end = address
        .checked_add(size)
        .ok_or(ElfMetadataScanError::InvalidElf)?;
    let mut file_offset = None;
    for header in headers
        .iter()
        .filter(|header| header.program_type == PT_LOAD)
    {
        let start =
            u64::try_from(header.virtual_address).map_err(|_| ElfMetadataScanError::InvalidElf)?;
        let end = start
            .checked_add(
                u64::try_from(header.file_size).map_err(|_| ElfMetadataScanError::InvalidElf)?,
            )
            .ok_or(ElfMetadataScanError::InvalidElf)?;
        if address >= start && target_end <= end {
            file_offset = Some(
                u64::try_from(header.file_offset)
                    .map_err(|_| ElfMetadataScanError::InvalidElf)?
                    .checked_add(address - start)
                    .ok_or(ElfMetadataScanError::InvalidElf)?,
            );
            break;
        }
    }
    let file_offset = usize::try_from(file_offset.ok_or(ElfMetadataScanError::InvalidElf)?)
        .map_err(|_| ElfMetadataScanError::InvalidElf)?;
    let byte_size = usize::try_from(size).map_err(|_| ElfMetadataScanError::InvalidElf)?;
    let end = file_offset
        .checked_add(byte_size)
        .filter(|end| *end <= elf.len())
        .ok_or(ElfMetadataScanError::InvalidElf)?;
    let stride = usize::try_from(entry_size).map_err(|_| ElfMetadataScanError::InvalidElf)?;
    for entry in elf[file_offset..end].chunks_exact(stride) {
        let info = u64::from_le_bytes(
            entry[8..16]
                .try_into()
                .map_err(|_| ElfMetadataScanError::InvalidElf)?,
        );
        if matches!(
            info as u32,
            R_X86_64_COPY | R_X86_64_TLSDESC | R_X86_64_IRELATIVE
        ) {
            return Err(ElfMetadataScanError::InvalidElf);
        }
    }
    Ok(())
}

/// Scan an ELF reader with `elf_loader` without mapping any of its segments.
///
/// The NaOS runtime supplies a reader backed by an immutable MemoryObject
/// mapping. This keeps source bytes in place while using the shared ELF header,
/// program-header, dynamic-table, and string-table parser.
pub fn scan_dynamic_dependencies<R: ElfReader + 'static>(
    reader: R,
    max_dependencies: usize,
) -> Result<ScannedDependencies, ElfMetadataScanError> {
    let loader = Loader::new();
    let mut run = loader.run(Domain::native(AddressSpaceId::PROCESS));
    let scanned = run.scan(reader).map_err(|error| match error {
        elf_loader::Error::Io(elf_loader::error::IoError::OutOfMemory) => {
            ElfMetadataScanError::OutOfMemory
        }
        _ => ElfMetadataScanError::InvalidElf,
    })?;
    let dynamic = scanned
        .into_dynamic()
        .ok_or(ElfMetadataScanError::InvalidElf)?;
    if dynamic.phdrs().len() > 128 {
        return Err(ElfMetadataScanError::InvalidElf);
    }
    let needed_count = dynamic.needed_libs().len();
    if needed_count > max_dependencies {
        return Err(ElfMetadataScanError::TooManyDependencies);
    }

    let mut needed = Vec::new();
    needed
        .try_reserve_exact(needed_count)
        .map_err(|_| ElfMetadataScanError::OutOfMemory)?;
    for name in dynamic.needed_libs() {
        let mut owned = Vec::new();
        owned
            .try_reserve_exact(name.len())
            .map_err(|_| ElfMetadataScanError::OutOfMemory)?;
        owned.extend_from_slice(name);
        needed.push(owned);
    }

    let soname = match dynamic.soname() {
        Some(name) => {
            let mut owned = Vec::new();
            owned
                .try_reserve_exact(name.len())
                .map_err(|_| ElfMetadataScanError::OutOfMemory)?;
            owned.extend_from_slice(name);
            Some(owned)
        }
        None => None,
    };
    let mut program_headers = Vec::new();
    program_headers
        .try_reserve_exact(dynamic.phdrs().len())
        .map_err(|_| ElfMetadataScanError::OutOfMemory)?;
    program_headers.extend(dynamic.phdrs().iter().map(scanned_program_header));
    Ok(ScannedDependencies {
        needed,
        soname,
        program_headers,
    })
}

fn scanned_program_header(header: &elf_loader::elf::ElfPhdr) -> ScannedProgramHeader {
    ScannedProgramHeader {
        program_type: header.program_type().raw(),
        flags: header.flags().bits(),
        file_offset: header.p_offset(),
        virtual_address: header.p_vaddr().get(),
        physical_address: header.p_paddr(),
        file_size: header.p_filesz(),
        memory_size: header.p_memsz(),
        alignment: header.p_align(),
    }
}
