#[cfg(any(test, target_os = "naos"))]
mod module_table;

#[cfg(target_os = "naos")]
mod logging;
#[cfg(target_os = "naos")]
mod process_start;
#[cfg(target_os = "naos")]
mod runtime;
#[cfg(target_os = "naos")]
mod runtime_image;
#[cfg(target_os = "naos")]
mod runtime_query;
#[cfg(any(test, target_os = "naos"))]
mod runtime_threads;

#[cfg(target_os = "naos")]
use naos_elf_loader_core::ELF_PAGE_SIZE;
#[cfg(target_os = "naos")]
use naos_memory::MappedMemory;

#[cfg(target_os = "naos")]
const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;

#[cfg(target_os = "naos")]
struct ProcessStartAuxv {
    address: u64,
    loader_base: u64,
    generation: u64,
}

#[cfg(target_os = "naos")]
struct PreparedImage {
    loaded: runtime_image::ProcessImage,
    stack: MappedMemory,
    stack_size: u64,
    initial_rsp: u64,
    thread_pointer: Option<usize>,
    _runtime_descriptor: Option<MappedMemory>,
}

#[cfg(target_os = "naos")]
fn loader_main() -> i32 {
    if !initialize_logging() {
        return 1;
    }
    match run_loader() {
        Ok(()) => 0,
        Err(message) => {
            log::error!("{message}");
            1
        }
    }
}

#[cfg(target_os = "naos")]
#[unsafe(no_mangle)]
extern "C" fn main() -> i32 {
    loader_main()
}

#[cfg(not(target_os = "naos"))]
fn main() {
    eprintln!("ld-naos is only available on NaOS");
}

#[cfg(target_os = "naos")]
fn initialize_logging() -> bool {
    logging::init()
}

#[cfg(target_os = "naos")]
fn run_loader() -> Result<(), String> {
    use naos_elf_loader_core::enter_sysv_image;
    use std::io::Read;

    let prepared = {
        let args = std::env::args().skip(1).collect::<Vec<_>>();
        let target_path = args
            .first()
            .ok_or("usage: ld-naos <ET_DYN-file> [arguments...]")?;
        let (service_directory, root, cwd) = naos_runtime::with_context(|_, bootstrap| {
            (
                bootstrap.service_directory().raw(),
                bootstrap.take_root_directory(),
                bootstrap.take_current_directory(),
            )
        })
        .ok_or("missing filesystem startup context")?;
        set_startup_service_directory(service_directory);
        std::os::naos::init_fs(root, cwd)
            .map_err(|error| format!("cannot initialize filesystem namespace: {error}"))?;
        runtime::install_boot_path_resolver(snapshot_startup_library)
            .map_err(|error| format!("cannot install startup library resolver: {error:?}"))?;
        let mut elf = Vec::new();
        std::fs::File::open(target_path)
            .map_err(|error| format!("cannot open target {target_path:?}: {error}"))?
            .take(MAX_IMAGE_BYTES as u64 + 1)
            .read_to_end(&mut elf)
            .map_err(|error| format!("cannot read target {target_path:?}: {error}"))?;
        let argv = args.iter().map(|arg| arg.as_bytes()).collect::<Vec<_>>();
        let result = prepare_image(&elf, &argv, &[], None, None);
        set_startup_service_directory(naos_sys::HANDLE_INVALID);
        result?
    };
    // The standalone loader deliberately enters the image in its own
    // process without the kernel's loader generation handoff.
    let entry = prepared.loaded.entry;
    unsafe { enter_sysv_image(prepared.loaded, entry, prepared.stack, prepared.initial_rsp) }
}

