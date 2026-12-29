use std::convert::Infallible;

// WASM does not support synchronization primitives
pub fn munlock(_ptr: *const u8, _len: usize) -> Result<(), Infallible> {
    // No-op
    Ok(())
}

pub fn mlock(_ptr: *const u8, _len: usize) -> Result<(), Infallible> {
    Ok(())
}

pub fn memset(ptr: *mut u8, value: i32, size: usize) {
    let byte_value = value as u8;
    for i in 0..size {
        unsafe {
            std::ptr::write_volatile(ptr.add(i), byte_value);
        }
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}
