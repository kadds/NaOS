//! Process-local imports for freestanding DSOs. Only unresolved function
//! references reach this table, after the ordinary ELF scope is exhausted.

use super::{LoaderThreadGuard, STATE, current_thread_pointer, finalizers};
use core::ffi::c_void;
use core::ptr;
use naos_elf_loader_core::SyntheticSymbol;
use naos_runtime as runtime;
use std::vec::Vec;

unsafe extern "C" {
    fn memcpy(dst: *mut u8, src: *const u8, n: usize) -> *mut u8;
    fn memmove(dst: *mut u8, src: *const u8, n: usize) -> *mut u8;
    fn memset(dst: *mut u8, byte: i32, n: usize) -> *mut u8;
    fn memcmp(a: *const u8, b: *const u8, n: usize) -> i32;
}

/// `elf_loader` relocations resolve process imports through a synthetic
/// module so symbol lookup and relocation stay inside `elf_loader`.
pub(crate) fn synthetic_symbols() -> Result<Vec<SyntheticSymbol>, ()> {
    let entries: &[(&core::ffi::CStr, *const ())] = &[
        #[cfg(feature = "smoke-faults")]
        (
            c"__naos_smoke_loader_fault",
            super::faults::arm as *const (),
        ),
        (c"__cxa_atexit", finalizers::cxa_atexit as *const ()),
        (c"__cxa_finalize", finalizers::cxa_finalize as *const ()),
        (c"atexit", finalizers::atexit as *const ()),
        (c"__cxa_thread_atexit", register_thread_exit as *const ()),
        (
            c"__cxa_thread_atexit_impl",
            register_thread_exit as *const (),
        ),
        (c"__naos_runtime_alloc", allocate as *const ()),
        (c"__naos_runtime_alloc_zeroed", allocate_zeroed as *const ()),
        (c"__naos_runtime_dealloc", deallocate as *const ()),
        (c"__naos_runtime_realloc", reallocate as *const ()),
        (c"__naos_runtime_exit", naos_sys::_s_exit as *const ()),
        (
            c"__naos_runtime_abort",
            runtime::__naos_runtime_abort as *const (),
        ),
        (
            c"__naos_runtime_current_pid",
            runtime::__naos_runtime_current_pid as *const (),
        ),
        (
            c"__naos_runtime_current_tid",
            runtime::__naos_runtime_current_tid as *const (),
        ),
        (
            c"__naos_runtime_clock",
            runtime::__naos_runtime_clock as *const (),
        ),
        (
            c"__naos_runtime_sleep",
            runtime::__naos_runtime_sleep as *const (),
        ),
        (
            c"__naos_runtime_yield",
            runtime::__naos_runtime_yield as *const (),
        ),
        (
            c"__naos_runtime_getrandom",
            runtime::__naos_runtime_getrandom as *const (),
        ),
        (
            c"__naos_runtime_arg_count",
            runtime::__naos_runtime_arg_count as *const (),
        ),
        (
            c"__naos_runtime_arg",
            runtime::__naos_runtime_arg as *const (),
        ),
        (
            c"__naos_runtime_env_count",
            runtime::__naos_runtime_env_count as *const (),
        ),
        (
            c"__naos_runtime_env",
            runtime::__naos_runtime_env as *const (),
        ),
        (c"_s_futex", naos_sys::_s_futex as *const ()),
        (c"memcpy", memcpy as *const ()),
        (c"memmove", memmove as *const ()),
        (c"memset", memset as *const ()),
        (c"memcmp", memcmp as *const ()),
    ];
    let mut symbols = Vec::new();
    symbols.try_reserve_exact(entries.len()).map_err(|_| ())?;
    symbols.extend(
        entries
            .iter()
            .map(|(name, address)| SyntheticSymbol::function(*name, *address)),
    );
    Ok(symbols)
}

unsafe extern "C" fn register_thread_exit(
    callback: Option<unsafe extern "C" fn(*mut c_void)>,
    object: *mut c_void,
    dso: *mut c_void,
) -> i32 {
    let Some(register) = STATE.with(|table| table.thread_exit_register) else {
        return -1;
    };
    unsafe { register(callback, object, dso) }
}

// The allocator uses local-exec TLS belonging to ld-naos. Never run it with
// a foreign TCB or share an unregistered thread's heap with the main thread.
fn enter_heap() -> Option<LoaderThreadGuard> {
    let tp = current_thread_pointer();
    STATE
        .with(|table| table.threads.contains_tp(tp))
        .then(LoaderThreadGuard::enter)?
        .ok()
}

unsafe extern "C" fn allocate(size: usize, align: usize) -> *mut u8 {
    let Some(_guard) = enter_heap() else {
        return ptr::null_mut();
    };
    unsafe { runtime::__naos_runtime_alloc(size, align) }
}

unsafe extern "C" fn allocate_zeroed(size: usize, align: usize) -> *mut u8 {
    let Some(_guard) = enter_heap() else {
        return ptr::null_mut();
    };
    unsafe { runtime::__naos_runtime_alloc_zeroed(size, align) }
}

unsafe extern "C" fn reallocate(p: *mut u8, old: usize, align: usize, size: usize) -> *mut u8 {
    let Some(_guard) = enter_heap() else {
        return ptr::null_mut();
    };
    unsafe { runtime::__naos_runtime_realloc(p, old, align, size) }
}

unsafe extern "C" fn deallocate(p: *mut u8, size: usize, align: usize) {
    let Some(_guard) = enter_heap() else { return };
    unsafe { runtime::__naos_runtime_dealloc(p, size, align) }
}