#[cfg(target_os = "naos")]
fn prepare_image(
    elf: &[u8],
    argv: &[&[u8]],
    envp: &[&[u8]],
    process_start: Option<ProcessStartAuxv>,
    backing: Option<naos_memory::MemoryObject>,
) -> Result<PreparedImage, String> {
    use naos_elf_loader_core::{AuxvEntry, build_sysv_initial_stack};
    use naos_memory::MemoryObject;
    use naos_sys as sys;

    const STACK_HEADROOM: usize = 4 * 1024 * 1024;

    if elf.len() > MAX_IMAGE_BYTES {
        return Err(format!("target file exceeds {MAX_IMAGE_BYTES} bytes"));
    }

    validate_startup_contract(elf)?;
    let process_start = process_start;
    let registered_thread = runtime::prepare_main_thread()
        .map_err(|error| format!("cannot register loader thread: {error:?}"))?;
    let loaded = runtime_image::load_process_image(elf, backing, true)?;
    if process_start.is_some() {
        let phdr = usize::try_from(loaded.phdr).map_err(|_| "target program headers overflow")?;
        let load_bias =
            usize::try_from(loaded.load_bias).map_err(|_| "target load bias overflow")?;
        let template = unsafe {
            naos_runtime::discover_static_tls_with_bias(phdr, 56, loaded.phnum, load_bias)
        }
        .map_err(|error| format!("target PT_TLS is invalid: {error:?}"))?;
        unsafe { naos_runtime::populate_initial_tls(template) }
            .map_err(|error| format!("cannot initialize target TLS: {error:?}"))?;
    }
    let phdr = loaded.phdr;
    let phnum = loaded.phnum;
    let runtime_descriptor = if let Some(start) = &process_start {
        Some(runtime::publish_main(
            loaded.load_bias,
            loaded.module_handle(),
            start.generation,
            start.loader_base,
            phdr as *const u8,
            phnum,
            argv.first().copied().unwrap_or_default(),
        )?)
    } else {
        None
    };

    let mut auxv = [
        AuxvEntry {
            tag: 3,
            value: phdr,
        }, // AT_PHDR
        AuxvEntry { tag: 4, value: 56 }, // AT_PHENT
        AuxvEntry {
            tag: 5,
            value: phnum as u64,
        }, // AT_PHNUM
        AuxvEntry {
            tag: 6,
            value: ELF_PAGE_SIZE,
        }, // AT_PAGESZ
        AuxvEntry {
            tag: 7,
            value: process_start.as_ref().map_or(0, |start| start.loader_base),
        }, // AT_BASE
        AuxvEntry {
            tag: 9,
            value: loaded.entry,
        }, // AT_ENTRY
        AuxvEntry { tag: 0, value: 0 },
        AuxvEntry { tag: 0, value: 0 },
        AuxvEntry { tag: 0, value: 0 },
        AuxvEntry { tag: 0, value: 0 },
        AuxvEntry { tag: 0, value: 0 },
    ];
    let pointer_count = argv
        .len()
        .checked_add(envp.len())
        .ok_or("initial stack pointer count overflows")?;
    let mut pointer_workspace = zeroed_vec(pointer_count, 0_u64)?;
    let payload_bytes = argv
        .iter()
        .chain(envp)
        .try_fold(0usize, |len, bytes| {
            len.checked_add(bytes.len())?.checked_add(1)
        })
        .ok_or("initial stack payload size overflows")?;
    let page_size = ELF_PAGE_SIZE as usize;
    // Keep working stack headroom below the argv, envp and auxv payload.
    let stack_size = pointer_count
        .checked_mul(core::mem::size_of::<u64>())
        .and_then(|bytes| bytes.checked_add(payload_bytes))
        // One page covers fixed stack entries, random bytes and alignment.
        .and_then(|bytes| bytes.checked_add(STACK_HEADROOM + 2 * page_size - 1))
        .map(|bytes| bytes & !(page_size - 1))
        .ok_or("initial stack size overflows")?;
    let stack_object = MemoryObject::new(stack_size)
        .map_err(|error| format!("cannot allocate initial stack: {error:?}"))?;
    let mut stack_mapping = stack_object
        .map_all(sys::MEMORY_MAP_READ | sys::MEMORY_MAP_WRITE)
        .map_err(|error| format!("cannot map initial stack: {error:?}"))?;
    let stack_base = stack_mapping.as_mut_ptr() as u64;
    let mut stack = stack_mapping.as_mut_slice();
    let mut auxv_len = 6;
    let has_process_start = process_start.is_some();
    if let Some(start) = process_start {
        let random_offset = stack_size - 16;
        let (stack_for_args, random) = stack.split_at_mut(random_offset);
        stack = stack_for_args;
        fill_auxv_random(random)?;
        auxv[auxv_len] = AuxvEntry {
            tag: 25, // AT_RANDOM
            value: stack_base
                .checked_add(random_offset as u64)
                .ok_or("AT_RANDOM address overflows")?,
        };
        auxv[auxv_len + 1] = AuxvEntry {
            tag: sys::AT_NAOS_PROCESS_START,
            value: start.address,
        };
        auxv[auxv_len + 2] = AuxvEntry {
            tag: sys::AT_NAOS_EXEC_GENERATION,
            value: start.generation,
        };
        auxv[auxv_len + 3] = AuxvEntry {
            tag: sys::AT_NAOS_EXEC_BASE,
            value: loaded.load_bias,
        };
        auxv_len += 4;
    }
    if let Some(descriptor) = &runtime_descriptor {
        auxv[auxv_len] = AuxvEntry {
            tag: sys::loader::AT_NAOS_RUNTIME as u64,
            value: descriptor.as_ptr() as u64,
        };
        auxv_len += 1;
    }
    let initial_rsp = build_sysv_initial_stack(
        stack,
        stack_base,
        argv,
        envp,
        &auxv[..auxv_len],
        &mut pointer_workspace,
    )
    .map_err(|error| format!("cannot build target initial stack: {error:?}"))?;

    log::info!(
        "loading target at {:#x}, entry {:#x}",
        loaded.load_bias,
        loaded.entry
    );
    // Register the process thread before the CRT installs callbacks with the
    // resident loader. The target CRT needs argc/argv/envp/auxv before its
    // initialization array runs, so publish the stack first.
    let thread_pointer = has_process_start.then_some(registered_thread);
    loaded.initialize(initial_rsp)?;

    // The VMA owns the backing after map_all. Close the cap even when the
    // upcoming handoff succeeds without unwinding the loader stack.
    drop(stack_object);
    Ok(PreparedImage {
        loaded,
        stack: stack_mapping,
        stack_size: stack_size as u64,
        initial_rsp,
        thread_pointer,
        _runtime_descriptor: runtime_descriptor,
    })
}

