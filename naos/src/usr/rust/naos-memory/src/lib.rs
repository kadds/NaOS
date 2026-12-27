#![no_std]
#![allow(unexpected_cfgs)]

extern crate alloc;

pub use naos_idl::OwnedHandle;
pub use naos_sys as sys;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MemoryError {
    InvalidArgument,
    AccessDenied,
    WouldBlock,
    Io,
    Unsupported,
}

pub const MEMORY_PAGE_SIZE: usize = 4096;

pub fn page_aligned_size(bytes: usize) -> Result<usize, MemoryError> {
    let bytes = bytes.max(1);
    bytes
        .checked_add(MEMORY_PAGE_SIZE - 1)
        .map(|value| value & !(MEMORY_PAGE_SIZE - 1))
        .ok_or(MemoryError::InvalidArgument)
}

#[cfg(target_os = "naos")]
mod platform;

#[cfg(target_os = "naos")]
pub use platform::{
    ImageReservation, ImmutableOperation, MappedMemory, MemoryObject, MemoryView, SealOperation,
    map_anonymous, map_read, map_read_at, map_write, map_write_at, with_region_read,
    with_region_write,
};
