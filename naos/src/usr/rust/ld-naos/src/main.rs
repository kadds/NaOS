#[cfg(target_os = "naos")]
mod process_start;

#[cfg(target_os = "naos")]
use naos_elf_loader_core::{ELF_PAGE_SIZE, LoadedImage, SealedImageSource};
#[cfg(target_os = "naos")]
use servicekit::memory::{ImageReservation, MappedMemory};

#[cfg(target_os = "naos")]
const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;

#[cfg(target_os = "naos")]
struct ProcessStartAuxv {
    address: u64,
    loader_base: u64,
}

#[cfg(target_os = "naos")]
struct PreparedImage {
    loaded: LoadedImage<ImageReservation>,
    stack: MappedMemory,
    stack_size: u64,
    initial_rsp: u64,
}

#[cfg(target_os = "naos")]
fn main() -> std::process::ExitCode {
    if !initialize_logging() {
        return std::process::ExitCode::from(1);
    }
    match run_loader() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(message) => {
            log::error!("{message}");
            std::process::ExitCode::from(1)
        }
    }
}

#[cfg(not(target_os = "naos"))]
fn main() {
    eprintln!("ld-naos is only available on NaOS");
}

#[cfg(target_os = "naos")]
fn initialize_logging() -> bool {
    servicekit::naos_runtime::with_context(|_, bootstrap| {
        servicekit::tidy_log::init("ld-naos", bootstrap.stdout_stream().raw());
    })
    .is_some()
}

#[cfg(target_os = "naos")]
fn run_loader() -> Result<(), String> {
    use naos_elf_loader_core::enter_loaded_sysv_image;
    use std::io::Read;

    let prepared = {
        let args = std::env::args().skip(1).collect::<Vec<_>>();
        let target_path = args
            .first()
            .ok_or("usage: ld-naos <ET_DYN-file> [arguments...]")?;
        let (root, cwd) =
            servicekit::take_root_and_current().ok_or("missing filesystem startup context")?;
        std::os::naos::init_fs(root, cwd)
            .map_err(|error| format!("cannot initialize filesystem namespace: {error}"))?;
        let mut elf = Vec::new();
        std::fs::File::open(target_path)
            .map_err(|error| format!("cannot open target {target_path:?}: {error}"))?
            .take(MAX_IMAGE_BYTES as u64 + 1)
            .read_to_end(&mut elf)
            .map_err(|error| format!("cannot read target {target_path:?}: {error}"))?;
        let argv = args.iter().map(|arg| arg.as_bytes()).collect::<Vec<_>>();
        prepare_image(&elf, &argv, &[], None, None)?
    };
    // The standalone loader deliberately enters the image in its own
    // process without the kernel's loader generation handoff.
    unsafe { enter_loaded_sysv_image(prepared.loaded, prepared.stack, prepared.initial_rsp) }
}

