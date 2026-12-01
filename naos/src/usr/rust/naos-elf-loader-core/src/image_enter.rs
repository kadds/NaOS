//! x86-64 System V initial-image control transfer for NaOS.

use crate::LoadedImage;

/// Transfer to a loaded image with its caller-built initial stack.
///
/// This is the final low-level handoff primitive, not a process loader: callers
/// must load and link the image, map/build its initial stack, construct target
/// auxv values, and set up any required TLS/TP state first.
///
/// The image and stack owners are intentionally forgotten before the jump so
/// RAII cleanup cannot unmap memory that the entered image is using. The NaOS
/// process owns those mappings until process teardown reclaims its address
/// space.
///
/// # Safety
///
/// `image.entry` must identify an executable x86-64 System V entry point and
/// `initial_rsp` must identify a writable, mapped initial stack whose address
/// is 16-byte aligned and whose contents satisfy the target's startup ABI. The
/// caller must install the target's thread pointer when its TLS contract needs
/// one. This function never returns and cannot report a failed handoff.
#[cfg(all(target_arch = "x86_64", target_os = "naos"))]
pub unsafe fn enter_loaded_sysv_image<R, S>(
    image: LoadedImage<R>,
    stack_owner: S,
    initial_rsp: u64,
) -> ! {
    let entry = image.entry;
    core::mem::forget((image, stack_owner));

    // SAFETY: upheld by the caller's image, stack, and ABI preconditions above.
    unsafe {
        core::arch::asm!(
            "mov rsp, {stack_pointer}",
            "jmp {entry}",
            stack_pointer = in(reg) initial_rsp,
            entry = in(reg) entry,
            options(noreturn),
        )
    }
}
