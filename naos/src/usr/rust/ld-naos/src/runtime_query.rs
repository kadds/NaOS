//! Read-only ELF program-header metadata kept by a published module.

use core::ffi::c_char;
use core::slice;

const PHDR_BYTES: usize = 56;
const PT_LOAD: u32 = 1;

#[derive(Clone, Copy)]
pub struct ImageInfo {
    pub load_bias: u64,
    tls_module: u64,
    headers: *const u8,
    count: usize,
    name: *const u8,
    name_len: usize,
}

impl ImageInfo {
    /// Headers and the NUL-terminated name remain mapped while the owning
    /// module is resident or held by a pin.
    pub fn new(load_bias: u64, headers: &[u8], name: &[u8]) -> Self {
        Self {
            load_bias,
            tls_module: 0,
            headers: headers.as_ptr(),
            count: headers.len() / PHDR_BYTES,
            name: name.as_ptr(),
            name_len: name.len(),
        }
    }

    pub fn with_tls_module(mut self, module: u64) -> Self {
        self.tls_module = module;
        self
    }

    pub fn tls_module(self) -> u64 {
        self.tls_module
    }

    pub fn base(self) -> u64 {
        unsafe { self.load_ranges() }
            .map(|(start, _)| start & !(crate::ELF_PAGE_SIZE - 1))
            .min()
            .unwrap_or(self.load_bias)
    }

    pub fn contains(self, address: u64) -> bool {
        unsafe { self.load_ranges() }.any(|(start, end)| start <= address && address < end)
    }

    pub fn phdr(
        self,
        adds: u64,
        subs: u64,
        tls_address: *mut core::ffi::c_void,
    ) -> naos_sys::loader::Phdr {
        naos_sys::loader::Phdr {
            struct_size: core::mem::size_of::<naos_sys::loader::Phdr>() as u32,
            phnum: self.count as u32,
            load_bias: self.load_bias as usize,
            name: self.name.cast::<c_char>(),
            phdr: self.headers.cast(),
            adds,
            subs,
            tls_module: self.tls_module,
            tls_address,
        }
    }

    /// The owner of the referenced bytes must remain resident or pinned.
    pub unsafe fn name(&self) -> &[u8] {
        unsafe { slice::from_raw_parts(self.name, self.name_len) }
    }

    unsafe fn load_ranges(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        let headers = unsafe { slice::from_raw_parts(self.headers, self.count * PHDR_BYTES) };
        headers.chunks_exact(PHDR_BYTES).filter_map(|header| {
            if u32::from_le_bytes(header[..4].try_into().unwrap()) != PT_LOAD {
                return None;
            }
            let start = self
                .load_bias
                .checked_add(u64::from_le_bytes(header[16..24].try_into().unwrap()))?;
            let length = u64::from_le_bytes(header[40..48].try_into().unwrap());
            Some((start, start.checked_add(length)?))
        })
    }
}

/// Borrow ELF program-header bytes from a validated file or the loader's first
/// mapped page. This also provides .so program headers for stripped inputs.
pub fn program_headers(file: &[u8]) -> Option<&[u8]> {
    let prefix = file.get(..64)?;
    let offset = u64::from_le_bytes(prefix[32..40].try_into().unwrap()) as usize;
    let entry_size = u16::from_le_bytes(prefix[54..56].try_into().unwrap()) as usize;
    let count = u16::from_le_bytes(prefix[56..58].try_into().unwrap()) as usize;
    if entry_size != PHDR_BYTES || !(1..=128).contains(&count) || offset < 64 {
        return None;
    }
    file.get(offset..offset.checked_add(count * PHDR_BYTES)?)
}
