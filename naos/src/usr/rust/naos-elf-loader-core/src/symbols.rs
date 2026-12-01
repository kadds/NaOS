//! Bounded SysV-hash ELF64 dynamic-symbol lookup for the no-std loader core.

const ELF64_DYN_ENTRY_SIZE: usize = 16;
const ELF64_SYM_ENTRY_SIZE: usize = 24;
const ELF64_RELA_ENTRY_SIZE: usize = 24;
const DT_NULL: i64 = 0;
const DT_HASH: i64 = 4;
const DT_STRTAB: i64 = 5;
const DT_SYMTAB: i64 = 6;
const DT_STRSZ: i64 = 10;
const DT_SYMENT: i64 = 11;
const DT_GNU_HASH: i64 = 0x6fff_fef5;
const SHN_UNDEF: u16 = 0;
const SHN_ABS: u16 = 0xfff1;
const STB_LOCAL: u8 = 0;
const STB_GLOBAL: u8 = 1;
const STB_WEAK: u8 = 2;
const STT_TLS: u8 = 6;
const STV_DEFAULT: u8 = 0;
const STV_PROTECTED: u8 = 3;

/// ELF64 dynamic-symbol lookup failures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DynamicSymbolError {
    MalformedDynamicTable,
    DuplicateMetadata,
    MissingMetadata,
    UnsupportedHashFormat,
    MalformedHashTable,
    MalformedSymbolTable,
    MalformedStringTable,
    InvalidName,
    NotFound,
    UnsupportedSymbolType,
    AddressOverflow,
}

/// A defined, externally visible symbol from a mapped ELF64 object's `.dynsym`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DynamicSymbol {
    pub value: u64,
    pub size: u64,
    pub binding: u8,
    pub symbol_type: u8,
    pub visibility: u8,
    pub section_index: u16,
}

impl DynamicSymbol {
    /// Return a non-TLS loaded address, preserving the absolute-symbol rule.
    pub fn runtime_value(self, load_bias: u64) -> Result<u64, DynamicSymbolError> {
        if self.symbol_type == STT_TLS {
            return Err(DynamicSymbolError::UnsupportedSymbolType);
        }
        if self.section_index == SHN_ABS {
            Ok(self.value)
        } else {
            self.value
                .checked_add(load_bias)
                .ok_or(DynamicSymbolError::AddressOverflow)
        }
    }
}

/// A mapped object's bounded dynamic-symbol metadata for ordered lookup.
#[derive(Clone, Copy)]
pub struct DynamicSymbolObject<'a> {
    pub image: &'a [u8],
    pub image_vaddr_start: u64,
    pub dynamic_vaddr: u64,
    pub dynamic_size: u64,
    pub load_bias: u64,
}

/// A symbol resolution together with the object that defined it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResolvedDynamicSymbol {
    pub object_index: usize,
    pub symbol: DynamicSymbol,
    pub runtime_address: u64,
}

