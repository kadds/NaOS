use core::convert::Infallible;

use naos_idl::OwnedHandle;
use naos_memory::{MemoryError, MemoryObject};
use naos_runtime::discover_static_tls_with_bias;
use naos_sys as sys;
use naos_sys::process_start::{PROCESS_START_FLAG_EARLY_SERVICE, ProcessStart, ProcessStartV1};

use crate::{ELF_PAGE_SIZE, MAX_IMAGE_BYTES, ProcessStartAuxv, prepare_image};

/// First Rust entry once the static PIE has relocated itself. Nothing before
/// the TLS setup here may allocate or touch compiler TLS.
#[unsafe(no_mangle)]
unsafe extern "C" fn __naos_loader_process_start(
    record: *const ProcessStartV1,
    load_bias: usize,
) -> ! {
    let Ok(start) = (unsafe { ProcessStart::from_ptr(record) }) else {
        startup_failure(b"ld-naos: invalid ProcessStart record\n\0");
    };
    let Some(object) = target_object(start.header().target_image) else {
        startup_failure(b"ld-naos: invalid target image view\0");
    };
    let Ok((memsz, align)) = target_layout(&object) else {
        startup_failure(b"ld-naos: invalid target layout\0");
    };
    let Ok(tp) = naos_runtime::install_initial_tcb(memsz, align) else {
        startup_failure(b"ld-naos: cannot install initial TCB\0");
    };
    if unsafe { initialize_loader_tls(load_bias, tp) }.is_none() {
        startup_failure(b"ld-naos: cannot initialize loader TLS\0");
    }
    // Keep interpreter diagnostics on `_s_log` instead of duplicating or
    // writing to the target's stdout stream (which may be a pipe or file).
    if !crate::logging::init_with_stdout(sys::HANDLE_INVALID) {
        unsafe { sys::_s_exit(1) };
    }
    match enter_process_image(&start, record, load_bias, object) {
        Err(error) => log::error!("{error}"),
        Ok(never) => match never {},
    }
    unsafe { sys::_s_exit(1) }
}

unsafe fn initialize_loader_tls(load_bias: usize, owner: usize) -> Option<()> {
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
    (unsafe {
        __naos_loader_tls_bootstrap(
            owner,
            template.image(),
            template.file_size(),
            template.memory_size(),
            template.alignment(),
        )
    } == 0)
        .then_some(())
}

#[unsafe(no_mangle)]
unsafe extern "C" fn __naos_loader_tls_bootstrap(
    owner: usize,
    image: *const u8,
    file_size: usize,
    memory_size: usize,
    alignment: usize,
) -> i32 {
    match crate::runtime::tls::bootstrap_loader_tls(
        owner,
        image as usize,
        file_size,
        memory_size,
        alignment,
    ) {
        Ok(()) => 0,
        Err(_) => -1,
    }
}

fn startup_failure(message: &'static [u8]) -> ! {
    unsafe { sys::_s_log(message.as_ptr()) };
    crate::logging::write_raw(message);
    unsafe {
        sys::_s_exit(1);
    }
}

