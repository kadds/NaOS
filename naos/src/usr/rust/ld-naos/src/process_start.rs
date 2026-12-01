use core::convert::Infallible;

use naos_elf_loader_core::SealedImageSource;
use naos_idl::OwnedHandle;
use servicekit::memory::MemoryObject;
use servicekit::naos_runtime::{discover_static_tls_with_bias, initialize_main_tls};
use servicekit::sys::{
    self,
    process_start::{ProcessStart, ProcessStartV1},
};

use crate::{ELF_PAGE_SIZE, MAX_IMAGE_BYTES, ProcessStartAuxv, prepare_image};

/// First Rust entry once the static PIE has relocated itself. Nothing before
/// the TLS setup here may allocate or touch compiler TLS.
#[unsafe(no_mangle)]
unsafe extern "C" fn __naos_loader_process_start(
    record: *const ProcessStartV1,
    load_bias: usize,
) -> ! {
    if unsafe { initialize_loader_tls(load_bias) }.is_none() {
        startup_failure(b"ld-naos: cannot initialize loader TLS\n\0");
    }
    let Ok(start) = (unsafe { ProcessStart::from_ptr(record) }) else {
        startup_failure(b"ld-naos: invalid ProcessStart record\n\0");
    };
    if start.header().stdout_stream == sys::HANDLE_INVALID {
        startup_failure(b"ld-naos: missing ProcessStart stdout stream\n\0");
    }
    servicekit::tidy_log::init("ld-naos", start.header().stdout_stream);
    match enter_process_image(&start, record, load_bias) {
        Err(error) => log::error!("{error}"),
        Ok(never) => match never {},
    }
    unsafe { sys::_s_exit(1) }
}

unsafe fn initialize_loader_tls(load_bias: usize) -> Option<()> {
    const ELF_HEADER_BYTES: usize = 64;
    const ELF_PROGRAM_HEADER_BYTES: usize = 56;
    if load_bias == 0 {
        return None;
    }
    // The trusted loader linker script maps the ELF header and table in
    // its first page at link-time address zero.
    let header = unsafe { core::slice::from_raw_parts(load_bias as *const u8, ELF_HEADER_BYTES) };
    if &header[..4] != b"\x7fELF" || header[4] != 2 || header[5] != 1 {
        return None;
    }
    let phoff = usize::try_from(u64::from_le_bytes(header[32..40].try_into().ok()?)).ok()?;
    let phentsize = u16::from_le_bytes(header[54..56].try_into().ok()?) as usize;
    let phnum = u16::from_le_bytes(header[56..58].try_into().ok()?) as usize;
    if phentsize != ELF_PROGRAM_HEADER_BYTES
        || phoff < ELF_HEADER_BYTES
        || phnum == 0
        || phoff.checked_add(phnum.checked_mul(phentsize)?)? > ELF_PAGE_SIZE as usize
    {
        return None;
    }
    let phdr = load_bias.checked_add(phoff)?;
    let template =
        unsafe { discover_static_tls_with_bias(phdr, phentsize, phnum, load_bias) }.ok()??;
    initialize_main_tls(Some(template)).ok()
}

fn startup_failure(message: &'static [u8]) -> ! {
    // Early ABI/TLS failures happen before an installed stdout backend.
    unsafe {
        sys::_s_log(message.as_ptr());
        sys::_s_exit(1);
    }
}

fn enter_process_image(
    start: &ProcessStart<'_>,
    record: *const ProcessStartV1,
    load_bias: usize,
) -> Result<Infallible, String> {
    let header = start.header();
    if header.loader_generation == 0 {
        return Err("missing ProcessStart loader generation".into());
    }
    let prepared = {
        let source = map_target_image(header.target_image)?;
        let argv = start.argv().map(|arg| arg.to_bytes()).collect::<Vec<_>>();
        let envp = start.env().map(|var| var.to_bytes()).collect::<Vec<_>>();
        prepare_image(
            source.bytes(),
            &argv,
            &envp,
            Some(ProcessStartAuxv {
                address: record as u64,
                loader_base: load_bias as u64,
            }),
            Some(&source),
        )?
    };
    let frame = sys::ImageEnterFrame {
        struct_size: core::mem::size_of::<sys::ImageEnterFrame>() as u32,
        flags: 0,
        loader_generation: header.loader_generation,
        entry: prepared.loaded.entry,
        stack_pointer: prepared.initial_rsp,
        stack_base: prepared.stack.as_ptr() as u64,
        stack_size: prepared.stack_size,
        // prepare_image rejects PT_TLS in its supported target profile.
        thread_pointer: 0,
    };
    // Both the reservation and stack mapping must remain live through the
    // syscall. A returned status means no handoff and their Drop impls run.
    let status = unsafe { sys::_na_image_enter(&frame) };
    Err(format!("image_enter returned status {status}"))
}

fn map_target_image(handle: sys::Handle) -> Result<SealedImageSource, String> {
    if handle == sys::HANDLE_INVALID {
        return Err("missing ProcessStart target image capability".into());
    }
    // ProcessStart transfers this dedicated handle into the loader. The
    // remaining snapshot handles are borrowed by the target at startup.
    let object = MemoryObject::from_owned(unsafe { OwnedHandle::from_raw(handle) });
    object
        .size()
        .and_then(|bytes| usize::try_from(bytes).ok())
        .filter(|bytes| *bytes != 0 && *bytes <= MAX_IMAGE_BYTES)
        .ok_or("missing or invalid target image view length")?;
    SealedImageSource::new(object)
        .map_err(|error| format!("cannot map immutable target image: {error:?}"))
}
