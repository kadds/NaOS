//! Bounded ELF symbol indexing shared by NaOS process tools.

#[cfg(target_os = "naos")]
#[used]
static _NAOS_SYS_LINK: unsafe extern "C" fn(naos_sys::Handle) -> naos_sys::Status =
    naos_sys::_na_handle_close;

mod unwind;
pub use unwind::UnwindRegs;

use core::fmt::{self, Write};
use core::mem::{align_of, size_of};
use core::ptr;
use std::sync::Mutex;

use object::{
    Architecture, BinaryFormat, Object, ObjectKind, ObjectSegment, ObjectSymbol, SegmentFlags,
    SymbolKind,
};

// Keep the ET_DYN self-contained for the byte primitives LLVM may emit while
// lowering Rust copies. NaOS executables link mlibc statically and deliberately
// hide its libc symbols, so a shared object must not accidentally bind these
// operations to the main executable's private copy.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn memcpy(destination: *mut u8, source: *const u8, count: usize) -> *mut u8 {
    let result = destination;
    unsafe {
        core::arch::asm!(
            "rep movsb",
            inout("rdi") destination => _,
            inout("rsi") source => _,
            inout("rcx") count => _,
            options(nostack, preserves_flags),
        );
    }
    result
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memmove(destination: *mut u8, source: *const u8, count: usize) -> *mut u8 {
    let d = destination as usize;
    let s = source as usize;
    if d < s || d >= s.saturating_add(count) {
        unsafe { memcpy(destination, source, count) }
    } else {
        for i in (0..count).rev() {
            unsafe {
                destination.add(i).write(source.add(i).read());
            }
        }
        destination
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memset(destination: *mut u8, value: i32, count: usize) -> *mut u8 {
    let result = destination;
    unsafe {
        core::arch::asm!(
            "rep stosb",
            inout("rdi") destination => _,
            inout("rcx") count => _,
            in("al") value as u8,
            options(nostack, preserves_flags),
        );
    }
    result
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn memcmp(left: *const u8, right: *const u8, count: usize) -> i32 {
    for offset in 0..count {
        let left_byte = unsafe { ptr::read_volatile(left.add(offset)) };
        let right_byte = unsafe { ptr::read_volatile(right.add(offset)) };
        if left_byte != right_byte {
            return i32::from(left_byte) - i32::from(right_byte);
        }
    }
    0
}

pub const ABI_MAJOR: u16 = 1;
pub const ABI_MINOR: u16 = 0;
pub const FEATURE_BUILD_ID: u64 = 1 << 0;
pub const FEATURE_LOOKUP_PC: u64 = 1 << 1;
pub const FEATURE_LOOKUP_FUNCTION: u64 = 1 << 2;

const MAX_IMAGE_BYTES: usize = 128 * 1024 * 1024;
const MAX_BUILD_ID_BYTES: usize = 64;
const MAX_SYMBOLS: usize = 1_000_000;
const MAX_NAME_STORAGE: usize = 64 << 20;
const MAX_INDEXES: usize = 64;
const MAX_EXECUTABLE_SEGMENTS: usize = 128;
const MAX_SYMBOL_NAME_BYTES: usize = 4096;
const MAX_QUERY_BYTES: usize = 4096;

#[repr(u32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Ok = 0,
    InvalidArgument = 1,
    InvalidElf = 2,
    UnsupportedImage = 3,
    IdentityMismatch = 4,
    LimitExceeded = 5,
    OutOfMemory = 6,
    NotFound = 7,
    InvalidHandle = 8,
    BufferTooSmall = 9,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Outcome {
    pub error: u32,
    pub reserved: u32,
    pub required_raw_name: u64,
    pub required_display_name: u64,
}

impl Outcome {
    const fn new(error: Error) -> Self {
        Self {
            error: error as u32,
            reserved: 0,
            required_raw_name: 0,
            required_display_name: 0,
        }
    }

    const fn names(error: Error, raw: usize, display: usize) -> Self {
        Self {
            error: error as u32,
            reserved: 0,
            required_raw_name: raw as u64,
            required_display_name: display as u64,
        }
    }

    const OK: Self = Self::new(Error::Ok);
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct OpenRequest {
    pub struct_size: u32,
    pub flags: u32,
    pub image: *const u8,
    pub image_len: u64,
    pub debug_image: *const u8,
    pub debug_image_len: u64,
    pub expected_build_id: *const u8,
    pub expected_build_id_len: u32,
    pub reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Mapping {
    pub struct_size: u32,
    pub flags: u32,
    pub runtime_start: u64,
    pub runtime_end: u64,
    pub file_offset: u64,
    pub load_bias: u64,
    pub image_build_id: *const u8,
    pub image_build_id_len: u32,
    pub reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SymbolInfo {
    pub struct_size: u32,
    pub flags: u32,
    pub elf_address: u64,
    pub file_offset: u64,
    pub symbol_size: u64,
    pub function_offset: u64,
}

#[repr(C)]
pub struct ApiV1 {
    pub struct_size: u32,
    pub abi_major: u16,
    pub abi_minor: u16,
    pub features: u64,
    pub open: unsafe extern "C" fn(*const OpenRequest, *mut u64) -> Outcome,
    pub close: extern "C" fn(u64) -> Outcome,
    pub lookup_pc: unsafe extern "C" fn(
        u64,
        *const Mapping,
        u64,
        *mut SymbolInfo,
        *mut u8,
        usize,
        *mut u8,
        usize,
    ) -> Outcome,
    pub function_count: unsafe extern "C" fn(u64, *const u8, usize, *mut u64) -> Outcome,
    pub function_candidate: unsafe extern "C" fn(
        u64,
        *const u8,
        usize,
        u64,
        *mut SymbolInfo,
        *mut u8,
        usize,
        *mut u8,
        usize,
    ) -> Outcome,
}

#[derive(Clone)]
struct LoadSegment {
    address: u64,
    memory_size: u64,
    file_offset: u64,
    file_size: u64,
}

#[derive(Clone)]
struct Symbol {
    address: u64,
    size: u64,
    section: usize,
    file_offset: u64,
    raw_name: Vec<u8>,
    display_name: Vec<u8>,
}

struct Index {
    build_id: Vec<u8>,
    executable_segments: Vec<LoadSegment>,
    symbols: Vec<Symbol>,
    unwind: unwind::UnwindData,
}

struct Slot {
    generation: u32,
    retired: bool,
    index: Option<Index>,
}

static INDEXES: Mutex<[Slot; MAX_INDEXES]> = Mutex::new(
    [const {
        Slot {
            generation: 1,
            retired: false,
            index: None,
        }
    }; MAX_INDEXES],
);

#[unsafe(no_mangle)]
pub extern "C" fn naos_symbols_get_api_v1() -> *const ApiV1 {
    static API: ApiV1 = ApiV1 {
        struct_size: size_of::<ApiV1>() as u32,
        abi_major: ABI_MAJOR,
        abi_minor: ABI_MINOR,
        features: FEATURE_BUILD_ID | FEATURE_LOOKUP_PC | FEATURE_LOOKUP_FUNCTION,
        open: naos_symbols_open_v1,
        close: naos_symbols_close_v1,
        lookup_pc: naos_symbols_lookup_pc_v1,
        function_count: naos_symbols_function_count_v1,
        function_candidate: naos_symbols_function_candidate_v1,
    };
    ptr::addr_of!(API)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn naos_symbols_unwind_dwarf_v1(
    index_handle: u64,
    load_bias: u64,
    regs: *const UnwindRegs,
    stack_addr: u64,
    stack_bytes: *const u8,
    stack_len: u64,
    out_pcs: *mut u64,
    max_pcs: u64,
    out_count: *mut u64,
    out_truncated: *mut u32,
) -> u32 {
    if regs.is_null()
        || !regs.is_aligned()
        || out_pcs.is_null()
        || !out_pcs.is_aligned()
        || out_count.is_null()
        || !out_count.is_aligned()
        || out_truncated.is_null()
        || !out_truncated.is_aligned()
        || max_pcs == 0
        || (stack_len > 0 && stack_bytes.is_null())
        || stack_len > 65536
    {
        return Error::InvalidArgument as u32;
    }
    let Ok(mut indexes) = INDEXES.lock() else {
        return Error::InvalidHandle as u32;
    };
    let Some(index) = get_slot_mut(&mut *indexes, index_handle).and_then(|slot| slot.index.as_ref()) else {
        return Error::InvalidHandle as u32;
    };
    let regs_val = unsafe { *regs };
    let stack = if stack_len == 0 {
        &[]
    } else {
        unsafe { core::slice::from_raw_parts(stack_bytes, stack_len as usize) }
    };
    let cap = (max_pcs as usize).min(64);
    let pcs = unsafe { core::slice::from_raw_parts_mut(out_pcs, cap) };
    let (count, truncated) = unwind::unwind_x86_64(&index.unwind, load_bias, regs_val, stack_addr, stack, pcs);
    unsafe {
        *out_count = count as u64;
        *out_truncated = u32::from(truncated);
    }
    Error::Ok as u32
}

/// Build an index from caller-owned immutable ELF views.
///
/// The symbol and mapping metadata is copied into bounded process-local
/// storage. The caller must provide readable mappings for the duration of
/// this call.
pub unsafe extern "C" fn naos_symbols_open_v1(
    request: *const OpenRequest,
    output_index: *mut u64,
) -> Outcome {
    if request.is_null()
        || !request.is_aligned()
        || output_index.is_null()
        || !output_index.is_aligned()
    {
        return Outcome::new(Error::InvalidArgument);
    }
    let request = unsafe { &*request };
    if request.struct_size < size_of::<OpenRequest>() as u32
        || request.flags != 0
        || request.reserved != 0
    {
        return Outcome::new(Error::InvalidArgument);
    }
    let image =
        match unsafe { input_bytes(request.image, request.image_len, MAX_IMAGE_BYTES, false) } {
            Ok(bytes) => bytes,
            Err(error) => return Outcome::new(error),
        };
    let debug_image = match unsafe {
        input_bytes(
            request.debug_image,
            request.debug_image_len,
            MAX_IMAGE_BYTES,
            true,
        )
    } {
        Ok(bytes) => bytes,
        Err(error) => return Outcome::new(error),
    };
    let expected_build_id = match unsafe {
        input_bytes(
            request.expected_build_id,
            request.expected_build_id_len.into(),
            MAX_BUILD_ID_BYTES,
            false,
        )
    } {
        Ok(bytes) if !bytes.is_empty() => bytes,
        Ok(_) => return Outcome::new(Error::InvalidArgument),
        Err(error) => return Outcome::new(error),
    };

    let index = match build_index(image, debug_image, expected_build_id) {
        Ok(index) => index,
        Err(error) => return Outcome::new(error),
    };
    let mut indexes = match INDEXES.lock() {
        Ok(guard) => guard,
        Err(_) => return Outcome::new(Error::InvalidHandle),
    };
    let Some(slot_index) = indexes
        .iter()
        .position(|slot| !slot.retired && slot.index.is_none())
    else {
        return Outcome::new(Error::LimitExceeded);
    };
    let slot = &mut indexes[slot_index];
    slot.index = Some(index);
    unsafe { output_index.write(make_handle(slot_index, slot.generation)) };
    Outcome::OK
}

pub extern "C" fn naos_symbols_close_v1(index: u64) -> Outcome {
    let mut indexes = match INDEXES.lock() {
        Ok(guard) => guard,
        Err(_) => return Outcome::new(Error::InvalidHandle),
    };
    let Some(slot) = get_slot_mut(&mut *indexes, index) else {
        return Outcome::new(Error::InvalidHandle);
    };
    let removed = slot.index.take();
    if slot.generation == u32::MAX {
        slot.retired = true;
    } else {
        slot.generation += 1;
    }
    drop(indexes);
    drop(removed);
    Outcome::OK
}

pub unsafe extern "C" fn naos_symbols_lookup_pc_v1(
    index: u64,
    mapping: *const Mapping,
    pc: u64,
    output: *mut SymbolInfo,
    raw_name: *mut u8,
    raw_capacity: usize,
    display_name: *mut u8,
    display_capacity: usize,
) -> Outcome {
    if mapping.is_null() || !mapping.is_aligned() || !valid_info_output(output) {
        return Outcome::new(Error::InvalidArgument);
    }
    let mapping = unsafe { &*mapping };
    if mapping.struct_size < size_of::<Mapping>() as u32
        || mapping.flags != 0
        || mapping.reserved != 0
        || mapping.runtime_start >= mapping.runtime_end
    {
        return Outcome::new(Error::InvalidArgument);
    }
    let identity = match unsafe {
        input_bytes(
            mapping.image_build_id,
            mapping.image_build_id_len.into(),
            MAX_BUILD_ID_BYTES,
            false,
        )
    } {
        Ok(identity) => identity,
        Err(error) => return Outcome::new(error),
    };
    if identity.is_empty() {
        return Outcome::new(Error::InvalidArgument);
    }
    let mut indexes = match INDEXES.lock() {
        Ok(guard) => guard,
        Err(_) => return Outcome::new(Error::InvalidHandle),
    };
    let Some(index) = get_index_mut(&mut *indexes, index) else {
        return Outcome::new(Error::InvalidHandle);
    };
    if identity != index.build_id {
        return Outcome::new(Error::IdentityMismatch);
    }
    if pc < mapping.runtime_start || pc >= mapping.runtime_end || pc < mapping.load_bias {
        return Outcome::new(Error::NotFound);
    }
    let elf_address = pc - mapping.load_bias;
    let Some(pc_file_offset) = index
        .executable_segments
        .iter()
        .find_map(|segment| executable_file_offset(segment, elf_address))
    else {
        return Outcome::new(Error::NotFound);
    };
    let Some(mapping_file_offset) = mapping.file_offset.checked_add(pc - mapping.runtime_start)
    else {
        return Outcome::new(Error::InvalidArgument);
    };
    if mapping_file_offset != pc_file_offset {
        return Outcome::new(Error::IdentityMismatch);
    }

    let Some(symbol) = find_symbol_for_pc(&index.symbols, elf_address) else {
        return Outcome::new(Error::NotFound);
    };
    write_symbol_output(
        symbol,
        elf_address,
        output,
        raw_name,
        raw_capacity,
        display_name,
        display_capacity,
    )
}

pub unsafe extern "C" fn naos_symbols_function_count_v1(
    index: u64,
    query: *const u8,
    query_len: usize,
    output_count: *mut u64,
) -> Outcome {
    if output_count.is_null() || !output_count.is_aligned() {
        return Outcome::new(Error::InvalidArgument);
    }
    let query = match unsafe { input_bytes(query, query_len as u64, MAX_QUERY_BYTES, false) } {
        Ok(query) if !query.is_empty() => query,
        Ok(_) => return Outcome::new(Error::InvalidArgument),
        Err(error) => return Outcome::new(error),
    };
    let mut indexes = match INDEXES.lock() {
        Ok(guard) => guard,
        Err(_) => return Outcome::new(Error::InvalidHandle),
    };
    let Some(index) = get_index_mut(&mut *indexes, index) else {
        return Outcome::new(Error::InvalidHandle);
    };
    let count = index
        .symbols
        .iter()
        .filter(|symbol| symbol_matches(symbol, query))
        .count();
    unsafe { output_count.write(count as u64) };
    Outcome::OK
}

pub unsafe extern "C" fn naos_symbols_function_candidate_v1(
    index: u64,
    query: *const u8,
    query_len: usize,
    ordinal: u64,
    output: *mut SymbolInfo,
    raw_name: *mut u8,
    raw_capacity: usize,
    display_name: *mut u8,
    display_capacity: usize,
) -> Outcome {
    if !valid_info_output(output) {
        return Outcome::new(Error::InvalidArgument);
    }
    let query = match unsafe { input_bytes(query, query_len as u64, MAX_QUERY_BYTES, false) } {
        Ok(query) if !query.is_empty() => query,
        Ok(_) => return Outcome::new(Error::InvalidArgument),
        Err(error) => return Outcome::new(error),
    };
    let mut indexes = match INDEXES.lock() {
        Ok(guard) => guard,
        Err(_) => return Outcome::new(Error::InvalidHandle),
    };
    let Some(index) = get_index_mut(&mut *indexes, index) else {
        return Outcome::new(Error::InvalidHandle);
    };
    let Some(symbol) = index
        .symbols
        .iter()
        .filter(|symbol| symbol_matches(symbol, query))
        .nth(ordinal as usize)
    else {
        return Outcome::new(Error::NotFound);
    };
    write_symbol_output(
        symbol,
        symbol.address,
        output,
        raw_name,
        raw_capacity,
        display_name,
        display_capacity,
    )
}

fn build_index(image: &[u8], debug_image: &[u8], expected_build_id: &[u8]) -> Result<Index, Error> {
    let file = parse_elf(image)?;
    let build_id = file
        .build_id()
        .map_err(|_| Error::InvalidElf)?
        .ok_or(Error::IdentityMismatch)?;
    if build_id != expected_build_id {
        return Err(Error::IdentityMismatch);
    }
    let mut executable_segments = Vec::new();
    for segment in file.segments() {
        let flags = segment.flags();
        let SegmentFlags::Elf { p_type, .. } = flags else {
            continue;
        };
        if p_type != object::elf::PT_LOAD || !segment.permissions().executable() {
            continue;
        }
        let (file_offset, file_size) = segment.file_range();
        if file_size > segment.size()
            || file_offset
                .checked_add(file_size)
                .is_none_or(|end| end > image.len() as u64)
            || segment.address().checked_add(segment.size()).is_none()
        {
            return Err(Error::InvalidElf);
        }
        if executable_segments.len() >= MAX_EXECUTABLE_SEGMENTS {
            return Err(Error::LimitExceeded);
        }
        if executable_segments.try_reserve(1).is_err() {
            return Err(Error::OutOfMemory);
        }
        executable_segments.push(LoadSegment {
            address: segment.address(),
            memory_size: segment.size(),
            file_offset,
            file_size,
        });
    }
    if executable_segments.is_empty() {
        return Err(Error::UnsupportedImage);
    }

    let debug;
    let symbol_file = if debug_image.is_empty() {
        &file
    } else {
        debug = parse_elf(debug_image)?;
        let debug_id = debug
            .build_id()
            .map_err(|_| Error::InvalidElf)?
            .ok_or(Error::IdentityMismatch)?;
        if debug_id != expected_build_id {
            return Err(Error::IdentityMismatch);
        }
        &debug
    };

    let mut symbols = Vec::new();
    let mut budget = MAX_NAME_STORAGE;
    append_symbols(
        symbol_file.symbols(),
        &mut symbols,
        &executable_segments,
        &mut budget,
    )?;
    append_symbols(
        file.dynamic_symbols(),
        &mut symbols,
        &executable_segments,
        &mut budget,
    )?;
    symbols.sort_unstable_by(|left, right| {
        left.address
            .cmp(&right.address)
            .then_with(|| left.raw_name.cmp(&right.raw_name))
    });
    symbols.dedup_by(|right, left| {
        right.address == left.address
            && right.section == left.section
            && right.raw_name == left.raw_name
    });
    let mut build_id = Vec::new();
    build_id
        .try_reserve_exact(expected_build_id.len())
        .map_err(|_| Error::OutOfMemory)?;
    build_id.extend_from_slice(expected_build_id);
    let unwind = unwind::extract_unwind_data(symbol_file, &file);
    Ok(Index {
        build_id,
        executable_segments,
        symbols,
        unwind,
    })
}

fn append_symbols<'data, S: ObjectSymbol<'data>>(
    source: impl Iterator<Item = S>,
    output: &mut Vec<Symbol>,
    executable_segments: &[LoadSegment],
    budget: &mut usize,
) -> Result<(), Error> {
    for symbol in source {
        if !symbol.is_definition() || symbol.kind() != SymbolKind::Text {
            continue;
        }
        let name = symbol.name_bytes().map_err(|_| Error::InvalidElf)?;
        if name.is_empty() || name.len() > MAX_SYMBOL_NAME_BYTES {
            continue;
        }
        let address = symbol.address();
        let Some(file_offset) = executable_segments
            .iter()
            .find_map(|segment| executable_file_offset(segment, address))
        else {
            continue;
        };
        if output.len() >= MAX_SYMBOLS {
            return Err(Error::LimitExceeded);
        }
        let display_name = demangle(name)?;
        *budget = budget
            .checked_sub(name.len() + display_name.len())
            .ok_or(Error::LimitExceeded)?;
        let mut raw_name = Vec::new();
        raw_name
            .try_reserve_exact(name.len())
            .map_err(|_| Error::OutOfMemory)?;
        raw_name.extend_from_slice(name);
        output.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
        output.push(Symbol {
            address,
            size: symbol.size(),
            section: symbol
                .section_index()
                .map(|section| section.0)
                .unwrap_or(usize::MAX),
            file_offset,
            raw_name,
            display_name,
        });
    }
    Ok(())
}

fn parse_elf(bytes: &[u8]) -> Result<object::File<'_>, Error> {
    let file = object::File::parse(bytes).map_err(|_| Error::InvalidElf)?;
    if file.format() != BinaryFormat::Elf
        || file.architecture() != Architecture::X86_64
        || !file.is_64()
        || !file.is_little_endian()
        || !matches!(file.kind(), ObjectKind::Executable | ObjectKind::Dynamic)
    {
        return Err(Error::UnsupportedImage);
    }
    Ok(file)
}

fn executable_file_offset(segment: &LoadSegment, address: u64) -> Option<u64> {
    let memory_end = segment.address.checked_add(segment.memory_size)?;
    let segment_end = segment.address.checked_add(segment.file_size)?;
    if address < segment.address || address >= memory_end || address >= segment_end {
        return None;
    }
    segment.file_offset.checked_add(address - segment.address)
}

fn find_symbol_for_pc(symbols: &[Symbol], address: u64) -> Option<&Symbol> {
    let mut position = symbols.partition_point(|symbol| symbol.address <= address);
    while position > 0 {
        position -= 1;
        let symbol = &symbols[position];
        if symbol.size != 0
            && symbol
                .address
                .checked_add(symbol.size)
                .is_some_and(|end| address < end)
        {
            return Some(symbol);
        }
        if symbol.size == 0 && address == symbol.address {
            return Some(symbol);
        }
    }
    None
}

fn symbol_matches(symbol: &Symbol, query: &[u8]) -> bool {
    symbol.raw_name == query || symbol.display_name == query
}

#[derive(Default)]
struct DisplayName {
    bytes: Vec<u8>,
    error: Option<Error>,
}

impl fmt::Write for DisplayName {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        if text.len() > MAX_SYMBOL_NAME_BYTES - self.bytes.len() {
            self.error = Some(Error::LimitExceeded);
            return Err(fmt::Error);
        }
        if self.bytes.try_reserve(text.len()).is_err() {
            self.error = Some(Error::OutOfMemory);
            return Err(fmt::Error);
        }
        self.bytes.extend_from_slice(text.as_bytes());
        Ok(())
    }
}

fn demangle(raw: &[u8]) -> Result<Vec<u8>, Error> {
    let Some(name) = core::str::from_utf8(raw).ok() else {
        return copy_bytes(raw);
    };
    if let Ok(symbol) = rustc_demangle::try_demangle(name) {
        let mut rendered = DisplayName::default();
        if write!(rendered, "{symbol:#}").is_ok() && rendered.bytes != raw {
            return Ok(rendered.bytes);
        }
        if rendered.error == Some(Error::OutOfMemory) {
            return Err(Error::OutOfMemory);
        }
    }
    if raw.starts_with(b"_Z") {
        let options = cpp_demangle::ParseOptions::default().recursion_limit(128);
        if let Ok(symbol) = cpp_demangle::Symbol::new_with_options(raw, &options) {
            let mut rendered = DisplayName::default();
            if symbol
                .structured_demangle(&mut rendered, &Default::default())
                .is_ok()
            {
                return Ok(rendered.bytes);
            }
            if rendered.error == Some(Error::OutOfMemory) {
                return Err(Error::OutOfMemory);
            }
        }
    }
    copy_bytes(raw)
}

fn copy_bytes(bytes: &[u8]) -> Result<Vec<u8>, Error> {
    let mut output = Vec::new();
    output
        .try_reserve_exact(bytes.len())
        .map_err(|_| Error::OutOfMemory)?;
    output.extend_from_slice(bytes);
    Ok(output)
}

fn valid_info_output(output: *mut SymbolInfo) -> bool {
    !output.is_null() && output.is_aligned()
}

fn write_symbol_output(
    symbol: &Symbol,
    pc: u64,
    output: *mut SymbolInfo,
    raw_name: *mut u8,
    raw_capacity: usize,
    display_name: *mut u8,
    display_capacity: usize,
) -> Outcome {
    if !valid_info_output(output) {
        return Outcome::new(Error::InvalidArgument);
    }
    let output_struct_size = unsafe { (*output).struct_size };
    if output_struct_size < size_of::<SymbolInfo>() as u32 {
        return Outcome::new(Error::InvalidArgument);
    }
    if raw_capacity < symbol.raw_name.len()
        || display_capacity < symbol.display_name.len()
        || (raw_capacity != 0 && raw_name.is_null())
        || (display_capacity != 0 && display_name.is_null())
    {
        return Outcome::names(
            Error::BufferTooSmall,
            symbol.raw_name.len(),
            symbol.display_name.len(),
        );
    }
    if !symbol.raw_name.is_empty() {
        unsafe {
            ptr::copy_nonoverlapping(symbol.raw_name.as_ptr(), raw_name, symbol.raw_name.len())
        };
    }
    if !symbol.display_name.is_empty() {
        unsafe {
            ptr::copy_nonoverlapping(
                symbol.display_name.as_ptr(),
                display_name,
                symbol.display_name.len(),
            )
        };
    }
    unsafe {
        output.write(SymbolInfo {
            struct_size: output_struct_size,
            flags: u32::from(symbol.size != 0),
            elf_address: symbol.address,
            file_offset: symbol.file_offset,
            symbol_size: symbol.size,
            function_offset: pc.saturating_sub(symbol.address),
        })
    };
    Outcome::names(Error::Ok, symbol.raw_name.len(), symbol.display_name.len())
}

unsafe fn input_bytes<'a>(
    pointer: *const u8,
    length: u64,
    maximum: usize,
    allow_empty_null: bool,
) -> Result<&'a [u8], Error> {
    let length = usize::try_from(length).map_err(|_| Error::LimitExceeded)?;
    if length > maximum {
        return Err(Error::LimitExceeded);
    }
    if length == 0 {
        if pointer.is_null() && allow_empty_null {
            return Ok(&[]);
        }
        return if pointer.is_null() {
            Err(Error::InvalidArgument)
        } else {
            Ok(&[])
        };
    }
    if pointer.is_null() {
        return Err(Error::InvalidArgument);
    }
    Ok(unsafe { core::slice::from_raw_parts(pointer, length) })
}

fn make_handle(slot: usize, generation: u32) -> u64 {
    (u64::from(generation) << 32) | ((slot as u64) + 1)
}

fn handle_parts(handle: u64) -> Option<(usize, u32)> {
    let low = handle as u32;
    let generation = (handle >> 32) as u32;
    if low == 0 || generation == 0 {
        return None;
    }
    Some(((low - 1) as usize, generation))
}

fn get_slot_mut(indexes: &mut [Slot], handle: u64) -> Option<&mut Slot> {
    let (slot, generation) = handle_parts(handle)?;
    let slot = indexes.get_mut(slot)?;
    if slot.generation != generation || slot.index.is_none() || slot.retired {
        return None;
    }
    Some(slot)
}

fn get_index_mut(indexes: &mut [Slot], handle: u64) -> Option<&mut Index> {
    get_slot_mut(indexes, handle)?.index.as_mut()
}

const _: () = {
    assert!(size_of::<Outcome>() == 24);
    assert!(size_of::<SymbolInfo>() == 40);
    assert!(size_of::<OpenRequest>() == 56);
    assert!(size_of::<Mapping>() == 56);
    assert!(size_of::<ApiV1>() == 56);
    assert!(align_of::<ApiV1>() == 8);
};

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[unsafe(no_mangle)]
    #[inline(never)]
    extern "C" fn naos_symbols_test_fixture() -> u64 {
        0x4e41_4f53
    }

    fn self_image() -> (Vec<u8>, Vec<u8>) {
        let path = std::env::current_exe().expect("current test executable");
        let bytes = fs::read(path).expect("read test executable");
        let file = object::File::parse(&*bytes).expect("parse test executable");
        let build_id = file
            .build_id()
            .expect("read test build id")
            .expect("test executable has build id")
            .to_vec();
        (bytes, build_id)
    }

    fn open_self() -> (u64, Vec<u8>) {
        let (image, build_id) = self_image();
        let request = OpenRequest {
            struct_size: size_of::<OpenRequest>() as u32,
            flags: 0,
            image: image.as_ptr(),
            image_len: image.len() as u64,
            debug_image: ptr::null(),
            debug_image_len: 0,
            expected_build_id: build_id.as_ptr(),
            expected_build_id_len: build_id.len() as u32,
            reserved: 0,
        };
        let mut index = 0;
        let result = unsafe { naos_symbols_open_v1(&request, &mut index) };
        assert_eq!(result.error, Error::Ok as u32);
        (index, build_id)
    }

    #[test]
    fn open_requires_matching_build_id() {
        let (mut image, mut build_id) = self_image();
        build_id[0] ^= 0xff;
        let request = OpenRequest {
            struct_size: size_of::<OpenRequest>() as u32,
            flags: 0,
            image: image.as_mut_ptr(),
            image_len: image.len() as u64,
            debug_image: ptr::null(),
            debug_image_len: 0,
            expected_build_id: build_id.as_ptr(),
            expected_build_id_len: build_id.len() as u32,
            reserved: 0,
        };
        let mut index = 0;
        let result = unsafe { naos_symbols_open_v1(&request, &mut index) };
        assert_eq!(result.error, Error::IdentityMismatch as u32);
        assert_eq!(index, 0);
    }

    #[test]
    fn candidate_lookup_reports_required_buffer_sizes_and_rejects_old_handle() {
        assert_eq!(naos_symbols_test_fixture(), 0x4e41_4f53);
        let (index, _) = open_self();
        let name = b"naos_symbols_test_fixture";
        let mut count = 0;
        let result =
            unsafe { naos_symbols_function_count_v1(index, name.as_ptr(), name.len(), &mut count) };
        assert_eq!(result.error, Error::Ok as u32);
        assert_eq!(count, 1);

        let mut info = SymbolInfo {
            struct_size: size_of::<SymbolInfo>() as u32,
            ..SymbolInfo::default()
        };
        let result = unsafe {
            naos_symbols_function_candidate_v1(
                index,
                name.as_ptr(),
                name.len(),
                0,
                &mut info,
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                0,
            )
        };
        assert_eq!(result.error, Error::BufferTooSmall as u32);
        assert_eq!(result.required_raw_name, name.len() as u64);
        assert_eq!(result.required_display_name, name.len() as u64);

        let mut raw = vec![0; result.required_raw_name as usize];
        let mut display = vec![0; result.required_display_name as usize];
        let result = unsafe {
            naos_symbols_function_candidate_v1(
                index,
                name.as_ptr(),
                name.len(),
                0,
                &mut info,
                raw.as_mut_ptr(),
                raw.len(),
                display.as_mut_ptr(),
                display.len(),
            )
        };
        assert_eq!(result.error, Error::Ok as u32);
        assert_eq!(raw, name);
        assert_eq!(display, name);
        assert_eq!(info.elf_address != 0, true);

        assert_eq!(naos_symbols_close_v1(index).error, Error::Ok as u32);
        assert_eq!(
            naos_symbols_close_v1(index).error,
            Error::InvalidHandle as u32
        );
        let result =
            unsafe { naos_symbols_function_count_v1(index, name.as_ptr(), name.len(), &mut count) };
        assert_eq!(result.error, Error::InvalidHandle as u32);
    }

    #[test]
    fn pc_lookup_checks_mapping_identity_and_file_backed_text() {
        assert_eq!(naos_symbols_test_fixture(), 0x4e41_4f53);
        let (index, build_id) = open_self();
        let name = b"naos_symbols_test_fixture";
        let mut info = SymbolInfo {
            struct_size: size_of::<SymbolInfo>() as u32,
            ..SymbolInfo::default()
        };
        let mut raw = vec![0; name.len()];
        let mut display = vec![0; name.len()];
        let result = unsafe {
            naos_symbols_function_candidate_v1(
                index,
                name.as_ptr(),
                name.len(),
                0,
                &mut info,
                raw.as_mut_ptr(),
                raw.len(),
                display.as_mut_ptr(),
                display.len(),
            )
        };
        assert_eq!(result.error, Error::Ok as u32);

        let mapping = Mapping {
            struct_size: size_of::<Mapping>() as u32,
            flags: 0,
            runtime_start: info.elf_address,
            runtime_end: info.elf_address + info.symbol_size.max(1),
            file_offset: info.file_offset,
            load_bias: 0,
            image_build_id: build_id.as_ptr(),
            image_build_id_len: build_id.len() as u32,
            reserved: 0,
        };
        let result = unsafe {
            naos_symbols_lookup_pc_v1(
                index,
                &mapping,
                info.elf_address,
                &mut info,
                raw.as_mut_ptr(),
                raw.len(),
                display.as_mut_ptr(),
                display.len(),
            )
        };
        assert_eq!(result.error, Error::Ok as u32);
        assert_eq!(info.function_offset, 0);

        let mut invalid_mapping = mapping;
        invalid_mapping.image_build_id_len = 0;
        let result = unsafe {
            naos_symbols_lookup_pc_v1(
                index,
                &invalid_mapping,
                info.elf_address,
                &mut info,
                raw.as_mut_ptr(),
                raw.len(),
                display.as_mut_ptr(),
                display.len(),
            )
        };
        assert_eq!(result.error, Error::InvalidArgument as u32);
        assert_eq!(naos_symbols_close_v1(index).error, Error::Ok as u32);
    }
}