fn enter_process_image(
    start: &ProcessStart<'_>,
    record: *const ProcessStartV1,
    load_bias: usize,
    object: MemoryObject,
) -> Result<Infallible, String> {
    let header = start.header();
    if header.loader_generation == 0 {
        return Err("missing ProcessStart loader generation".into());
    }
    let root = header.root_directory;
    let cwd = header.current_directory;
    match (root != sys::HANDLE_INVALID, cwd != sys::HANDLE_INVALID) {
        (true, true) => {
            // ProcessStart is the loader's bootstrap contract. The loader's
            // custom entry intentionally bypasses naos-runtime's Rust main
            // startup, so consume these handles directly from the record.
            std::os::naos::init_fs(root, cwd)
                .map_err(|error| format!("cannot initialize filesystem namespace: {error}"))?;
            crate::runtime::install_boot_path_resolver(crate::snapshot_startup_library)
                .map_err(|error| format!("cannot install startup library resolver: {error:?}"))?;
        }
        (false, false) if header.flags & PROCESS_START_FLAG_EARLY_SERVICE != 0 => {
            // Early services such as vfsd start before a filesystem exists.
            // They have no filesystem namespace and must not try to resolve
            // startup libraries through one.
        }
        _ => return Err("ProcessStart has an invalid filesystem namespace".into()),
    }
    crate::set_startup_service_directory(header.service_directory);
    let prepared = {
        let image_bytes = object
            .map_immutable()
            .map_err(|error| format!("cannot map immutable target image: {error:?}"))?;
        let argv = start.argv().map(|arg| arg.to_bytes()).collect::<Vec<_>>();
        let envp = start.env().map(|var| var.to_bytes()).collect::<Vec<_>>();
        let result = prepare_image(
            image_bytes.as_slice(),
            &argv,
            &envp,
            Some(ProcessStartAuxv {
                address: record as u64,
                loader_base: load_bias as u64,
                generation: header.loader_generation,
            }),
            Some(object),
        );
        crate::set_startup_service_directory(sys::HANDLE_INVALID);
        result?
    };
    // `prepare_image` transfers the ProcessStart capability to the ELF
    // mapper, which installs VMAs that retain their own object references.
    let thread_pointer = prepared
        .thread_pointer
        .ok_or("target process has no registered main thread")?;
    let frame = sys::ImageEnterFrame {
        struct_size: core::mem::size_of::<sys::ImageEnterFrame>() as u32,
        flags: 0,
        loader_generation: header.loader_generation,
        entry: prepared.loaded.entry,
        stack_pointer: prepared.initial_rsp,
        stack_base: prepared.stack.as_ptr() as u64,
        stack_size: prepared.stack_size,
        thread_pointer: thread_pointer as u64,
    };
    let status = unsafe { sys::_na_image_enter(&frame) };
    Err(format!("image_enter returned status {status}"))
}

fn target_object(handle: sys::Handle) -> Option<MemoryObject> {
    if handle == sys::HANDLE_INVALID {
        return None;
    }
    // ProcessStart transfers this dedicated handle into the loader.
    let object = MemoryObject::from_owned(unsafe { OwnedHandle::from_raw(handle) });
    object
        .size()
        .filter(|&bytes| bytes != 0 && bytes <= MAX_IMAGE_BYTES as u64)?;
    Some(object)
}

fn target_layout(object: &MemoryObject) -> Result<(usize, usize), MemoryError> {
    use MemoryError::InvalidArgument;

    const HEADER_BYTES: u64 = 64;
    const PROGRAM_BYTES: u64 = 56;
    const PAGE_MASK: u64 = ELF_PAGE_SIZE - 1;
    const FLAGS: u32 = sys::MEMORY_MAP_READ | sys::MEMORY_MAP_SHARED | sys::MEMORY_MAP_IMMUTABLE;
    let Some(size) = object.size() else {
        return Err(InvalidArgument);
    };
    if size < HEADER_BYTES {
        return Err(InvalidArgument);
    }
    let header = match object.map(0, size.min(ELF_PAGE_SIZE) as usize, FLAGS) {
        Ok(header) => header,
        Err(_) => return Err(InvalidArgument),
    };
    let bytes = header.as_slice();
    if &bytes[..7] != b"\x7fELF\x02\x01\x01" {
        return Err(InvalidArgument);
    }
    if bytes[16..18] != [3, 0] || bytes[54..56] != [PROGRAM_BYTES as u8, 0] {
        return Err(InvalidArgument);
    }
    let offset = u64::from_le_bytes(bytes[32..40].try_into().unwrap());
    let count = u16::from_le_bytes([bytes[56], bytes[57]]) as u64;
    let length = count * PROGRAM_BYTES;
    let end = offset.checked_add(length).ok_or(InvalidArgument)?;
    if count == 0 || count > 128 || offset < HEADER_BYTES || end > size {
        return Err(InvalidArgument);
    }
    drop(header);

    let page_start = offset & !PAGE_MASK;
    let page_end = ((end + PAGE_MASK) & !PAGE_MASK).min(size);
    let table = match object.map(page_start, (page_end - page_start) as usize, FLAGS) {
        Ok(table) => table,
        Err(_) => return Err(InvalidArgument),
    };
    let start = (offset - page_start) as usize;
    let mut tls = None;
    for entry in
        table.as_slice()[start..start + length as usize].chunks_exact(PROGRAM_BYTES as usize)
    {
        if entry[0..4] == [7, 0, 0, 0] {
            let size = usize::from_le_bytes(entry[40..48].try_into().unwrap());
            let align = usize::from_le_bytes(entry[48..56].try_into().unwrap());
            if tls.replace((size, align)).is_some() {
                return Err(InvalidArgument);
            }
        }
    }
    drop(table);
    let (memsz, align) = tls.unwrap_or((0, 1));
    Ok((memsz, align))
}