#[cfg(target_os = "naos")]
static STARTUP_SERVICE_DIRECTORY: core::sync::atomic::AtomicU64 =
    core::sync::atomic::AtomicU64::new(naos_sys::HANDLE_INVALID);

#[cfg(target_os = "naos")]
pub(crate) fn set_startup_service_directory(handle: naos_sys::Handle) {
    STARTUP_SERVICE_DIRECTORY.store(handle, core::sync::atomic::Ordering::Release);
}

#[cfg(target_os = "naos")]
fn resolve_boot_module(name: &str) -> Option<naos_idl::OwnedHandle> {
    use core::mem::ManuallyDrop;
    use naos_idl::{
        CallError, OwnedHandle, ProtocolClientEndpoint, ResourceTransferBuilder, service_directory,
    };

    const PREFIX: &str = "naos://service/boot/module/";
    const MAX_TOKEN_LEN: usize = 15;

    let directory_raw = STARTUP_SERVICE_DIRECTORY.load(core::sync::atomic::Ordering::Acquire);
    if directory_raw == naos_sys::HANDLE_INVALID {
        return None;
    }
    let stem = name.strip_suffix(".so").unwrap_or(name);
    if stem.is_empty() || stem.len() > MAX_TOKEN_LEN {
        return None;
    }
    let mut uri = String::new();
    uri.try_reserve_exact(PREFIX.len() + stem.len()).ok()?;
    uri.push_str(PREFIX);
    uri.push_str(stem);

    let directory = ManuallyDrop::new(unsafe { ProtocolClientEndpoint::from_raw(directory_raw) });
    let mut wire = [0u8; 256];
    let mut invocation = service_directory::submit_resolve(
        &directory,
        &service_directory::resolve_request { uri: &uri },
        ResourceTransferBuilder::new(),
        &mut wire,
        0,
    )
    .ok()?;
    loop {
        match service_directory::take_resolve(&mut invocation, &mut wire) {
            Ok((response, mut resources)) => return resources.take(response.service),
            Err(CallError::Status(naos_sys::STATUS_WOULD_BLOCK)) => {
                if unsafe { naos_sys::_s_yield() } < 0 {
                    return None;
                }
            }
            Err(_) => return None,
        }
    }
}

