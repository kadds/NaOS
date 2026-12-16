use std::io::Read;
use std::process::ExitCode;
use std::str;
use std::sync::mpsc;
use std::thread;

use servicekit::memory::MemoryObject;
use servicekit::naos_runtime::loader::Loader;

use crate::native_smoke;

pub fn run(abort: bool) -> ExitCode {
    match check(abort) {
        Ok(()) if abort => std::process::abort(),
        Ok(()) => {
            native_smoke::log(b"dlopen smoke: Rust native passed\0");
            ExitCode::SUCCESS
        }
        Err(message) => {
            native_smoke::log(message);
            ExitCode::from(1)
        }
    }
}

fn check(abort: bool) -> Result<(), &'static [u8]> {
    let loader =
        Loader::current().map_err(|_| &b"dlopen smoke: Rust native descriptor failed\0"[..])?;
    loader
        .open_main()
        .and_then(|main| main.close().map_err(|(_, error)| error))
        .map_err(|_| &b"dlopen smoke: Rust native main lookup failed\0"[..])?;

    let (root, cwd) = servicekit::take_root_and_current()
        .ok_or(&b"dlopen smoke: Rust native missing filesystem\0"[..])?;
    std::os::naos::init_fs(root, cwd)
        .map_err(|_| &b"dlopen smoke: Rust native filesystem setup failed\0"[..])?;
    let file_error = &b"dlopen smoke: Rust native fixture could not be read\0"[..];
    let mut file = std::fs::File::open("/bin/dlopen-rust-plugin.so").map_err(|_| file_error)?;
    let length = file.metadata().map_err(|_| file_error)?.len();
    let length = usize::try_from(length).map_err(|_| file_error)?;
    let memory_error = &b"dlopen smoke: Rust native fixture could not be sealed\0"[..];
    let memory = MemoryObject::new_library_image(length).map_err(|_| memory_error)?;
    let mut bytes = memory
        .map_all(naos_sys::MEMORY_MAP_WRITE | naos_sys::MEMORY_MAP_SHARED)
        .map_err(|_| memory_error)?;
    file.read_exact(bytes.as_mut_slice())
        .map_err(|_| file_error)?;
    bytes.unmap().map_err(|_| memory_error)?;
    let executor = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| memory_error)?;
    executor
        .block_on(servicekit::memory::seal_async(&memory))
        .map_err(|_| memory_error)?;
    drop(executor);
    let image = naos_sys::loader::Image {
        struct_size: core::mem::size_of::<naos_sys::loader::Image>() as u32,
        reserved: 0,
        view: memory.as_handle().get(),
        offset: 0,
        length: length as u64,
    };
    let module = unsafe { loader.open_image(&image) }
        .map_err(|_| &b"dlopen smoke: Rust native open_image failed\0"[..])?;
    drop(memory);
    let increment = module
        .symbol(c"plugin_increment")
        .map_err(|_| &b"dlopen smoke: Rust native lookup failed\0"[..])?;
    let increment: unsafe extern "C" fn() -> i32 =
        unsafe { core::mem::transmute(increment.address()) };
    if unsafe { increment() } != 43 {
        return Err(b"dlopen smoke: Rust native constructor failed\0");
    }
    module
        .close()
        .map_err(|_| &b"dlopen smoke: Rust native close failed\0"[..])?;

    unsafe { loader.install_path_resolver(snapshot_path) }
        .map_err(|_| &b"dlopen smoke: Rust native path resolver failed\0"[..])?;
    if !matches!(loader.open(c"/bin/dlopen-denied.so"), Err(error) if error.error == naos_sys::loader::Error::AccessDenied as u32)
    {
        return Err(b"dlopen smoke: Rust dependency access check failed\0");
    }
    let module = loader
        .open(c"/bin/dlopen-rust-plugin.so")
        .map_err(|_| &b"dlopen smoke: Rust native open_name failed\0"[..])?;
    let increment = module
        .symbol(c"plugin_increment")
        .map_err(|_| &b"dlopen smoke: Rust native named lookup failed\0"[..])?;
    let increment: unsafe extern "C" fn() -> i32 =
        unsafe { core::mem::transmute(increment.address()) };
    if unsafe { increment() } != 43 {
        return Err(b"dlopen smoke: Rust native named initializer failed\0");
    }
    let tls_error = &b"dlopen smoke: Rust plugin TLS isolation failed\0"[..];
    let exchange = module.symbol(c"rust_tls_exchange").map_err(|_| tls_error)?;
    let exchange: unsafe extern "C" fn(i32) -> i32 =
        unsafe { core::mem::transmute(exchange.address()) };
    let instance = module.symbol(c"rust_tls").map_err(|_| tls_error)?;
    let instance = unsafe { instance.address() as *const i32 };
    if instance.is_null() || unsafe { exchange(27) != 11 || *instance != 27 } {
        return Err(tls_error);
    }
    let isolated = thread::spawn(move || unsafe { exchange(35) == 11 && exchange(36) == 36 })
        .join()
        .map_err(|_| tls_error)?;
    if !isolated || unsafe { *instance != 27 || exchange(28) != 28 } {
        return Err(tls_error);
    }
    module
        .close()
        .map_err(|_| &b"dlopen smoke: Rust native named close failed\0"[..])?;

    cross_runtime_tls_smoke(loader)?;
    let error = &b"dlopen smoke: Rust exit registration failed\0"[..];
    let module = loader
        .open(c"/bin/dlopen-smoke-plugin.so")
        .map_err(|_| error)?;
    let watch = module.symbol(c"watch_exit").map_err(|_| error)?;
    let watch: unsafe extern "C" fn(extern "C" fn(i32)) -> i32 =
        unsafe { core::mem::transmute(watch.address()) };
    extern "C" fn normal_exit(order: i32) {
        if order == 12343 {
            native_smoke::log(b"dlopen smoke: Rust process exit passed\0");
        } else {
            native_smoke::log(b"dlopen smoke: Rust exit order failed\0");
        }
    }
    extern "C" fn unexpected_exit(_: i32) {
        native_smoke::log(b"dlopen smoke: abort ran destructors\0");
        unsafe { naos_sys::_s_exit(97) }
    }
    if unsafe { watch(if abort { unexpected_exit } else { normal_exit }) } != 0 {
        return Err(error);
    }
    // Leave one application reference for process-wide finalization.
    core::mem::forget(module);
    Ok(())
}