/// Find an externally visible global or weak ELF64 symbol by exact name.
///
/// `image` is the mapped object's reserved span. All dynamic pointers are
/// pre-bias ELF virtual addresses relative to `image_vaddr_start`. Symbol count
/// is bounded by the SysV hash table's `nchain`; GNU-hash-only objects are
/// explicitly rejected rather than scanned with an unbounded symbol count.
pub fn find_sysv_dynamic_symbol(
    image: &[u8],
    image_vaddr_start: u64,
    dynamic_vaddr: u64,
    dynamic_size: u64,
    name: &[u8],
) -> Result<DynamicSymbol, DynamicSymbolError> {
    if name.is_empty() || name.contains(&0) {
        return Err(DynamicSymbolError::InvalidName);
    }
    if dynamic_size == 0 || dynamic_size % ELF64_DYN_ENTRY_SIZE as u64 != 0 {
        return Err(DynamicSymbolError::MalformedDynamicTable);
    }
    let (dynamic_start, dynamic_end) =
        image_range(image, image_vaddr_start, dynamic_vaddr, dynamic_size)
            .map_err(|_| DynamicSymbolError::MalformedDynamicTable)?;

    let mut hash_vaddr = None;
    let mut symtab_vaddr = None;
    let mut strtab_vaddr = None;
    let mut strtab_size = None;
    let mut syment_size = None;
    let mut saw_gnu_hash = false;
    let mut terminated = false;
    for entry in image[dynamic_start..dynamic_end].chunks_exact(ELF64_DYN_ENTRY_SIZE) {
        let tag = i64::from_le_bytes(entry[0..8].try_into().unwrap());
        let value = u64::from_le_bytes(entry[8..16].try_into().unwrap());
        if tag == DT_NULL {
            terminated = true;
            break;
        }
        let destination = match tag {
            DT_HASH => Some(&mut hash_vaddr),
            DT_SYMTAB => Some(&mut symtab_vaddr),
            DT_STRTAB => Some(&mut strtab_vaddr),
            DT_STRSZ => Some(&mut strtab_size),
            DT_SYMENT => Some(&mut syment_size),
            DT_GNU_HASH => {
                saw_gnu_hash = true;
                None
            }
            _ => None,
        };
        if let Some(destination) = destination {
            if destination.replace(value).is_some() {
                return Err(DynamicSymbolError::DuplicateMetadata);
            }
        }
    }
    if !terminated {
        return Err(DynamicSymbolError::MalformedDynamicTable);
    }
    let (hash_vaddr, symtab_vaddr, strtab_vaddr, strtab_size, syment_size) = match (
        hash_vaddr,
        symtab_vaddr,
        strtab_vaddr,
        strtab_size,
        syment_size,
    ) {
        (Some(hash), Some(symtab), Some(strtab), Some(strsz), Some(syment)) => {
            (hash, symtab, strtab, strsz, syment)
        }
        (None, _, _, _, _) if saw_gnu_hash => {
            return Err(DynamicSymbolError::UnsupportedHashFormat);
        }
        _ => return Err(DynamicSymbolError::MissingMetadata),
    };
    if syment_size != ELF64_SYM_ENTRY_SIZE as u64 {
        return Err(DynamicSymbolError::MalformedSymbolTable);
    }

    let (hash_start, _) = image_range(image, image_vaddr_start, hash_vaddr, 8)
        .map_err(|_| DynamicSymbolError::MalformedHashTable)?;
    let bucket_count = read_u32(image, hash_start) as u64;
    let symbol_count = read_u32(image, hash_start + 4) as u64;
    let hash_words = bucket_count
        .checked_add(symbol_count)
        .and_then(|count| count.checked_mul(4))
        .and_then(|size| size.checked_add(8))
        .ok_or(DynamicSymbolError::MalformedHashTable)?;
    let (hash_start, _) = image_range(image, image_vaddr_start, hash_vaddr, hash_words)
        .map_err(|_| DynamicSymbolError::MalformedHashTable)?;
    if bucket_count == 0 || symbol_count == 0 {
        return Err(DynamicSymbolError::MalformedHashTable);
    }
    let buckets_start = hash_start + 8;
    let chains_start = buckets_start + bucket_count as usize * 4;
    for index in 0..bucket_count as usize + symbol_count as usize {
        let value = read_u32(image, buckets_start + index * 4) as u64;
        if value >= symbol_count && value != 0 {
            return Err(DynamicSymbolError::MalformedHashTable);
        }
    }

    let symbol_bytes = symbol_count
        .checked_mul(ELF64_SYM_ENTRY_SIZE as u64)
        .ok_or(DynamicSymbolError::MalformedSymbolTable)?;
    let (symbols_start, _) = image_range(image, image_vaddr_start, symtab_vaddr, symbol_bytes)
        .map_err(|_| DynamicSymbolError::MalformedSymbolTable)?;
    let (strings_start, strings_end) =
        image_range(image, image_vaddr_start, strtab_vaddr, strtab_size)
            .map_err(|_| DynamicSymbolError::MalformedStringTable)?;
    let strings = &image[strings_start..strings_end];

    let bucket = (elf_hash(name) as u64 % bucket_count) as usize;
    let mut symbol_index = read_u32(image, buckets_start + bucket * 4) as u64;
    let mut traversed = 0u64;
    let mut weak_match = None;
    while symbol_index != 0 {
        if symbol_index >= symbol_count || traversed >= symbol_count {
            return Err(DynamicSymbolError::MalformedHashTable);
        }
        let offset = symbols_start + symbol_index as usize * ELF64_SYM_ENTRY_SIZE;
        let name_offset = read_u32(image, offset) as usize;
        let info = image[offset + 4];
        let other = image[offset + 5] & 0x3;
        let section_index = u16::from_le_bytes(image[offset + 6..offset + 8].try_into().unwrap());
        let binding = info >> 4;
        if section_index != SHN_UNDEF
            && matches!(other, STV_DEFAULT | STV_PROTECTED)
            && matches!(binding, STB_GLOBAL | STB_WEAK)
            && terminated_string(strings, name_offset)? == name
        {
            let symbol = DynamicSymbol {
                value: read_u64(image, offset + 8),
                size: read_u64(image, offset + 16),
                binding,
                symbol_type: info & 0xf,
                visibility: other,
                section_index,
            };
            if binding == STB_GLOBAL {
                return Ok(symbol);
            }
            weak_match.get_or_insert(symbol);
        }
        symbol_index = read_u32(image, chains_start + symbol_index as usize * 4) as u64;
        traversed += 1;
    }
    weak_match.ok_or(DynamicSymbolError::NotFound)
}

