#![cfg_attr(target_os = "naos", no_std)]
#![allow(unexpected_cfgs)]

// Link against the C process syscall shims. Import just the common loader
// wire layout so this fixture does not link a second set of NaOS shims.
#[cfg(target_os = "naos")]
type Handle = u64;
#[cfg(target_os = "naos")]
#[allow(dead_code)]
#[path = "../../naos-sys/src/loader.rs"]
mod abi;

/// Use the versioned C ABI from Rust in the same process as the mlibc client.
#[cfg(target_os = "naos")]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn naos_dlopen_rust_probe(
    runtime: *const abi::RuntimeDescriptor,
    generation: u64,
    length: usize,
    view: Handle,
    denied: Handle,
    mutable: Handle,
) -> i32 {
    let Ok(api) = (unsafe {
        abi::validate(
            runtime,
            generation,
            abi::BASE_RUNTIME_SET_ID,
            0,
            abi::FEATURE_IMAGE,
        )
    }) else {
        return -1;
    };
    let (Some(open), Some(lookup), Some(close)) = (api.open_image, api.lookup, api.close) else {
        return -1;
    };
    let mut image = abi::Image {
        struct_size: core::mem::size_of::<abi::Image>() as u32,
        reserved: 0,
        view,
        offset: 0,
        length: length as u64,
    };
    let mut module = 0;

    image.view = denied;
    let result = unsafe { open(api.context, &image, abi::NOW, &mut module) };
    if result.error != abi::Error::AccessDenied as u32 {
        return -2;
    }
    image.view = mutable;
    if unsafe { open(api.context, &image, abi::NOW, &mut module) }
        .into_result()
        .is_ok()
    {
        return -3;
    }
    image.view = view;
    image.length += 1;
    if unsafe { open(api.context, &image, abi::NOW, &mut module) }
        .into_result()
        .is_ok()
    {
        return -4;
    }
    image.length -= 1;
    if unsafe { open(api.context, &image, abi::NOW, &mut module) }
        .into_result()
        .is_err()
    {
        return -5;
    }

    let name = b"plugin_increment";
    let mut address = 0;
    let found = unsafe { lookup(api.context, module, name.as_ptr(), name.len(), &mut address) };
    let value = if found.into_result().is_ok() && address != 0 {
        let increment: unsafe extern "C" fn() -> i32 = unsafe { core::mem::transmute(address) };
        unsafe { increment() }
    } else {
        -6
    };
    if unsafe { close(api.context, module) }.into_result().is_err() {
        return -7;
    }
    value
}

#[cfg(all(target_os = "naos", not(test)))]
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo<'_>) -> ! {
    unsafe extern "C" {
        fn _s_exit(status: i64) -> !;
    }
    unsafe { _s_exit(1) }
}