fn cross_runtime_tls_smoke(loader: Loader<'static>) -> Result<(), &'static [u8]> {
    type TlsValue = unsafe extern "C" fn(i32, *mut i32) -> i32;

    let module = match loader.open(c"/bin/dlopen-smoke-plugin.so") {
        Ok(module) => module,
        Err(_) => return Err(b"dlopen smoke: Rust native TLS plugin open failed\0"),
    };
    let tls_symbol = module
        .symbol(c"tls_value")
        .map_err(|_| &b"dlopen smoke: Rust native TLS lookup failed\0"[..])?;
    let touch_tls: TlsValue = unsafe { core::mem::transmute(tls_symbol.address()) };
    drop(tls_symbol);

    let mut destructor_count = Box::new(0_i32);
    let destructor_address = (&mut *destructor_count as *mut i32) as usize;
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        let value = unsafe { touch_tls(37, destructor_address as *mut i32) };
        let _ = entered_tx.send(value);
        let _ = release_rx.recv();
    });
    if entered_rx.recv().ok() != Some(37) {
        let _ = release_tx.send(());
        let _ = worker.join();
        return Err(b"dlopen smoke: Rust native TLS value failed\0");
    }
    if module.close().is_err() {
        let _ = release_tx.send(());
        let _ = worker.join();
        return Err(b"dlopen smoke: Rust native TLS close failed\0");
    }
    if *destructor_count != 0 {
        let _ = release_tx.send(());
        let _ = worker.join();
        return Err(b"dlopen smoke: Rust native TLS released early\0");
    }
    let _ = release_tx.send(());
    worker
        .join()
        .map_err(|_| &b"dlopen smoke: Rust native TLS worker failed\0"[..])?;
    if *destructor_count != 2 {
        return Err(b"dlopen smoke: Rust native TLS destructor order failed\0");
    }
    Ok(())
}