/// Resolve a name across an ordered mapped-object scope without allocation.
///
/// The first global definition wins; if the scope has only weak definitions,
/// the first weak definition wins. Malformed objects and unsupported hash
/// formats are errors rather than silently skipped scope entries.
pub fn find_sysv_dynamic_symbol_in_scope(
    objects: &[DynamicSymbolObject<'_>],
    name: &[u8],
) -> Result<ResolvedDynamicSymbol, DynamicSymbolError> {
    if name.is_empty() || name.contains(&0) {
        return Err(DynamicSymbolError::InvalidName);
    }
    let mut weak_match = None;
    for (object_index, object) in objects.iter().enumerate() {
        match find_sysv_dynamic_symbol(
            object.image,
            object.image_vaddr_start,
            object.dynamic_vaddr,
            object.dynamic_size,
            name,
        ) {
            Ok(symbol) if symbol.binding == STB_GLOBAL => {
                return Ok(ResolvedDynamicSymbol {
                    object_index,
                    symbol,
                    runtime_address: symbol.runtime_value(object.load_bias)?,
                });
            }
            Ok(symbol) => {
                weak_match.get_or_insert((object_index, symbol, object.load_bias));
            }
            Err(DynamicSymbolError::NotFound) => {}
            Err(error) => return Err(error),
        }
    }
    let (object_index, symbol, load_bias) = weak_match.ok_or(DynamicSymbolError::NotFound)?;
    Ok(ResolvedDynamicSymbol {
        object_index,
        symbol,
        runtime_address: symbol.runtime_value(load_bias)?,
    })
}

/// Resolve one symbol index from a requesting object's `.dynsym` in an ordered
/// scope. Defined local/hidden/protected symbols bind to the requester; default
/// global/weak definitions are preemptible by the first scope definition. For
/// full interposition semantics, `scope` must include the requester and all
/// visible objects in the caller's precedence order. Undefined weak references
/// with no provider resolve to zero.
pub fn resolve_sysv_dynamic_symbol_index(
    requester: &DynamicSymbolObject<'_>,
    symbol_index: u32,
    scope: &[DynamicSymbolObject<'_>],
) -> Result<u64, DynamicSymbolError> {
    if symbol_index == 0 {
        return Ok(0);
    }
    let (name, binding, symbol_type, visibility, section_index, value) =
        sysv_dynamic_symbol_name_at_index(requester, symbol_index)?;
    if symbol_type == STT_TLS {
        return Err(DynamicSymbolError::UnsupportedSymbolType);
    }
    let symbol = DynamicSymbol {
        value,
        size: 0,
        binding,
        symbol_type,
        visibility,
        section_index,
    };
    if section_index != SHN_UNDEF {
        if binding == STB_LOCAL {
            return symbol.runtime_value(requester.load_bias);
        }
        if !matches!(binding, STB_GLOBAL | STB_WEAK) {
            return Err(DynamicSymbolError::MalformedSymbolTable);
        }
        if visibility != STV_DEFAULT {
            return symbol.runtime_value(requester.load_bias);
        }
        if name.is_empty() {
            return Err(DynamicSymbolError::MalformedSymbolTable);
        }
        return match find_sysv_dynamic_symbol_in_scope(scope, name) {
            Ok(resolved) => Ok(resolved.runtime_address),
            Err(DynamicSymbolError::NotFound) => symbol.runtime_value(requester.load_bias),
            Err(error) => Err(error),
        };
    }
    if !matches!(binding, STB_GLOBAL | STB_WEAK) {
        return Err(DynamicSymbolError::MalformedSymbolTable);
    }
    if !matches!(visibility, STV_DEFAULT | STV_PROTECTED) {
        return Err(DynamicSymbolError::NotFound);
    }
    match find_sysv_dynamic_symbol_in_scope(scope, name) {
        Ok(resolved) => Ok(resolved.runtime_address),
        Err(DynamicSymbolError::NotFound) if binding == STB_WEAK => Ok(0),
        Err(error) => Err(error),
    }
}

/// Resolve symbols referenced by an ELF64 Rela table into a caller-provided
/// symbol-indexed address slice. The output is unchanged if any record fails.
pub fn resolve_sysv_rela_symbols(
    requester: &DynamicSymbolObject<'_>,
    rela_table: &[u8],
    scope: &[DynamicSymbolObject<'_>],
    symbol_values: &mut [Option<u64>],
) -> Result<(), DynamicSymbolError> {
    if rela_table.len() % ELF64_RELA_ENTRY_SIZE != 0 {
        return Err(DynamicSymbolError::MalformedSymbolTable);
    }
    for record in rela_table.chunks_exact(ELF64_RELA_ENTRY_SIZE) {
        let info = u64::from_le_bytes(record[8..16].try_into().unwrap());
        let symbol_index = (info >> 32) as usize;
        if symbol_index >= symbol_values.len() {
            return Err(DynamicSymbolError::MalformedSymbolTable);
        }
        resolve_sysv_dynamic_symbol_index(requester, symbol_index as u32, scope)?;
    }
    for record in rela_table.chunks_exact(ELF64_RELA_ENTRY_SIZE) {
        let info = u64::from_le_bytes(record[8..16].try_into().unwrap());
        let symbol_index = (info >> 32) as usize;
        let value = resolve_sysv_dynamic_symbol_index(requester, symbol_index as u32, scope)?;
        symbol_values[symbol_index] = Some(value);
    }
    Ok(())
}

/// Resolve an undefined symbol index from one object's `.dynsym` in an ordered
/// scope. Symbol index zero is the ELF null symbol and resolves to zero. Weak
/// undefined references with no provider also resolve to zero.
pub fn resolve_sysv_undefined_symbol(
    requester: &DynamicSymbolObject<'_>,
    symbol_index: u32,
    scope: &[DynamicSymbolObject<'_>],
) -> Result<u64, DynamicSymbolError> {
    if symbol_index == 0 {
        return Ok(0);
    }
    let (name, binding, symbol_type, visibility, section_index, _) =
        sysv_dynamic_symbol_name_at_index(requester, symbol_index)?;
    if section_index != SHN_UNDEF || !matches!(binding, STB_GLOBAL | STB_WEAK) {
        return Err(DynamicSymbolError::MalformedSymbolTable);
    }
    if symbol_type == STT_TLS {
        return Err(DynamicSymbolError::UnsupportedSymbolType);
    }
    if !matches!(visibility, STV_DEFAULT | STV_PROTECTED) {
        return Err(DynamicSymbolError::NotFound);
    }
    match find_sysv_dynamic_symbol_in_scope(scope, name) {
        Ok(resolved) => Ok(resolved.runtime_address),
        Err(DynamicSymbolError::NotFound) if binding == STB_WEAK => Ok(0),
        Err(error) => Err(error),
    }
}

fn sysv_dynamic_symbol_name_at_index<'a>(
    object: &DynamicSymbolObject<'a>,
    symbol_index: u32,
) -> Result<(&'a [u8], u8, u8, u8, u16, u64), DynamicSymbolError> {
    if object.dynamic_size == 0 || object.dynamic_size % ELF64_DYN_ENTRY_SIZE as u64 != 0 {
        return Err(DynamicSymbolError::MalformedDynamicTable);
    }
    let (dynamic_start, dynamic_end) = image_range(
        object.image,
        object.image_vaddr_start,
        object.dynamic_vaddr,
        object.dynamic_size,
    )
    .map_err(|_| DynamicSymbolError::MalformedDynamicTable)?;
    let mut hash_vaddr = None;
    let mut symtab_vaddr = None;
    let mut strtab_vaddr = None;
    let mut strtab_size = None;
    let mut syment_size = None;
    let mut saw_gnu_hash = false;
    let mut terminated = false;
    for entry in object.image[dynamic_start..dynamic_end].chunks_exact(ELF64_DYN_ENTRY_SIZE) {
        let tag = i64::from_le_bytes(entry[..8].try_into().unwrap());
        let value = u64::from_le_bytes(entry[8..16].try_into().unwrap());
        if tag == DT_NULL {
            terminated = true;
            break;
        }
        let destination = match tag {
            DT_HASH => Some(&mut hash_vaddr),
            DT_SYMTAB => Some(&mut symtab_vaddr),
            DT_STRTAB => Some(&mut strtab_vaddr),
            DT_STRSZ => Some(&mut strtab_size),
            DT_SYMENT => Some(&mut syment_size),
            DT_GNU_HASH => {
                saw_gnu_hash = true;
                None
            }
            _ => None,
        };
        if let Some(destination) = destination {
            if destination.replace(value).is_some() {
                return Err(DynamicSymbolError::DuplicateMetadata);
            }
        }
    }
    if !terminated {
        return Err(DynamicSymbolError::MalformedDynamicTable);
    }
    let (hash_vaddr, symtab_vaddr, strtab_vaddr, strtab_size, syment_size) = match (
        hash_vaddr,
        symtab_vaddr,
        strtab_vaddr,
        strtab_size,
        syment_size,
    ) {
        (Some(hash), Some(symtab), Some(strtab), Some(strsz), Some(syment)) => {
            (hash, symtab, strtab, strsz, syment)
        }
        (None, _, _, _, _) if saw_gnu_hash => {
            return Err(DynamicSymbolError::UnsupportedHashFormat);
        }
        _ => return Err(DynamicSymbolError::MissingMetadata),
    };
    if syment_size != ELF64_SYM_ENTRY_SIZE as u64 {
        return Err(DynamicSymbolError::MalformedSymbolTable);
    }
    let (hash_start, _) = image_range(object.image, object.image_vaddr_start, hash_vaddr, 8)
        .map_err(|_| DynamicSymbolError::MalformedHashTable)?;
    let bucket_count = read_u32(object.image, hash_start) as u64;
    let symbol_count = read_u32(object.image, hash_start + 4) as u64;
    let hash_words = bucket_count
        .checked_add(symbol_count)
        .and_then(|count| count.checked_mul(4))
        .and_then(|bytes| bytes.checked_add(8))
        .ok_or(DynamicSymbolError::MalformedHashTable)?;
    let (hash_start, _) = image_range(
        object.image,
        object.image_vaddr_start,
        hash_vaddr,
        hash_words,
    )
    .map_err(|_| DynamicSymbolError::MalformedHashTable)?;
    if bucket_count == 0 || symbol_count == 0 {
        return Err(DynamicSymbolError::MalformedHashTable);
    }
    let bucket_start = hash_start + 8;
    for index in 0..bucket_count as usize + symbol_count as usize {
        let value = read_u32(object.image, bucket_start + index * 4) as u64;
        if value >= symbol_count && value != 0 {
            return Err(DynamicSymbolError::MalformedHashTable);
        }
    }
    let symbol_table_size = symbol_count
        .checked_mul(ELF64_SYM_ENTRY_SIZE as u64)
        .ok_or(DynamicSymbolError::MalformedSymbolTable)?;
    image_range(
        object.image,
        object.image_vaddr_start,
        symtab_vaddr,
        symbol_table_size,
    )
    .map_err(|_| DynamicSymbolError::MalformedSymbolTable)?;
    if symbol_index as u64 >= symbol_count {
        return Err(DynamicSymbolError::MalformedSymbolTable);
    }
    let symbol_offset = (symbol_index as u64)
        .checked_mul(ELF64_SYM_ENTRY_SIZE as u64)
        .and_then(|offset| symtab_vaddr.checked_add(offset))
        .ok_or(DynamicSymbolError::MalformedSymbolTable)?;
    let (symbol_start, _) = image_range(
        object.image,
        object.image_vaddr_start,
        symbol_offset,
        ELF64_SYM_ENTRY_SIZE as u64,
    )
    .map_err(|_| DynamicSymbolError::MalformedSymbolTable)?;
    let name_offset = read_u32(object.image, symbol_start) as u64;
    let (strings_start, strings_end) = image_range(
        object.image,
        object.image_vaddr_start,
        strtab_vaddr,
        strtab_size,
    )
    .map_err(|_| DynamicSymbolError::MalformedStringTable)?;
    let strings = &object.image[strings_start..strings_end];
    let name = terminated_string(
        strings,
        usize::try_from(name_offset).map_err(|_| DynamicSymbolError::MalformedStringTable)?,
    )?;
    let info = object.image[symbol_start + 4];
    let visibility = object.image[symbol_start + 5] & 0x3;
    let section_index = u16::from_le_bytes(
        object.image[symbol_start + 6..symbol_start + 8]
            .try_into()
            .unwrap(),
    );
    let value = read_u64(object.image, symbol_start + 8);
    Ok((
        name,
        info >> 4,
        info & 0xf,
        visibility,
        section_index,
        value,
    ))
}

fn image_range(
    image: &[u8],
    image_vaddr_start: u64,
    address: u64,
    size: u64,
) -> Result<(usize, usize), ()> {
    let start = address.checked_sub(image_vaddr_start).ok_or(())?;
    let end = start.checked_add(size).ok_or(())?;
    if end > image.len() as u64 || end > usize::MAX as u64 {
        return Err(());
    }
    Ok((start as usize, end as usize))
}

fn elf_hash(name: &[u8]) -> u32 {
    let mut hash = 0u32;
    for byte in name {
        hash = hash.wrapping_shl(4).wrapping_add(u32::from(*byte));
        let high = hash & 0xf000_0000;
        if high != 0 {
            hash ^= high >> 24;
            hash &= !high;
        }
    }
    hash
}

fn read_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn read_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

pub(crate) fn terminated_string(
    strings: &[u8],
    offset: usize,
) -> Result<&[u8], DynamicSymbolError> {
    let tail = strings
        .get(offset..)
        .ok_or(DynamicSymbolError::MalformedStringTable)?;
    let end = tail
        .iter()
        .position(|byte| *byte == 0)
        .ok_or(DynamicSymbolError::MalformedStringTable)?;
    Ok(&tail[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    const IMAGE_START: u64 = 0x1000;
    const DYNAMIC_OFFSET: usize = 0x20;
    const HASH_OFFSET: usize = 0x100;
    const SYMTAB_OFFSET: usize = 0x140;
    const STRTAB_OFFSET: usize = 0x1a0;
    const STRTAB_SIZE: u64 = 9;

    fn dyn_entry(tag: i64, value: u64) -> [u8; ELF64_DYN_ENTRY_SIZE] {
        let mut entry = [0; ELF64_DYN_ENTRY_SIZE];
        entry[..8].copy_from_slice(&tag.to_le_bytes());
        entry[8..].copy_from_slice(&value.to_le_bytes());
        entry
    }

    fn put_u32(image: &mut [u8], offset: usize, value: u32) {
        image[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn put_symbol(
        image: &mut [u8],
        index: usize,
        name: u32,
        info: u8,
        other: u8,
        shndx: u16,
        value: u64,
    ) {
        let offset = SYMTAB_OFFSET + index * ELF64_SYM_ENTRY_SIZE;
        image[offset..offset + 4].copy_from_slice(&name.to_le_bytes());
        image[offset + 4] = info;
        image[offset + 5] = other;
        image[offset + 6..offset + 8].copy_from_slice(&shndx.to_le_bytes());
        image[offset + 8..offset + 16].copy_from_slice(&value.to_le_bytes());
        image[offset + 16..offset + 24].copy_from_slice(&8u64.to_le_bytes());
    }

    fn fixture() -> [u8; 512] {
        let mut image = [0; 512];
        let dynamic = [
            dyn_entry(DT_HASH, IMAGE_START + HASH_OFFSET as u64),
            dyn_entry(DT_SYMTAB, IMAGE_START + SYMTAB_OFFSET as u64),
            dyn_entry(DT_SYMENT, ELF64_SYM_ENTRY_SIZE as u64),
            dyn_entry(DT_STRTAB, IMAGE_START + STRTAB_OFFSET as u64),
            dyn_entry(DT_STRSZ, STRTAB_SIZE),
            dyn_entry(DT_NULL, 0),
        ];
        for (index, entry) in dynamic.iter().enumerate() {
            let start = DYNAMIC_OFFSET + index * ELF64_DYN_ENTRY_SIZE;
            image[start..start + ELF64_DYN_ENTRY_SIZE].copy_from_slice(entry);
        }
        // One bucket, three symbols, followed by one bucket index and 3 chains.
        put_u32(&mut image, HASH_OFFSET, 1);
        put_u32(&mut image, HASH_OFFSET + 4, 3);
        put_u32(&mut image, HASH_OFFSET + 8, 1);
        put_u32(&mut image, HASH_OFFSET + 16, 2);
        // Symbol zero is the required undefined/null entry.
        put_symbol(
            &mut image,
            1,
            1,
            (STB_WEAK << 4) | 1,
            STV_DEFAULT,
            1,
            0x3000,
        );
        put_symbol(
            &mut image,
            2,
            1,
            (STB_GLOBAL << 4) | 1,
            STV_DEFAULT,
            1,
            0x4000,
        );
        image[STRTAB_OFFSET..STRTAB_OFFSET + STRTAB_SIZE as usize].copy_from_slice(b"\0foo\0bar\0");
        image
    }

    #[test]
    fn prefers_global_over_earlier_weak_and_calculates_runtime_address() {
        let image = fixture();
        let symbol = find_sysv_dynamic_symbol(
            &image,
            IMAGE_START,
            IMAGE_START + DYNAMIC_OFFSET as u64,
            (6 * ELF64_DYN_ENTRY_SIZE) as u64,
            b"foo",
        )
        .unwrap();
        assert_eq!(symbol.binding, STB_GLOBAL);
        assert_eq!(symbol.value, 0x4000);
        assert_eq!(symbol.size, 8);
        assert_eq!(symbol.runtime_value(0x10000), Ok(0x14000));
    }

    #[test]
    fn finds_weak_symbol_and_preserves_absolute_symbol_value() {
        let mut image = fixture();
        put_symbol(
            &mut image,
            2,
            1,
            (STB_GLOBAL << 4) | 1,
            STV_DEFAULT,
            SHN_UNDEF,
            0x4000,
        );
        let symbol = find_sysv_dynamic_symbol(
            &image,
            IMAGE_START,
            IMAGE_START + DYNAMIC_OFFSET as u64,
            (6 * ELF64_DYN_ENTRY_SIZE) as u64,
            b"foo",
        )
        .unwrap();
        assert_eq!(symbol.binding, STB_WEAK);
        let absolute = DynamicSymbol {
            section_index: SHN_ABS,
            value: 0x55,
            ..symbol
        };
        assert_eq!(absolute.runtime_value(u64::MAX), Ok(0x55));
    }

    #[test]
    fn rejects_undefined_hidden_missing_and_invalid_names() {
        let mut image = fixture();
        put_symbol(
            &mut image,
            1,
            1,
            (STB_GLOBAL << 4) | 1,
            STV_DEFAULT,
            SHN_UNDEF,
            0x3000,
        );
        put_symbol(&mut image, 2, 1, (STB_GLOBAL << 4) | 1, 2, 1, 0x4000);
        let args = (
            &image[..],
            IMAGE_START,
            IMAGE_START + DYNAMIC_OFFSET as u64,
            (6 * ELF64_DYN_ENTRY_SIZE) as u64,
        );
        assert_eq!(
            find_sysv_dynamic_symbol(args.0, args.1, args.2, args.3, b"foo"),
            Err(DynamicSymbolError::NotFound)
        );
        assert_eq!(
            find_sysv_dynamic_symbol(args.0, args.1, args.2, args.3, b""),
            Err(DynamicSymbolError::InvalidName)
        );
        assert_eq!(
            find_sysv_dynamic_symbol(args.0, args.1, args.2, args.3, b"foo\0bar"),
            Err(DynamicSymbolError::InvalidName)
        );
    }

    #[test]
    fn rejects_malformed_hash_and_dynamic_metadata() {
        let mut image = fixture();
        put_u32(&mut image, HASH_OFFSET + 8, 9);
        assert_eq!(
            find_sysv_dynamic_symbol(
                &image,
                IMAGE_START,
                IMAGE_START + DYNAMIC_OFFSET as u64,
                96,
                b"foo"
            ),
            Err(DynamicSymbolError::MalformedHashTable)
        );
        let mut image = fixture();
        put_u32(&mut image, HASH_OFFSET + 16, 1);
        assert_eq!(
            find_sysv_dynamic_symbol(
                &image,
                IMAGE_START,
                IMAGE_START + DYNAMIC_OFFSET as u64,
                96,
                b"foo"
            ),
            Err(DynamicSymbolError::MalformedHashTable)
        );
        let mut image = fixture();
        put_u32(&mut image, HASH_OFFSET, 0);
        assert_eq!(
            find_sysv_dynamic_symbol(
                &image,
                IMAGE_START,
                IMAGE_START + DYNAMIC_OFFSET as u64,
                96,
                b"foo"
            ),
            Err(DynamicSymbolError::MalformedHashTable)
        );
        let mut image = fixture();
        image[DYNAMIC_OFFSET..DYNAMIC_OFFSET + 8].copy_from_slice(&DT_GNU_HASH.to_le_bytes());
        assert_eq!(
            find_sysv_dynamic_symbol(
                &image,
                IMAGE_START,
                IMAGE_START + DYNAMIC_OFFSET as u64,
                96,
                b"foo"
            ),
            Err(DynamicSymbolError::UnsupportedHashFormat)
        );
        let mut image = fixture();
        let duplicate = dyn_entry(DT_SYMTAB, IMAGE_START + SYMTAB_OFFSET as u64);
        image[DYNAMIC_OFFSET + 5 * ELF64_DYN_ENTRY_SIZE..DYNAMIC_OFFSET + 6 * ELF64_DYN_ENTRY_SIZE]
            .copy_from_slice(&duplicate);
        image[DYNAMIC_OFFSET + 6 * ELF64_DYN_ENTRY_SIZE..DYNAMIC_OFFSET + 7 * ELF64_DYN_ENTRY_SIZE]
            .copy_from_slice(&dyn_entry(DT_NULL, 0));
        assert_eq!(
            find_sysv_dynamic_symbol(
                &image,
                IMAGE_START,
                IMAGE_START + DYNAMIC_OFFSET as u64,
                128,
                b"foo"
            ),
            Err(DynamicSymbolError::DuplicateMetadata)
        );
    }

    #[test]
    fn resolves_ordered_scope_with_global_precedence_and_runtime_bias() {
        let mut weak_image = fixture();
        put_symbol(
            &mut weak_image,
            2,
            1,
            (STB_GLOBAL << 4) | 1,
            STV_DEFAULT,
            SHN_UNDEF,
            0,
        );
        let strong_image = fixture();
        let scope = [
            DynamicSymbolObject {
                image: &weak_image,
                image_vaddr_start: IMAGE_START,
                dynamic_vaddr: IMAGE_START + DYNAMIC_OFFSET as u64,
                dynamic_size: (6 * ELF64_DYN_ENTRY_SIZE) as u64,
                load_bias: 0x10000,
            },
            DynamicSymbolObject {
                image: &strong_image,
                image_vaddr_start: IMAGE_START,
                dynamic_vaddr: IMAGE_START + DYNAMIC_OFFSET as u64,
                dynamic_size: (6 * ELF64_DYN_ENTRY_SIZE) as u64,
                load_bias: 0x20000,
            },
        ];
        let resolved = find_sysv_dynamic_symbol_in_scope(&scope, b"foo").unwrap();
        assert_eq!(resolved.object_index, 1);
        assert_eq!(resolved.symbol.binding, STB_GLOBAL);
        assert_eq!(resolved.runtime_address, 0x24000);
    }

    #[test]
    fn resolves_first_weak_when_scope_has_no_global_definition() {
        let mut first = fixture();
        put_symbol(
            &mut first,
            2,
            1,
            (STB_GLOBAL << 4) | 1,
            STV_DEFAULT,
            SHN_UNDEF,
            0,
        );
        let mut second = first;
        put_symbol(
            &mut second,
            1,
            1,
            (STB_WEAK << 4) | 1,
            STV_DEFAULT,
            1,
            0x5000,
        );
        let scope = [
            DynamicSymbolObject {
                image: &first,
                image_vaddr_start: IMAGE_START,
                dynamic_vaddr: IMAGE_START + DYNAMIC_OFFSET as u64,
                dynamic_size: (6 * ELF64_DYN_ENTRY_SIZE) as u64,
                load_bias: 0x10000,
            },
            DynamicSymbolObject {
                image: &second,
                image_vaddr_start: IMAGE_START,
                dynamic_vaddr: IMAGE_START + DYNAMIC_OFFSET as u64,
                dynamic_size: (6 * ELF64_DYN_ENTRY_SIZE) as u64,
                load_bias: 0x20000,
            },
        ];
        let resolved = find_sysv_dynamic_symbol_in_scope(&scope, b"foo").unwrap();
        assert_eq!(resolved.object_index, 0);
        assert_eq!(resolved.symbol.binding, STB_WEAK);
        assert_eq!(resolved.runtime_address, 0x13000);
    }

    #[test]
    fn resolves_undefined_symbol_indices_from_requester_tables_and_scope() {
        let mut requester_image = fixture();
        put_symbol(
            &mut requester_image,
            2,
            1,
            (STB_GLOBAL << 4) | 1,
            STV_DEFAULT,
            SHN_UNDEF,
            0,
        );
        let provider_image = fixture();
        let requester = DynamicSymbolObject {
            image: &requester_image,
            image_vaddr_start: IMAGE_START,
            dynamic_vaddr: IMAGE_START + DYNAMIC_OFFSET as u64,
            dynamic_size: (6 * ELF64_DYN_ENTRY_SIZE) as u64,
            load_bias: 0,
        };
        let scope = [DynamicSymbolObject {
            image: &provider_image,
            image_vaddr_start: IMAGE_START,
            dynamic_vaddr: IMAGE_START + DYNAMIC_OFFSET as u64,
            dynamic_size: (6 * ELF64_DYN_ENTRY_SIZE) as u64,
            load_bias: 0x20000,
        }];
        assert_eq!(
            resolve_sysv_undefined_symbol(&requester, 2, &scope),
            Ok(0x24000)
        );
        assert_eq!(resolve_sysv_undefined_symbol(&requester, 0, &[]), Ok(0));
        assert_eq!(
            resolve_sysv_undefined_symbol(&requester, 2, &[]),
            Err(DynamicSymbolError::NotFound)
        );

        let mut weak_image = fixture();
        put_symbol(
            &mut weak_image,
            2,
            1,
            (STB_WEAK << 4) | 1,
            STV_DEFAULT,
            SHN_UNDEF,
            0,
        );
        let weak_requester = DynamicSymbolObject {
            image: &weak_image,
            image_vaddr_start: IMAGE_START,
            dynamic_vaddr: IMAGE_START + DYNAMIC_OFFSET as u64,
            dynamic_size: (6 * ELF64_DYN_ENTRY_SIZE) as u64,
            load_bias: 0,
        };
        assert_eq!(
            resolve_sysv_undefined_symbol(&weak_requester, 2, &[]),
            Ok(0)
        );
    }

    #[test]
    fn resolves_defined_symbols_with_local_and_protected_binding_rules() {
        let mut requester_image = fixture();
        put_symbol(
            &mut requester_image,
            1,
            1,
            (STB_LOCAL << 4) | 3,
            STV_DEFAULT,
            1,
            0x123,
        );
        put_symbol(
            &mut requester_image,
            2,
            1,
            (STB_GLOBAL << 4) | 1,
            STV_PROTECTED,
            1,
            0x4000,
        );
        let provider_image = fixture();
        let requester = DynamicSymbolObject {
            image: &requester_image,
            image_vaddr_start: IMAGE_START,
            dynamic_vaddr: IMAGE_START + DYNAMIC_OFFSET as u64,
            dynamic_size: (6 * ELF64_DYN_ENTRY_SIZE) as u64,
            load_bias: 0x10000,
        };
        let scope = [DynamicSymbolObject {
            image: &provider_image,
            image_vaddr_start: IMAGE_START,
            dynamic_vaddr: IMAGE_START + DYNAMIC_OFFSET as u64,
            dynamic_size: (6 * ELF64_DYN_ENTRY_SIZE) as u64,
            load_bias: 0x30000,
        }];
        assert_eq!(
            resolve_sysv_dynamic_symbol_index(&requester, 1, &scope),
            Ok(0x10123)
        );
        assert_eq!(
            resolve_sysv_dynamic_symbol_index(&requester, 2, &scope),
            Ok(0x14000)
        );
        assert_eq!(
            resolve_sysv_dynamic_symbol_index(&requester, 0, &scope),
            Ok(0)
        );
    }

    #[test]
    fn rejects_malformed_undefined_symbol_indices() {
        let mut image = fixture();
        put_symbol(
            &mut image,
            2,
            1,
            (STB_GLOBAL << 4) | 1,
            STV_DEFAULT,
            1,
            0x4000,
        );
        let requester = DynamicSymbolObject {
            image: &image,
            image_vaddr_start: IMAGE_START,
            dynamic_vaddr: IMAGE_START + DYNAMIC_OFFSET as u64,
            dynamic_size: (6 * ELF64_DYN_ENTRY_SIZE) as u64,
            load_bias: 0,
        };
        assert_eq!(
            resolve_sysv_undefined_symbol(&requester, 2, &[]),
            Err(DynamicSymbolError::MalformedSymbolTable)
        );
        assert_eq!(
            resolve_sysv_undefined_symbol(&requester, 3, &[]),
            Err(DynamicSymbolError::MalformedSymbolTable)
        );
    }

    fn rela_symbol(symbol_index: u32) -> [u8; ELF64_RELA_ENTRY_SIZE] {
        let mut record = [0; ELF64_RELA_ENTRY_SIZE];
        let info = (u64::from(symbol_index) << 32) | 1;
        record[8..16].copy_from_slice(&info.to_le_bytes());
        record
    }

    #[test]
    fn resolves_rela_symbol_values_transactionally() {
        let mut requester_image = fixture();
        put_symbol(
            &mut requester_image,
            2,
            1,
            (STB_GLOBAL << 4) | 1,
            STV_DEFAULT,
            SHN_UNDEF,
            0,
        );
        let provider_image = fixture();
        let requester = DynamicSymbolObject {
            image: &requester_image,
            image_vaddr_start: IMAGE_START,
            dynamic_vaddr: IMAGE_START + DYNAMIC_OFFSET as u64,
            dynamic_size: (6 * ELF64_DYN_ENTRY_SIZE) as u64,
            load_bias: 0x10000,
        };
        let scope = [
            requester,
            DynamicSymbolObject {
                image: &provider_image,
                image_vaddr_start: IMAGE_START,
                dynamic_vaddr: IMAGE_START + DYNAMIC_OFFSET as u64,
                dynamic_size: (6 * ELF64_DYN_ENTRY_SIZE) as u64,
                load_bias: 0x20000,
            },
        ];
        let mut table = [0; 3 * ELF64_RELA_ENTRY_SIZE];
        for (index, symbol_index) in [2, 1, 0].into_iter().enumerate() {
            let record = rela_symbol(symbol_index);
            let start = index * ELF64_RELA_ENTRY_SIZE;
            table[start..start + ELF64_RELA_ENTRY_SIZE].copy_from_slice(&record);
        }
        let mut values = [None; 3];
        resolve_sysv_rela_symbols(&requester, &table, &scope, &mut values).unwrap();
        assert_eq!(values, [Some(0), Some(0x24000), Some(0x24000)]);

        let mut malformed_table = [0; 2 * ELF64_RELA_ENTRY_SIZE];
        malformed_table[..ELF64_RELA_ENTRY_SIZE].copy_from_slice(&rela_symbol(2));
        malformed_table[ELF64_RELA_ENTRY_SIZE..].copy_from_slice(&rela_symbol(3));
        let before = values;
        assert_eq!(
            resolve_sysv_rela_symbols(&requester, &malformed_table, &scope, &mut values),
            Err(DynamicSymbolError::MalformedSymbolTable)
        );
        assert_eq!(values, before);
        assert_eq!(
            resolve_sysv_rela_symbols(&requester, &[0; 23], &scope, &mut values),
            Err(DynamicSymbolError::MalformedSymbolTable)
        );
    }

    #[test]
    fn reports_runtime_address_overflow_and_rejects_bad_string_table() {
        let symbol = DynamicSymbol {
            value: u64::MAX,
            section_index: 1,
            size: 0,
            binding: STB_GLOBAL,
            symbol_type: 1,
            visibility: STV_DEFAULT,
        };
        assert_eq!(
            symbol.runtime_value(1),
            Err(DynamicSymbolError::AddressOverflow)
        );
        let tls_symbol = DynamicSymbol {
            symbol_type: STT_TLS,
            ..symbol
        };
        assert_eq!(
            tls_symbol.runtime_value(0),
            Err(DynamicSymbolError::UnsupportedSymbolType)
        );
        let mut image = fixture();
        image[DYNAMIC_OFFSET + 4 * ELF64_DYN_ENTRY_SIZE + 8
            ..DYNAMIC_OFFSET + 4 * ELF64_DYN_ENTRY_SIZE + 16]
            .copy_from_slice(&4u64.to_le_bytes());
        let result = find_sysv_dynamic_symbol(
            &image,
            IMAGE_START,
            IMAGE_START + DYNAMIC_OFFSET as u64,
            96,
            b"foo",
        );
        assert_eq!(result, Err(DynamicSymbolError::MalformedStringTable));
    }
}