#[cfg(target_os = "naos")]
unsafe extern "C" fn snapshot_startup_library(
    name: *const u8,
    name_length: usize,
    output_handle: *mut naos_sys::Handle,
    output_identity: *mut naos_sys::loader::SourceIdentity,
) -> naos_sys::loader::Outcome {
    use naos_sys::loader::{Error, Outcome, SourceIdentity, Stage};
    use std::io::Read;

    const MAX_LIBRARY_BYTES: usize = 64 * 1024 * 1024;

    if name.is_null()
        || name_length == 0
        || name_length > naos_sys::loader::MAX_NAME
        || output_handle.is_null()
        || !output_handle.is_aligned()
        || output_identity.is_null()
        || !output_identity.is_aligned()
    {
        return Outcome::new(Error::InvalidArgument, Stage::Source);
    }
    let name = unsafe { core::slice::from_raw_parts(name, name_length) };
    if name.contains(&0) || name.contains(&b'/') {
        return Outcome::new(Error::InvalidArgument, Stage::Source);
    }
    let Ok(name) = core::str::from_utf8(name) else {
        return Outcome::new(Error::MissingDependency, Stage::Dependencies);
    };

    if let Some(handle) = resolve_boot_module(name) {
        let identity = SourceIdentity {
            kind: naos_sys::loader::SOURCE_SYSTEM_OBJECT,
            reserved: 0,
            device: 0,
            inode: 0,
            generation: 0,
        };
        unsafe {
            output_handle.write(handle.into_raw());
            output_identity.write(identity);
        }
        return Outcome::OK;
    }

    let mut directories = Vec::new();
    if let Ok(search) = std::env::var("LD_LIBRARY_PATH") {
        for directory in search.split(':').filter(|directory| !directory.is_empty()) {
            directories.push(directory.to_owned());
        }
    }
    directories.extend([
        "/bin/sys/lib".to_owned(),
        "/lib".to_owned(),
        "/usr/lib".to_owned(),
    ]);

    for directory in directories {
        let path = std::path::Path::new(&directory).join(name);
        let Ok(file) = std::fs::File::open(&path) else {
            continue;
        };
        let Ok(metadata) = file.metadata() else {
            continue;
        };
        let length = metadata.len();
        if length == 0 || length > MAX_LIBRARY_BYTES as u64 {
            return Outcome::new(Error::LimitExceeded, Stage::Source);
        }
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|time| time.as_secs().rotate_left(32) ^ u64::from(time.subsec_nanos()))
            .unwrap_or(0);
        let generation = (modified ^ length).max(1);
        let mut bytes = Vec::new();
        if bytes.try_reserve_exact(length as usize).is_err() {
            return Outcome::new(Error::OutOfMemory, Stage::Source);
        }
        if file
            .take(MAX_LIBRARY_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.len() != length as usize
        {
            continue;
        }
        let snapshot = match create_library_snapshot(&bytes) {
            Ok(snapshot) => snapshot,
            Err(error) => return error,
        };
        let identity = SourceIdentity {
            kind: naos_sys::loader::SOURCE_FILESYSTEM_FILE,
            reserved: 0,
            device: std::os::naos::fs::MetadataExt::dev(&metadata),
            inode: std::os::naos::fs::MetadataExt::ino(&metadata),
            generation,
        };
        unsafe {
            output_handle.write(snapshot.into_raw());
            output_identity.write(identity);
        }
        return Outcome::OK;
    }
    Outcome::new(Error::MissingDependency, Stage::Dependencies)
}