unsafe extern "C" fn snapshot_path(
    name: *const u8,
    length: usize,
    output: *mut naos_sys::Handle,
    source_identity: *mut naos_sys::loader::SourceIdentity,
) -> naos_sys::loader::Outcome {
    use naos_sys::loader::{Error, Outcome, Stage};

    if name.is_null()
        || length == 0
        || length > naos_sys::loader::MAX_NAME
        || output.is_null()
        || source_identity.is_null()
    {
        return Outcome::new(Error::InvalidArgument, Stage::Source);
    }
    unsafe {
        source_identity.write(naos_sys::loader::SourceIdentity::default());
    }
    let bytes = unsafe { core::slice::from_raw_parts(name, length) };
    if bytes.contains(&0) {
        return Outcome::new(Error::InvalidArgument, Stage::Source);
    }
    let Ok(path) = str::from_utf8(bytes) else {
        return Outcome::new(Error::InvalidArgument, Stage::Source);
    };
    if !path.contains('/') {
        let token = path.strip_suffix(".so").unwrap_or(path);
        if token.is_empty()
            || token.len() > 15
            || !token
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
        {
            return Outcome::new(Error::AccessDenied, Stage::Source);
        }
        let uri = format!("naos://service/boot/module/{token}");
        let Some(directory) =
            servicekit::naos_runtime::with_context(|_, boot| boot.service_directory().raw())
        else {
            return Outcome::new(Error::UnsupportedRuntime, Stage::Source);
        };
        return match servicekit::resolve_resource_for_loader(directory, &uri) {
            Ok(handle) => {
                unsafe { output.write(handle.into_raw()) };
                Outcome::OK
            }
            Err(naos_idl::CallError::Status(naos_sys::STATUS_ACCESS_DENIED)) => {
                Outcome::new(Error::AccessDenied, Stage::Source)
            }
            Err(naos_idl::CallError::Outcome {
                protocol_error: -13 | 13,
                ..
            }) => Outcome::new(Error::AccessDenied, Stage::Source),
            Err(naos_idl::CallError::Status(naos_sys::STATUS_WOULD_BLOCK))
            | Err(naos_idl::CallError::Outcome {
                protocol_error: -2 | 2,
                ..
            }) => Outcome::new(Error::MissingDependency, Stage::Source),
            Err(_) => Outcome::new(Error::SystemError, Stage::Source),
        };
    }
    if !path.starts_with('/') {
        return Outcome::new(Error::AccessDenied, Stage::Source);
    }
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) => {
            return Outcome::new(
                if error.kind() == std::io::ErrorKind::NotFound {
                    Error::MissingDependency
                } else if error.kind() == std::io::ErrorKind::PermissionDenied {
                    Error::AccessDenied
                } else {
                    Error::SystemError
                },
                Stage::Source,
            );
        }
    };
    let metadata = match file.metadata() {
        Ok(metadata) => metadata,
        Err(_) => return Outcome::new(Error::SystemError, Stage::Source),
    };
    let size = match usize::try_from(metadata.len()) {
        Ok(size) => size,
        Err(_) => return Outcome::new(Error::LimitExceeded, Stage::Source),
    };
    if size == 0 || size > naos_sys::MEMORY_MAP_MAX_BYTES as usize {
        return Outcome::new(Error::LimitExceeded, Stage::Source);
    }
    let memory = match MemoryObject::new_library_image(size) {
        Ok(memory) => memory,
        Err(_) => return Outcome::new(Error::OutOfMemory, Stage::Map),
    };
    let mut mapping = match memory.map_all(
        naos_sys::MEMORY_MAP_READ | naos_sys::MEMORY_MAP_WRITE | naos_sys::MEMORY_MAP_SHARED,
    ) {
        Ok(mapping) => mapping,
        Err(_) => return Outcome::new(Error::OutOfMemory, Stage::Map),
    };
    if file.read_exact(mapping.as_mut_slice()).is_err() || mapping.unmap().is_err() {
        return Outcome::new(Error::SystemError, Stage::Source);
    }
    let executor = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(executor) => executor,
        Err(_) => return Outcome::new(Error::OutOfMemory, Stage::Source),
    };
    if executor
        .block_on(servicekit::memory::seal_async(&memory))
        .is_err()
    {
        return Outcome::new(Error::SystemError, Stage::Source);
    }
    drop(executor);
    let handle = match memory.into_read_only() {
        Ok(handle) => handle,
        Err(_) => return Outcome::new(Error::SystemError, Stage::Source),
    };
    unsafe {
        source_identity.write(naos_sys::loader::SourceIdentity {
            kind: naos_sys::loader::SOURCE_FILESYSTEM_FILE,
            reserved: 0,
            device: 1,
            inode: 1,
            generation: 1,
        });
    }
    unsafe { output.write(handle.into_raw()) };
    Outcome::OK
}
