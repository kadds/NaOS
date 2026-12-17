use crate::prelude::*;

pub type size_t = usize;
pub type ssize_t = isize;
pub type intptr_t = isize;
pub type uintptr_t = usize;
pub type off_t = i64;

pub const PROT_NONE: c_int = 0;
pub const PROT_READ: c_int = 1 << 0;
pub const PROT_WRITE: c_int = 1 << 1;
pub const PROT_EXEC: c_int = 1 << 2;

pub const MAP_SHARED: c_int = 1 << 0;
pub const MAP_PRIVATE: c_int = 1 << 1;
pub const MAP_ANONYMOUS: c_int = 1 << 5;
pub const MAP_JIT: c_int = 1 << 11;
pub const MAP_FAILED: *mut c_void = !0usize as *mut c_void;

unsafe extern "C" {
    pub fn mmap(
        addr: *mut c_void,
        len: size_t,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: off_t,
    ) -> *mut c_void;
    pub fn mprotect(addr: *mut c_void, len: size_t, prot: c_int) -> c_int;
    pub fn munmap(addr: *mut c_void, len: size_t) -> c_int;
    pub fn __errno_location() -> *mut c_int;
    pub fn naos_jit_last_status() -> u32;
}
