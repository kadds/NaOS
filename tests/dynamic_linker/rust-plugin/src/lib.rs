#![cfg(target_os = "naos")]
#![no_std]
#![feature(thread_local)]

use core::sync::atomic::{AtomicI32, Ordering};

static VALUE: AtomicI32 = AtomicI32::new(41);

#[used]
#[unsafe(link_section = ".init_array")]
static INIT: extern "C" fn() = initialize;

extern "C" fn initialize() {
    VALUE.fetch_add(1, Ordering::Relaxed);
}

#[unsafe(no_mangle)]
pub extern "C" fn plugin_value() -> i32 {
    VALUE.load(Ordering::Relaxed)
}

#[unsafe(no_mangle)]
pub extern "C" fn plugin_increment() -> i32 {
    VALUE.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
}

#[thread_local]
#[unsafe(no_mangle)]
pub static mut rust_tls: i32 = 11;

#[thread_local]
static mut ZEROED: u32 = 0;

#[unsafe(no_mangle)]
pub extern "C" fn rust_tls_exchange(value: i32) -> i32 {
    // Both stores refer to this thread's instance. Return the previous
    // initialized value plus the number of calls made on this thread.
    unsafe {
        let previous = rust_tls.wrapping_add(ZEROED as i32);
        rust_tls = value;
        ZEROED = ZEROED.wrapping_add(1);
        previous
    }
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    unsafe extern "C" {
        fn __naos_runtime_exit(status: i64) -> !;
    }
    unsafe { __naos_runtime_exit(1) }
}
