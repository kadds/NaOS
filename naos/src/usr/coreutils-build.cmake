# Included from the Rust userland directory, which owns the toolchain and allocator.
set(coreutils_base true false echo cat pwd mkdir rmdir rm head tail wc sleep test ls date touch cp mv env)
set(coreutils_extensions uniq cut tr tee basename dirname seq yes printf base64 ln realpath readlink truncate od stat du chmod)
set(NAOS_COREUTILS_FEATURES ${coreutils_base} ${coreutils_extensions} hashsum)
set(NAOS_COREUTILS_COMMANDS ${coreutils_base} ${coreutils_extensions} sha256sum "[" PARENT_SCOPE)

set(coreutils_install ${ROOT_FS_DIR}/bin/coreutils)
set(coreutils_debug ${DEBUG_OUTPUT_DIRECTORY}/rfsroot/bin/coreutils.dbg)

set(coreutils_root ${PROJECT_SOURCE_DIR}/naos/third_party/coreutils)
if(NOT EXISTS "${coreutils_root}/Cargo.toml")
    message(FATAL_ERROR "Initialize the coreutils submodule before building COREUTILS")
endif()

set(coreutils_target_dir ${CMAKE_CURRENT_BINARY_DIR}/coreutils-cargo-target)
set(coreutils_binary ${coreutils_target_dir}/x86_64-unknown-naos/release/coreutils)
list(JOIN NAOS_COREUTILS_FEATURES "," coreutils_features)
set(coreutils_config ${CMAKE_CURRENT_BINARY_DIR}/coreutils-build-config.txt)
file(GENERATE OUTPUT ${coreutils_config} CONTENT
    "features=${coreutils_features}\nrustc=${NAOS_RUSTC_EXECUTABLE}\ncargo=${NAOS_CARGO_EXECUTABLE}\n")
file(GLOB_RECURSE coreutils_sources CONFIGURE_DEPENDS
    "${coreutils_root}/src/*"
    "${PROJECT_SOURCE_DIR}/naos/third_party/iana-time-zone/src/*"
    "${PROJECT_SOURCE_DIR}/naos/third_party/filetime/src/*"
    "${PROJECT_SOURCE_DIR}/naos/third_party/console/src/*")
add_custom_command(
    OUTPUT ${coreutils_install} ${coreutils_debug}
    BYPRODUCTS ${coreutils_binary}
    COMMAND ${CMAKE_COMMAND} -E env
        "RUSTC=${NAOS_RUSTC_EXECUTABLE}"
        "RUSTC_BOOTSTRAP=1"
        "RUSTFLAGS=-C link-arg=-Wl,-T,${NAOS_RUST_ROOT}/link.ld -C link-arg=$<TARGET_FILE:naos_mimalloc>"
        ${Python3_EXECUTABLE} ${NAOS_RUST_BUILD_HELPER}
        --workspace ${coreutils_root}
        --target-dir ${coreutils_target_dir}
        --fingerprint-file ${coreutils_target_dir}/.naos-coreutils-input.sha256
        --input-root ${coreutils_root}
        --input-root ${PROJECT_SOURCE_DIR}/naos/third_party/iana-time-zone
        --input-root ${PROJECT_SOURCE_DIR}/naos/third_party/filetime
        --input-root ${PROJECT_SOURCE_DIR}/naos/third_party/console
        --input-root ${NAOS_RUST_FORK_DIR}/library
        --input-root ${NAOS_RUST_ROOT}/naos-runtime
        --input-root ${NAOS_RUST_ROOT}/naos-sys
        --input-root ${NAOS_RUST_TARGET_JSON}
        --input-root ${NAOS_RUST_ROOT}/link.ld
        --input-root ${coreutils_config}
        --input-root $<TARGET_FILE:naos_mimalloc>
        -- ${NAOS_CARGO_EXECUTABLE} build
        --manifest-path ${coreutils_root}/Cargo.toml
        --locked --release --bin coreutils --no-default-features --features ${coreutils_features}
        --config "profile.release.opt-level=\"z\""
        --config "profile.release.panic=\"abort\""
        --config profile.release.codegen-units=1
        --config profile.release.strip=false
        --config profile.release.debug=1
        --target ${NAOS_RUST_TARGET_JSON}
        --target-dir ${coreutils_target_dir}
        -Z build-std=std,panic_abort,proc_macro -Z json-target-spec
    COMMAND ${CMAKE_COMMAND} -E make_directory ${ROOT_FS_DIR}/bin ${DEBUG_OUTPUT_DIRECTORY}/rfsroot/bin
    COMMAND ${CMAKE_OBJCOPY} --only-keep-debug ${coreutils_binary} ${coreutils_debug}
    COMMAND ${CMAKE_OBJCOPY} --strip-all --add-gnu-debuglink=${coreutils_debug} ${coreutils_binary} ${coreutils_install}
    DEPENDS ${coreutils_sources} ${coreutils_root}/Cargo.toml ${coreutils_root}/Cargo.lock
        ${coreutils_root}/build.rs ${coreutils_config}
        ${NAOS_RUST_SOURCES} naos_mimalloc
    WORKING_DIRECTORY ${coreutils_root}
    VERBATIM)
add_custom_target(naos_coreutils ALL DEPENDS ${coreutils_install} ${coreutils_debug})