#[cfg(target_os = "naos")]
fn create_library_snapshot(
    bytes: &[u8],
) -> Result<naos_idl::OwnedHandle, naos_sys::loader::Outcome> {
    use naos_sys::loader::{Error, Outcome, Stage};

    let object = naos_memory::MemoryObject::new_library_image(bytes.len())
        .map_err(|_| Outcome::new(Error::OutOfMemory, Stage::Source))?;
    object
        .write_at(0, bytes)
        .map_err(|_| Outcome::new(Error::SystemError, Stage::Source))?;
    let mut operation = object
        .begin_into_immutable()
        .map_err(|_| Outcome::new(Error::SystemError, Stage::Source))?;
    loop {
        match operation.try_complete() {
            Ok(true) => {
                return operation
                    .finish_duplicateable()
                    .map_err(|_| Outcome::new(Error::SystemError, Stage::Source));
            }
            Ok(false) => {
                if unsafe { naos_sys::_s_yield() } < 0 {
                    return Err(Outcome::new(Error::SystemError, Stage::Source));
                }
            }
            Err(_) => return Err(Outcome::new(Error::SystemError, Stage::Source)),
        }
    }
}

#[cfg(target_os = "naos")]
fn fill_auxv_random(buffer: &mut [u8]) -> Result<(), String> {
    use naos_sys as sys;

    // Hardware entropy can be temporarily unavailable. Bound retries and
    // propagate any permanent failure instead of publishing fake randomness.
    const EAGAIN: i32 = -11;
    for _ in 0..4 {
        let status = unsafe { sys::_s_getrandom(buffer.as_mut_ptr(), buffer.len(), 0) };
        match status {
            0 => return Ok(()),
            EAGAIN => {}
            _ => return Err(format!("cannot fill AT_RANDOM: {status}")),
        }
    }
    Err("cannot fill AT_RANDOM: hardware entropy temporarily unavailable".into())
}

#[cfg(target_os = "naos")]
fn zeroed_vec<T: Clone>(length: usize, value: T) -> Result<Vec<T>, String> {
    let mut values = Vec::new();
    values
        .try_reserve_exact(length)
        .map_err(|error| format!("cannot allocate loader workspace: {error}"))?;
    values.resize(length, value);
    Ok(values)
}

#[cfg(target_os = "naos")]
fn validate_startup_contract(elf: &[u8]) -> Result<(), String> {
    use naos_elf_loader_core::scan_program_headers;

    const PT_INTERP: u32 = 3;
    const PT_DYNAMIC: u32 = 2;
    if elf.get(16..18) != Some(&[3, 0]) {
        return Err("user executable must be ET_DYN".into());
    }
    let headers = scan_program_headers(elf)
        .map_err(|error| format!("cannot scan target program headers: {error:?}"))?;
    let mut dynamic = None;
    let mut interp = None;
    for header in &headers.entries {
        if header.program_type == PT_DYNAMIC {
            if dynamic.replace(header).is_some() {
                return Err("target has multiple PT_DYNAMIC segments".into());
            }
        } else if header.program_type == PT_INTERP {
            if interp.replace(header).is_some() {
                return Err("target has multiple PT_INTERP segments".into());
            }
        }
    }
    let interp = interp.ok_or("target is missing PT_INTERP")?;
    let interp_end = interp
        .file_offset
        .checked_add(interp.file_size)
        .filter(|end| *end <= elf.len())
        .ok_or("target PT_INTERP exceeds the file")?;
    if elf.get(interp.file_offset..interp_end) != Some(b"/bin/ld-naos\0") {
        return Err("target PT_INTERP must name /bin/ld-naos".into());
    }
    let dynamic = dynamic.ok_or("target is missing PT_DYNAMIC")?;
    if dynamic.file_size == 0 || dynamic.file_size % 16 != 0 {
        return Err("target PT_DYNAMIC has a truncated entry".into());
    }
    let end = dynamic
        .file_offset
        .checked_add(dynamic.file_size)
        .filter(|end| *end <= elf.len())
        .ok_or("target PT_DYNAMIC exceeds the file")?;
    let mut terminated = false;
    for entry in elf[dynamic.file_offset..end].chunks_exact(16) {
        let tag = i64::from_le_bytes(entry[..8].try_into().unwrap());
        if tag == 0 {
            terminated = true;
            break;
        }
    }
    if !terminated {
        return Err("target dynamic table is malformed".into());
    }
    Ok(())
}
#[cfg(target_os = "naos")]
core::arch::global_asm!(include_str!("start.S"), options(att_syntax));