#[cfg(target_os = "naos")]
fn prepare_image(
    elf: &[u8],
    argv: &[&[u8]],
    envp: &[&[u8]],
    process_start: Option<ProcessStartAuxv>,
    source: Option<&SealedImageSource>,
) -> Result<PreparedImage, String> {
    use naos_elf_loader_core::{
        AuxvEntry, DynamicSymbolObject, ImagePlan, NaosImageMapping, PagePermissions, PageRun,
        build_sysv_initial_stack, load_sysv_et_dyn_image, plan_sysv_et_dyn_image,
    };
    use servicekit::{memory::MemoryObject, sys};

    const MAX_SYMBOLS: usize = 262_144;
    const STACK_HEADROOM: usize = 64 * 1024;

    if elf.len() > MAX_IMAGE_BYTES {
        return Err(format!("target file exceeds {MAX_IMAGE_BYTES} bytes"));
    }

    let mut page_permissions = zeroed_vec(
        MAX_IMAGE_BYTES / ELF_PAGE_SIZE as usize,
        PagePermissions::NONE,
    )?;
    let plan: ImagePlan =
        plan_sysv_et_dyn_image::<servicekit::memory::MemoryError>(elf, &mut page_permissions)
            .map_err(|error| format!("invalid ET_DYN target: {error:?}"))?;
    let image_size = usize::try_from(plan.image_size).map_err(|_| "image span is too large")?;
    if image_size > MAX_IMAGE_BYTES {
        return Err(format!("image span exceeds {MAX_IMAGE_BYTES} bytes"));
    }
    validate_startup_contract(elf, plan)?;
    page_permissions.truncate(plan.page_count);

    let mut image_workspace = zeroed_vec(image_size, 0_u8)?;
    let mut metadata_workspace = zeroed_vec(image_size, 0_u8)?;
    let mut runs = zeroed_vec(
        plan.page_count,
        PageRun {
            offset: 0,
            size: 0,
            permissions: PagePermissions::NONE,
        },
    )?;
    // Bound the symbol index workspaces independently of the image span. The
    // core loader fails closed if a target needs a larger dynamic symbol table.
    let symbol_capacity = (image_size / 24 + 1).min(MAX_SYMBOLS);
    let mut resolved_symbols = zeroed_vec(symbol_capacity, None::<u64>)?;
    let mut symbol_workspace = zeroed_vec(symbol_capacity, None::<u64>)?;
    let mut scope = [DynamicSymbolObject {
        image: &[],
        image_vaddr_start: 0,
        dynamic_vaddr: 0,
        dynamic_size: 0,
        load_bias: 0,
    }];
    let mut backend = NaosImageMapping::new(source);
    let loaded = load_sysv_et_dyn_image(
        &mut backend,
        elf,
        0,
        &mut image_workspace,
        &mut metadata_workspace,
        &mut page_permissions,
        &mut runs,
        &mut scope,
        &mut resolved_symbols,
        &mut symbol_workspace,
    )
    .map_err(|error| format!("ET_DYN load/relocation failed: {error:?}"))?;
    drop(backend);

    let phdr = program_headers_address(elf, plan, loaded.load_bias)?;
    let mut auxv = [
        AuxvEntry {
            tag: 3,
            value: phdr,
        }, // AT_PHDR
        AuxvEntry { tag: 4, value: 56 }, // AT_PHENT
        AuxvEntry {
            tag: 5,
            value: program_header_count(elf)? as u64,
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
        auxv_len += 2;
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
        loaded.base,
        loaded.entry
    );
    // The VMA owns the backing after map_all. Close the cap even when the
    // upcoming handoff succeeds without unwinding the loader stack.
    drop(stack_object);
    Ok(PreparedImage {
        loaded,
        stack: stack_mapping,
        stack_size: stack_size as u64,
        initial_rsp,
    })
}

#[cfg(target_os = "naos")]
fn fill_auxv_random(buffer: &mut [u8]) -> Result<(), String> {
    use servicekit::sys;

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
fn validate_startup_contract(
    elf: &[u8],
    plan: naos_elf_loader_core::ImagePlan,
) -> Result<(), String> {
    const PT_INTERP: u32 = 3;
    const PT_TLS: u32 = 7;
    const PT_DYNAMIC: u32 = 2;
    const PT_LOAD: u32 = 1;
    const PT_GNU_RELRO: u32 = 0x6474_e552;
    const DT_NEEDED: i64 = 1;
    const DT_RPATH: i64 = 15;
    const DT_INIT: i64 = 12;
    const DT_FINI: i64 = 13;
    const DT_INIT_ARRAY: i64 = 25;
    const DT_FINI_ARRAY: i64 = 26;
    const DT_INIT_ARRAYSZ: i64 = 27;
    const DT_FINI_ARRAYSZ: i64 = 28;
    const DT_RUNPATH: i64 = 29;
    const DT_PREINIT_ARRAY: i64 = 32;
    const DT_PREINIT_ARRAYSZ: i64 = 33;
    let (phoff, phnum) = program_header_table(elf)?;
    let mut dynamic = None;
    for index in 0..phnum {
        let offset = phoff + index * 56;
        let kind = read_u32(elf, offset)?;
        if kind == PT_INTERP {
            return Err("target has PT_INTERP; nested interpreters are unsupported".into());
        }
        if kind == PT_TLS {
            return Err("target has PT_TLS; thread-pointer setup is not implemented".into());
        }
        if kind == PT_GNU_RELRO {
            return Err(
                "target has PT_GNU_RELRO; post-relocation protection is unsupported".into(),
            );
        }
        if kind == PT_DYNAMIC {
            dynamic = Some((
                read_u64(elf, offset + 8)? as usize,
                read_u64(elf, offset + 16)?,
                read_u64(elf, offset + 32)? as usize,
            ));
        }
    }
    let (dynamic_offset, dynamic_vaddr, dynamic_size) =
        dynamic.ok_or("target is missing PT_DYNAMIC")?;
    let mut dynamic_is_file_backed = false;
    for index in 0..phnum {
        let offset = phoff + index * 56;
        if read_u32(elf, offset)? != PT_LOAD {
            continue;
        }
        let load_offset = usize::try_from(read_u64(elf, offset + 8)?)
            .map_err(|_| "PT_LOAD file offset overflows")?;
        let load_vaddr = read_u64(elf, offset + 16)?;
        let load_filesz = usize::try_from(read_u64(elf, offset + 32)?)
            .map_err(|_| "PT_LOAD file size overflows")?;
        let Some(delta) = dynamic_vaddr.checked_sub(load_vaddr) else {
            continue;
        };
        let delta = usize::try_from(delta).map_err(|_| "PT_DYNAMIC offset overflows")?;
        if delta <= load_filesz
            && dynamic_size <= load_filesz - delta
            && load_offset.checked_add(delta) == Some(dynamic_offset)
        {
            dynamic_is_file_backed = true;
            break;
        }
    }
    if !dynamic_is_file_backed {
        return Err("target PT_DYNAMIC does not match file-backed PT_LOAD bytes".into());
    }
    if dynamic_size % 16 != 0 {
        return Err("target PT_DYNAMIC has a truncated entry".into());
    }
    let end = dynamic_offset
        .checked_add(dynamic_size)
        .filter(|end| *end <= elf.len())
        .ok_or("target PT_DYNAMIC exceeds the file")?;
    let mut terminated = false;
    for entry in elf[dynamic_offset..end].chunks_exact(16) {
        let tag = i64::from_le_bytes(entry[..8].try_into().unwrap());
        if tag == 0 {
            terminated = true;
            break;
        }
        if tag == DT_NEEDED || tag == DT_RPATH || tag == DT_RUNPATH {
            return Err("target requests dynamic dependencies/search paths; dependency loading is unsupported".into());
        }
        if matches!(
            tag,
            DT_INIT
                | DT_FINI
                | DT_INIT_ARRAY
                | DT_FINI_ARRAY
                | DT_INIT_ARRAYSZ
                | DT_FINI_ARRAYSZ
                | DT_PREINIT_ARRAY
                | DT_PREINIT_ARRAYSZ
        ) {
            return Err(
                "target requires constructors/finalizers; runtime initialization is unsupported"
                    .into(),
            );
        }
    }
    if !terminated || plan.dynamic_size == 0 {
        return Err("target dynamic table is malformed".into());
    }
    Ok(())
}

#[cfg(target_os = "naos")]
fn program_headers_address(
    elf: &[u8],
    plan: naos_elf_loader_core::ImagePlan,
    load_bias: u64,
) -> Result<u64, String> {
    const PT_LOAD: u32 = 1;
    let (phoff, phnum) = program_header_table(elf)?;
    let table_size = phnum
        .checked_mul(56)
        .ok_or("program-header table overflows")?;
    let table_end = phoff
        .checked_add(table_size)
        .ok_or("program-header table overflows")?;
    let image_start = plan
        .image_vaddr_start
        .checked_add(load_bias)
        .ok_or("runtime image start overflows")?;
    let image_end = image_start
        .checked_add(plan.image_size)
        .ok_or("runtime image end overflows")?;
    for index in 0..phnum {
        let offset = phoff + index * 56;
        if read_u32(elf, offset)? != PT_LOAD {
            continue;
        }
        let file_offset = usize::try_from(read_u64(elf, offset + 8)?)
            .map_err(|_| "PT_LOAD file offset overflows")?;
        let file_size = usize::try_from(read_u64(elf, offset + 32)?)
            .map_err(|_| "PT_LOAD file size overflows")?;
        let file_end = file_offset
            .checked_add(file_size)
            .ok_or("PT_LOAD file range overflows")?;
        if phoff >= file_offset && table_end <= file_end {
            let virtual_address = read_u64(elf, offset + 16)?;
            let table_delta =
                u64::try_from(phoff - file_offset).map_err(|_| "AT_PHDR delta overflows")?;
            let address = virtual_address
                .checked_add(table_delta)
                .and_then(|address| address.checked_add(load_bias))
                .ok_or("runtime AT_PHDR overflows")?;
            let length = u64::try_from(table_size).map_err(|_| "program-header size overflows")?;
            if address < image_start || address > image_end || length > image_end - address {
                return Err("target AT_PHDR lies outside the mapped image span".into());
            }
            return Ok(address);
        }
    }
    Err("target program-header table is not mapped by a PT_LOAD segment".into())
}

#[cfg(target_os = "naos")]
fn program_header_count(elf: &[u8]) -> Result<usize, String> {
    program_header_table(elf).map(|(_, count)| count)
}

#[cfg(target_os = "naos")]
fn program_header_table(elf: &[u8]) -> Result<(usize, usize), String> {
    if elf.len() < 64 || &elf[..4] != b"\x7fELF" || elf[4] != 2 || elf[5] != 1 {
        return Err("target is not a little-endian ELF64 image".into());
    }
    let phoff =
        usize::try_from(read_u64(elf, 32)?).map_err(|_| "program-header offset overflows")?;
    let phentsize = u16::from_le_bytes(elf[54..56].try_into().unwrap()) as usize;
    let phnum = u16::from_le_bytes(elf[56..58].try_into().unwrap()) as usize;
    if phentsize != 56 {
        return Err("target has an unsupported program-header size".into());
    }
    let bytes = phnum
        .checked_mul(phentsize)
        .ok_or("program-header table overflows")?;
    let end = phoff
        .checked_add(bytes)
        .ok_or("program-header table overflows")?;
    if end > elf.len() {
        return Err("target program-header table exceeds the file".into());
    }
    Ok((phoff, phnum))
}

#[cfg(target_os = "naos")]
fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, String> {
    let field = bytes.get(offset..offset + 4).ok_or("truncated ELF field")?;
    Ok(u32::from_le_bytes(field.try_into().unwrap()))
}

#[cfg(target_os = "naos")]
fn read_u64(bytes: &[u8], offset: usize) -> Result<u64, String> {
    let field = bytes.get(offset..offset + 8).ok_or("truncated ELF field")?;
    Ok(u64::from_le_bytes(field.try_into().unwrap()))
}
#[cfg(target_os = "naos")]
core::arch::global_asm!(include_str!("start.S"), options(att_syntax));
