set(NAOS_RUST_TOOLCHAIN_ROOT "" CACHE PATH
    "Root of a locally built NaOS Rust toolchain (for example, build/rust-naos/x86_64-unknown-linux-gnu/stage1)")
set(NAOS_CARGO_EXECUTABLE "" CACHE FILEPATH
    "Cargo executable used to drive the NaOS Rust toolchain")

if(NAOS_RUST_TOOLCHAIN_ROOT)
    set(NAOS_RUSTC_EXECUTABLE "${NAOS_RUST_TOOLCHAIN_ROOT}/bin/rustc")
    if(NOT EXISTS "${NAOS_RUSTC_EXECUTABLE}")
        message(FATAL_ERROR
            "NAOS_RUST_TOOLCHAIN_ROOT does not contain bin/rustc: ${NAOS_RUST_TOOLCHAIN_ROOT}")
    endif()
    message(STATUS "Using locally built NaOS rustc ${NAOS_RUSTC_EXECUTABLE}")
else()
    find_program(NAOS_RUSTC_EXECUTABLE rustc REQUIRED)
endif()

if(NOT NAOS_CARGO_EXECUTABLE)
    find_program(NAOS_CARGO_EXECUTABLE cargo REQUIRED)
endif()
message(STATUS "Using Cargo ${NAOS_CARGO_EXECUTABLE}")
find_program(NAOS_BASH_EXECUTABLE bash REQUIRED)

set(NAOS_RUST_ROOT ${CMAKE_CURRENT_SOURCE_DIR})
set(NAOS_RUST_TARGET_DIR ${CMAKE_CURRENT_BINARY_DIR}/cargo-target)
set(NAOS_RUST_TARGET_JSON ${NAOS_RUST_ROOT}/targets/x86_64-unknown-naos.json)
set(NAOS_RUST_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/rust-smoke-suite)
set(NAOS_VFS_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/vfsd)
set(NAOS_INITD_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/initd)
set(NAOS_RAMDISKD_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/ramdiskd)
set(NAOS_EXFATD_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/exfatd)
set(NAOS_EXT4D_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/ext4d)
set(NAOS_FSCTL_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/fsctl)
set(NAOS_DMESG_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/dmesg)
set(NAOS_LOGD_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/logd)
set(NAOS_LOGCTL_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/logctl)
set(NAOS_PLATFORMD_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/platformd)
set(NAOS_PCIED_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/pcied)
set(NAOS_EDUD_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/edud)
set(NAOS_VIRTIOBLKD_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/virtioblkd)
set(NAOS_VIRTIOIOD_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/virtioiod)
set(NAOS_VIRTIO_BLOCK_SMOKE_BINARY
    ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/virtio-block-smoke)
set(NAOS_VIRTIO_IO_SMOKE_BINARY
    ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/virtio-io-smoke)
set(NAOS_VDEVD_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/vdevd)
set(NAOS_SHMD_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/shmd)
set(NAOS_AUTHD_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/authd)
set(NAOS_USERCTL_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/userctl)
set(NAOS_PASSWD_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/passwd)
set(NAOS_LOGIN_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/login)
set(NAOS_SU_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/su)
set(NAOS_SUDO_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/sudo)
set(NAOS_NAOS_ID_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/id)
set(NAOS_WHOAMI_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/whoami)
set(NAOS_FIFOD_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/fifod)
set(NAOS_UDSD_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/udsd)
set(NAOS_NETD_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/netd)
set(NAOS_INPUTD_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/inputd)
set(NAOS_EVTEST_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/evtest)
set(NAOS_DISPLAYD_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/displayd)
set(NAOS_DISPLAY_SMOKE_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/display-smoke)
set(NAOS_PING_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/ping)
set(NAOS_NETCTL_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/netctl)
set(NAOS_TMPFSD_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/tmpfsd)
set(NAOS_GETTYD_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/gettyd)
set(NAOS_SSHD_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/sshd)
set(NAOS_SFTP_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/sftp)
set(NAOS_SCP_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/scp)
set(NAOS_CURL_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/curl)
set(NAOS_TIMESYNCD_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/timesyncd)
set(NAOS_TOP_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/naos-top)
set(NAOS_IPC_BENCH_BINARY ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/ipc-bench)
set(NAOS_LD_NAOS_TARGET_DIR ${CMAKE_CURRENT_BINARY_DIR}/loader-cargo-target)
set(NAOS_SHARED_TARGET_JSON ${NAOS_RUST_ROOT}/targets/x86_64-unknown-naos-shared.json)
set(NAOS_LD_NAOS_LINK_SCRIPT ${NAOS_RUST_ROOT}/ld-naos/link.ld)
set(NAOS_RUST_DLOPEN_PROBE_LIB ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/librust_dlopen_probe.a)
set(NAOS_RUST_TLS_PROBE_LIB ${NAOS_RUST_TARGET_DIR}/x86_64-unknown-naos/release/librust_tls_probe.a)
set(NAOS_RUST_MAP ${CMAKE_CURRENT_BINARY_DIR}/rust-smoke.map)
set(NAOS_RUST_BUILD_STAMP ${CMAKE_CURRENT_BINARY_DIR}/rust-build.stamp)
set(NAOS_RUST_INSTALL ${ROOT_FS_DIR}/bin/rust-smoke-suite)
set(NAOS_VFS_INSTALL ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system/vfsd)
set(NAOS_INITD_INSTALL ${ROOT_FS_DIR}/bin/sys/initd)
set(NAOS_VDEVD_INSTALL ${ROOT_FS_DIR}/bin/sys/vdevd)
set(NAOS_SHMD_INSTALL ${ROOT_FS_DIR}/bin/sys/shmd)
set(NAOS_AUTHD_INSTALL ${ROOT_FS_DIR}/bin/sys/authd)
set(NAOS_USERCTL_INSTALL ${ROOT_FS_DIR}/bin/userctl)
set(NAOS_PASSWD_INSTALL ${ROOT_FS_DIR}/bin/passwd)
set(NAOS_LOGIN_INSTALL ${ROOT_FS_DIR}/bin/login)
set(NAOS_SU_INSTALL ${ROOT_FS_DIR}/bin/su)
set(NAOS_SUDO_INSTALL ${ROOT_FS_DIR}/bin/sudo)
set(NAOS_NAOS_ID_INSTALL ${ROOT_FS_DIR}/bin/naos-id)
set(NAOS_WHOAMI_INSTALL ${ROOT_FS_DIR}/bin/whoami)
set(NAOS_FIFOD_INSTALL ${ROOT_FS_DIR}/bin/sys/fifod)
set(NAOS_UDSD_INSTALL ${ROOT_FS_DIR}/bin/sys/udsd)
set(NAOS_NETD_INSTALL ${ROOT_FS_DIR}/bin/sys/netd)
set(NAOS_INPUTD_INSTALL ${ROOT_FS_DIR}/bin/sys/inputd)
set(NAOS_EVTEST_INSTALL ${ROOT_FS_DIR}/bin/evtest)
set(NAOS_DISPLAYD_INSTALL ${ROOT_FS_DIR}/bin/sys/displayd)
set(NAOS_DISPLAY_SMOKE_INSTALL ${ROOT_FS_DIR}/bin/display-smoke)
set(NAOS_PING_INSTALL ${ROOT_FS_DIR}/bin/ping)
set(NAOS_NETCTL_INSTALL ${ROOT_FS_DIR}/bin/netctl)
set(NAOS_TMPFSD_INSTALL ${ROOT_FS_DIR}/bin/sys/tmpfsd)
set(NAOS_GETTYD_INSTALL ${ROOT_FS_DIR}/bin/sys/gettyd)
set(NAOS_SSHD_INSTALL ${ROOT_FS_DIR}/bin/sys/sshd)
set(NAOS_SFTP_INSTALL ${ROOT_FS_DIR}/bin/sftp)
set(NAOS_SCP_INSTALL ${ROOT_FS_DIR}/bin/scp)
set(NAOS_CURL_INSTALL ${ROOT_FS_DIR}/bin/curl)
set(NAOS_TIMESYNCD_INSTALL ${ROOT_FS_DIR}/bin/sys/timesyncd)
set(NAOS_TOP_INSTALL ${ROOT_FS_DIR}/bin/naos-top)
set(NAOS_IPC_BENCH_INSTALL ${ROOT_FS_DIR}/bin/ipc-bench)
set(NAOS_SERVICES_MANIFEST "${NAOS_RUST_ROOT}/initd-config/services.toml" CACHE FILEPATH
    "Service manifest to package as the boot configset")
set(NAOS_CONFIGSET_INSTALL ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system/services.toml)
set(NAOS_INITD_CONFIG_HOST_DIR ${CMAKE_CURRENT_BINARY_DIR}/config-host-cargo-target)
set(NAOS_INITD_CONFIG_HOST ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/host/initd-config-host)
set(NAOS_RAMDISKD_INSTALL ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system/ramdiskd)
set(NAOS_EXFATD_INSTALL ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system/exfatd)
set(NAOS_EXT4D_INSTALL ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system/ext4d)
set(NAOS_FSCTL_INSTALL ${ROOT_FS_DIR}/bin/fsctl)
set(NAOS_DMESG_INSTALL ${ROOT_FS_DIR}/bin/dmesg)
set(NAOS_LOGD_INSTALL ${ROOT_FS_DIR}/bin/sys/logd)
set(NAOS_LOGCTL_INSTALL ${ROOT_FS_DIR}/bin/logctl)
set(NAOS_PLATFORMD_INSTALL ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system/platformd)
set(NAOS_PCIED_INSTALL ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system/pcied)
set(NAOS_EDUD_INSTALL ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system/edud)
set(NAOS_VIRTIOBLKD_INSTALL ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system/virtioblkd)
set(NAOS_VIRTIOIOD_INSTALL ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system/virtioiod)
set(NAOS_VIRTIO_BLOCK_SMOKE_INSTALL ${ROOT_FS_DIR}/bin/virtio-block-smoke)
set(NAOS_VIRTIO_IO_SMOKE_INSTALL ${ROOT_FS_DIR}/bin/virtio-io-smoke)
set(NAOS_LD_NAOS_INSTALL ${ROOT_FS_DIR}/bin/ld-naos)
set(NAOS_LD_NAOS_SYSTEM_INSTALL ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system/ld-naos)
set(NAOS_LD_NAOS_DEBUG ${DEBUG_OUTPUT_DIRECTORY}/rfsroot/bin/ld-naos.dbg)
set(NAOS_SYMBOLS_TARGET_DIR ${CMAKE_CURRENT_BINARY_DIR}/symbols-cargo-target)
set(NAOS_SYMBOLS_BINARY
    ${NAOS_SYMBOLS_TARGET_DIR}/x86_64-unknown-naos-shared/release/libnaos_symbols.so)
set(NAOS_SYMBOLS_INSTALL ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system/lib/libnaos_symbols.so)
set(NAOS_BPF_AGENT_TARGET_DIR ${CMAKE_CURRENT_BINARY_DIR}/bpf-agent-cargo-target)
set(NAOS_BPF_AGENT_BINARY
    ${NAOS_BPF_AGENT_TARGET_DIR}/x86_64-unknown-naos-shared/release/libnaos_bpf_agent.so)
set(NAOS_BPF_AGENT_INSTALL ${ROOT_FS_DIR}/lib/libnaos_bpf_agent.so)
set(NAOS_PCIED_CARGO_FEATURE_ARGS)
if(NAOS_PCIED_MSI_ROUTE_SMOKE)
    list(APPEND NAOS_PCIED_CARGO_FEATURE_ARGS --features pcied/pci-msi-route-smoke)
endif()
if(NAOS_TEST_AMDVI_MEMORY_IOPF)
    list(APPEND NAOS_PCIED_CARGO_FEATURE_ARGS --features pcied/pci-amdvi-memory-iopf-smoke)
endif()
if(NAOS_PCIED_VIRTIO_BLOCK_FAULT_SMOKE)
    list(APPEND NAOS_PCIED_CARGO_FEATURE_ARGS --features pcied/pci-virtio-block-fault-smoke)
endif()
set(NAOS_PLATFORMD_CARGO_FEATURE_ARGS)
if(NAOS_TEST_ACPI_GLOBAL_LOCK_WAKE)
    list(APPEND NAOS_PLATFORMD_CARGO_FEATURE_ARGS --features platformd/acpi-global-lock-wake-smoke)
endif()
if(NAOS_TEST_ACPI_GLOBAL_LOCK_OWNER_EXIT)
    list(APPEND NAOS_PLATFORMD_CARGO_FEATURE_ARGS --features platformd/acpi-global-lock-owner-exit-smoke)
endif()
if(NAOS_TEST_ACPI_GLOBAL_LOCK_RELEASE_FAILURE)
    list(APPEND NAOS_PLATFORMD_CARGO_FEATURE_ARGS --features platformd/acpi-global-lock-release-failure-smoke)
endif()
# Cargo feature switches are command-line inputs, so record them as a generated
# dependency to rebuild and restage binaries when a build tree is reconfigured.
set(NAOS_RUST_SMOKE_PACKAGE_ARGS)
if(NAOS_PACKAGE_SMOKE_ENABLED)
    list(APPEND NAOS_RUST_SMOKE_PACKAGE_ARGS --package rust-smoke-suite --package rust-tls-probe --package rust-dlopen-probe)
endif()
set(NAOS_RUST_BUILD_CONFIG ${CMAKE_CURRENT_BINARY_DIR}/rust-build-config.txt)
configure_file(rust-build-config.in ${NAOS_RUST_BUILD_CONFIG} @ONLY)
set(NAOS_RUST_FORK_DIR ${PROJECT_SOURCE_DIR}/naos/third_party/rust-naos)
set(NAOS_MIMALLOC_DIR ${PROJECT_SOURCE_DIR}/naos/third_party/mimalloc)
set(NAOS_MIMALLOC_ARCHIVE ${CMAKE_ARCHIVE_OUTPUT_DIRECTORY}/libnaos_mimalloc.a)
set(NAOS_RUST_BUILD_HELPER ${PROJECT_SOURCE_DIR}/util/naos_rust_build.py)
set(NAOS_RUST_FINGERPRINT ${NAOS_RUST_TARGET_DIR}/.naos-rust-input.sha256)
message(STATUS "Using Rust source submodule ${NAOS_RUST_FORK_DIR}")
message(STATUS "Using mimalloc source submodule ${NAOS_MIMALLOC_DIR}")

set(NAOS_MIMALLOC_SOURCES
    ${NAOS_MIMALLOC_DIR}/src/alloc.c
    ${NAOS_MIMALLOC_DIR}/src/alloc-aligned.c
    ${NAOS_MIMALLOC_DIR}/src/arena.c
    ${NAOS_MIMALLOC_DIR}/src/bitmap.c
    ${NAOS_MIMALLOC_DIR}/src/heap.c
    ${NAOS_MIMALLOC_DIR}/src/init.c
    ${NAOS_MIMALLOC_DIR}/src/libc.c
    ${NAOS_MIMALLOC_DIR}/src/options.c
    ${NAOS_MIMALLOC_DIR}/src/os.c
    ${NAOS_MIMALLOC_DIR}/src/page.c
    ${NAOS_MIMALLOC_DIR}/src/random.c
    ${NAOS_MIMALLOC_DIR}/src/segment.c
    ${NAOS_MIMALLOC_DIR}/src/segment-map.c
    ${NAOS_MIMALLOC_DIR}/src/stats.c
    ${NAOS_RUST_ROOT}/mimalloc_prim.c
    ${NAOS_RUST_ROOT}/mimalloc_compat.c)

file(GLOB_RECURSE NAOS_MIMALLOC_HEADERS CONFIGURE_DEPENDS
    ${NAOS_MIMALLOC_DIR}/include/*
    ${NAOS_RUST_ROOT}/mimalloc_compat/include/*)

function(add_naos_mimalloc target relocation_option tls_model)
    add_library(${target} STATIC ${NAOS_MIMALLOC_SOURCES} ${NAOS_MIMALLOC_HEADERS})
    target_include_directories(${target} BEFORE PRIVATE
        ${NAOS_RUST_ROOT}/mimalloc_compat/include
        ${NAOS_MIMALLOC_DIR}/include
        ${PROJECT_SOURCE_DIR}/naos/include)
    target_compile_definitions(${target} PRIVATE
        __wasi__
        MI_NO_GETENV=1
        MI_DEFAULT_DISALLOW_ARENA_ALLOC=1
        MI_DEFAULT_ALLOW_LARGE_OS_PAGES=0
        MI_DEFAULT_RESERVE_HUGE_OS_PAGES=0
        MI_DEFAULT_RESERVE_OS_MEMORY=0
        MI_USE_BUILTIN_THREAD_POINTER=1)
    target_compile_options(${target} PRIVATE
        -m64
        -mcmodel=small
        -std=c11
        -ffreestanding
        -fno-builtin
        -fno-common
        -fno-exceptions
        ${relocation_option}
        -fno-stack-protector
        -fno-asynchronous-unwind-tables
        -fno-unwind-tables
        -fvisibility=hidden
        -ftls-model=${tls_model}
        -U__linux__
        -U_LINUX)
    set_target_properties(${target} PROPERTIES ARCHIVE_OUTPUT_DIRECTORY ${CMAKE_ARCHIVE_OUTPUT_DIRECTORY})
endfunction()
add_naos_mimalloc(naos_mimalloc -fPIC local-exec)
add_naos_mimalloc(naos_loader_mimalloc -fPIC global-dynamic)
file(GLOB_RECURSE NAOS_RUST_FORK_LIBRARY_SOURCES CONFIGURE_DEPENDS
    ${NAOS_RUST_FORK_DIR}/library/alloc/*
    ${NAOS_RUST_FORK_DIR}/library/backtrace/*
    ${NAOS_RUST_FORK_DIR}/library/compiler-builtins/*
    ${NAOS_RUST_FORK_DIR}/library/core/*
    ${NAOS_RUST_FORK_DIR}/library/proc_macro/*
    ${NAOS_RUST_FORK_DIR}/library/portable-simd/*
    ${NAOS_RUST_FORK_DIR}/library/std/*
    ${NAOS_RUST_FORK_DIR}/library/stdarch/*)

file(GLOB_RECURSE NAOS_RUST_CRATE_SOURCES CONFIGURE_DEPENDS
    "${NAOS_RUST_ROOT}/*/src/*.rs"
    "${NAOS_RUST_ROOT}/*/src/*.S"
    "${NAOS_RUST_ROOT}/*/tests/*.rs")
file(GLOB NAOS_RUST_CRATE_MANIFESTS CONFIGURE_DEPENDS
    "${NAOS_RUST_ROOT}/*/Cargo.toml")
file(GLOB_RECURSE NAOS_RUST_CRATE_BUILD_INPUTS CONFIGURE_DEPENDS
    "${NAOS_RUST_ROOT}/*/build.rs"
    "${NAOS_RUST_ROOT}/*/Cargo.lock")

file(GLOB_RECURSE NAOS_IPC_CORE_RUST_BUILD_INPUTS CONFIGURE_DEPENDS
    "${PROJECT_SOURCE_DIR}/naos/libipc/include/*"
    "${PROJECT_SOURCE_DIR}/naos/libipc/src/*")

# The workspace patches crates.io Tokio and Mio with these source trees. They
# are inputs to the Cargo command above, so CMake must watch their manifests,
# build scripts, and Rust sources as well; otherwise editing a patched async
# runtime leaves the installed service binaries incorrectly up to date.
file(GLOB_RECURSE NAOS_RUST_ASYNC_RUNTIME_SOURCES CONFIGURE_DEPENDS
    "${PROJECT_SOURCE_DIR}/naos/third_party/virtio-drivers/*.rs"
    "${PROJECT_SOURCE_DIR}/naos/third_party/mio/*.rs"
    "${PROJECT_SOURCE_DIR}/naos/third_party/virtio-drivers/*.toml"
    "${PROJECT_SOURCE_DIR}/naos/third_party/mio/*.toml"
    "${PROJECT_SOURCE_DIR}/naos/third_party/mio/*.lock"
    "${PROJECT_SOURCE_DIR}/naos/third_party/tokio/*.rs"
    "${PROJECT_SOURCE_DIR}/naos/third_party/tokio/*.toml"
    "${PROJECT_SOURCE_DIR}/naos/third_party/tokio/*.lock")

# The ACPI interpreter is a pinned security-boundary submodule rather than a
# crates.io source.  Its source files must participate in the Rust build
# fingerprint so a fork change cannot leave an older interpreter binary
# installed in the root image.
file(GLOB_RECURSE NAOS_RUST_ACPI_SOURCES CONFIGURE_DEPENDS
    "${PROJECT_SOURCE_DIR}/naos/third_party/rust-acpi-naos/src/*.rs"
    "${PROJECT_SOURCE_DIR}/naos/third_party/rust-acpi-naos/*.toml")

# Cargo owns the Rust module graph.  CMake only needs a recursive watch list
# to re-run this custom command when a crate file is added or edited; keep the
# list itself free of one-entry-per-source-file maintenance.
set(NAOS_RUST_SOURCES
    ${NAOS_RUST_ROOT}/.cargo/config.toml
    ${PROJECT_SOURCE_DIR}/Cargo.toml
    ${PROJECT_SOURCE_DIR}/Cargo.lock
    ${NAOS_RUST_ROOT}/link.ld
    ${NAOS_RUST_ROOT}/rust-toolchain.toml
    ${NAOS_RUST_ROOT}/targets/x86_64-unknown-naos.json
    ${NAOS_RUST_BUILD_CONFIG}
    ${NAOS_RUST_ROOT}/naos-idl/build.rs
    ${PROJECT_SOURCE_DIR}/idl/templates/rust/naoidl/binding.rs.htt
    ${PROJECT_SOURCE_DIR}/idl/templates/rust/naoidl/index.rs.htt
    ${NAOS_IDL_COMPILER}
    ${PROJECT_SOURCE_DIR}/doc/examples/echo.naidl
    ${NAOS_RUST_BUILD_HELPER}
    ${NAOS_MIMALLOC_SOURCES}
    ${NAOS_MIMALLOC_HEADERS}
    ${NAOS_RUST_CRATE_MANIFESTS})
list(APPEND NAOS_RUST_SOURCES
    ${NAOS_RUST_CRATE_SOURCES}
    ${NAOS_RUST_CRATE_BUILD_INPUTS}
    ${NAOS_IPC_CORE_RUST_BUILD_INPUTS}
    ${NAOS_RUST_FORK_LIBRARY_SOURCES}
    ${NAOS_RUST_ASYNC_RUNTIME_SOURCES}
    ${NAOS_RUST_ACPI_SOURCES})
file(GLOB NAOS_RUST_IDL_SCHEMAS CONFIGURE_DEPENDS
    ${PROJECT_SOURCE_DIR}/doc/examples/*.naidl
    ${PROJECT_SOURCE_DIR}/idl/system/*.naidl)
list(APPEND NAOS_RUST_SOURCES ${NAOS_RUST_IDL_SCHEMAS})

set(NAOS_RUST_BYPRODUCTS
    ${NAOS_VFS_BINARY} ${NAOS_RAMDISKD_BINARY} ${NAOS_EXFATD_BINARY} ${NAOS_EXT4D_BINARY} ${NAOS_FSCTL_BINARY} ${NAOS_DMESG_BINARY} ${NAOS_LOGD_BINARY} ${NAOS_LOGCTL_BINARY}
    ${NAOS_INITD_BINARY}
    ${NAOS_VDEVD_BINARY} ${NAOS_SHMD_BINARY} ${NAOS_AUTHD_BINARY} ${NAOS_USERCTL_BINARY} ${NAOS_PASSWD_BINARY} ${NAOS_LOGIN_BINARY} ${NAOS_SU_BINARY} ${NAOS_SUDO_BINARY} ${NAOS_NAOS_ID_BINARY} ${NAOS_WHOAMI_BINARY} ${NAOS_FIFOD_BINARY}
    ${NAOS_UDSD_BINARY} ${NAOS_NETD_BINARY} ${NAOS_INPUTD_BINARY} ${NAOS_EVTEST_BINARY} ${NAOS_DISPLAYD_BINARY} ${NAOS_DISPLAY_SMOKE_BINARY} ${NAOS_PING_BINARY} ${NAOS_NETCTL_BINARY} ${NAOS_TMPFSD_BINARY} ${NAOS_GETTYD_BINARY} ${NAOS_SSHD_BINARY}
    ${NAOS_SFTP_BINARY} ${NAOS_SCP_BINARY} ${NAOS_CURL_BINARY} ${NAOS_TIMESYNCD_BINARY}
    ${NAOS_TOP_BINARY}
    ${NAOS_IPC_BENCH_BINARY}
    ${NAOS_PLATFORMD_BINARY} ${NAOS_PCIED_BINARY} ${NAOS_VIRTIOBLKD_BINARY} ${NAOS_VIRTIOIOD_BINARY}
    ${NAOS_RUST_MAP})
if(NAOS_PACKAGE_SMOKE_ENABLED)
    list(APPEND NAOS_RUST_BYPRODUCTS ${NAOS_RUST_BINARY} ${NAOS_RUST_TLS_PROBE_LIB} ${NAOS_RUST_DLOPEN_PROBE_LIB})
endif()
if(NAOS_PCIED_MSI_ROUTE_SMOKE)
    list(APPEND NAOS_RUST_BYPRODUCTS ${NAOS_EDUD_BINARY} ${NAOS_VIRTIO_BLOCK_SMOKE_BINARY} ${NAOS_VIRTIO_IO_SMOKE_BINARY})
endif()

add_custom_command(
    OUTPUT ${NAOS_RUST_BUILD_STAMP}
    BYPRODUCTS ${NAOS_RUST_BYPRODUCTS}
    # A failed Cargo invocation must not leave an older stamp looking newer
    # than the source that caused the rebuild.  Remove it before invoking the
    # wrapper; the successful command below recreates it.
    COMMAND ${CMAKE_COMMAND} -E rm -f ${NAOS_RUST_BUILD_STAMP}
    COMMAND ${CMAKE_COMMAND} -E env
            "RUSTC=${NAOS_RUSTC_EXECUTABLE}"
            # The locally built stage1 rustc reports a release channel but
            # must accept -Z build-std flags for the custom target.
            "RUSTC_BOOTSTRAP=1"
            "RUSTFLAGS=--cfg getrandom_backend=\"custom\" -C link-arg=-Wl,-Map,${NAOS_RUST_MAP} -C link-arg=-Wl,-T,${NAOS_RUST_ROOT}/link.ld -C link-arg=${NAOS_MIMALLOC_ARCHIVE}"
            "NAOS_IDL_COMPILER=${NAOS_IDL_COMPILER}"
            "NAOS_PYTHON=${Python3_EXECUTABLE}"
            ${Python3_EXECUTABLE} ${NAOS_RUST_BUILD_HELPER}
            --workspace ${PROJECT_SOURCE_DIR}
            --target-dir ${NAOS_RUST_TARGET_DIR}
            --fingerprint-file ${NAOS_RUST_FINGERPRINT}
            --input-root ${NAOS_RUST_ROOT}
            --input-root ${PROJECT_SOURCE_DIR}/idl
            --input-root ${PROJECT_SOURCE_DIR}/doc/examples
            --input-root ${NAOS_RUST_FORK_DIR}/library
            --input-root ${PROJECT_SOURCE_DIR}/naos/third_party/virtio-drivers
            --input-root ${PROJECT_SOURCE_DIR}/naos/third_party/mio
            --input-root ${PROJECT_SOURCE_DIR}/naos/third_party/tokio
            -- ${NAOS_CARGO_EXECUTABLE} build
            --manifest-path ${PROJECT_SOURCE_DIR}/Cargo.toml
            --locked
            --release
            ${NAOS_RUST_SMOKE_PACKAGE_ARGS}
            --package initd
            --package vfsd
            --package ramdiskd
            --package exfatd
            --package ext4d
            --package fsctl
            --package dmesg
            --package logd
            --package logctl
            --package vdevd
            --package shmd
            --package authd
            --package fifod
            --package udsd
            --package netd
            --package inputd
            --package displayd
            --package tmpfsd
            --package gettyd
            --package sshd
            --package ssh-tools
            --package naos-curl
            --package timesyncd
            --package naos-top
            --package ipc-bench
            --package platformd
            --package pcied
            ${NAOS_PLATFORMD_CARGO_FEATURE_ARGS}
            ${NAOS_PCIED_CARGO_FEATURE_ARGS}
            --target ${NAOS_RUST_TARGET_JSON}
            --target-dir ${NAOS_RUST_TARGET_DIR}
            -Z build-std=std,panic_abort,proc_macro
            -Z json-target-spec
    COMMAND ${CMAKE_COMMAND} -E rm -f
            ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system/naos-vfsd
            ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system/naos-ramdiskd
            ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system/naos-exfatd
    COMMAND ${CMAKE_COMMAND} -E touch ${NAOS_RUST_MAP}
    COMMAND ${CMAKE_COMMAND} -E touch ${NAOS_RUST_BUILD_STAMP}
    DEPENDS ${NAOS_RUST_SOURCES} ${NAOS_RUST_BUILD_HELPER} naos_mimalloc
            ${PROJECT_SOURCE_DIR}/Cargo.lock ${NAOS_RUST_ROOT}/link.ld
    WORKING_DIRECTORY ${NAOS_RUST_ROOT}
    VERBATIM)

# Keep the Cargo invocation attached to one CMake target. Referencing the
# stamp file directly from several recursive Make sub-builds makes each
# sub-build believe it owns the recipe and can launch Cargo concurrently.
add_custom_target(naos_rust_build DEPENDS ${NAOS_RUST_BUILD_STAMP})

add_custom_command(
    OUTPUT ${NAOS_SYMBOLS_INSTALL}
    BYPRODUCTS ${NAOS_SYMBOLS_BINARY}
    COMMAND ${CMAKE_COMMAND} -E env
            "RUSTC=${NAOS_RUSTC_EXECUTABLE}"
            "RUSTC_BOOTSTRAP=1"
            "RUSTFLAGS=-C link-arg=-Wl,--hash-style=gnu -C link-arg=-Wl,-soname,libnaos_symbols.so"
            ${Python3_EXECUTABLE} ${NAOS_RUST_BUILD_HELPER}
            --workspace ${PROJECT_SOURCE_DIR}
            --target-dir ${NAOS_SYMBOLS_TARGET_DIR}
            --fingerprint-file ${NAOS_SYMBOLS_TARGET_DIR}/.naos-rust-input.sha256
            --input-root ${NAOS_RUST_ROOT}/naos-symbols
            --input-root ${NAOS_RUST_ROOT}/naos-sys
            --input-root ${NAOS_SHARED_TARGET_JSON}
            --input-root ${NAOS_RUST_FORK_DIR}/library
            -- ${NAOS_CARGO_EXECUTABLE} build
            --manifest-path ${PROJECT_SOURCE_DIR}/Cargo.toml
            --locked --release --package naos-symbols
            --target ${NAOS_SHARED_TARGET_JSON}
            --target-dir ${NAOS_SYMBOLS_TARGET_DIR}
            -Z build-std=std,panic_abort,proc_macro -Z json-target-spec
    COMMAND ${CMAKE_COMMAND} -E make_directory ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system/lib
    COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_SYMBOLS_BINARY} ${NAOS_SYMBOLS_INSTALL}
    DEPENDS ${NAOS_RUST_SOURCES} ${NAOS_SHARED_TARGET_JSON}
    WORKING_DIRECTORY ${NAOS_RUST_ROOT}
    VERBATIM)
add_custom_target(naos_symbols ALL DEPENDS ${NAOS_SYMBOLS_INSTALL})

add_custom_command(
    OUTPUT ${NAOS_BPF_AGENT_INSTALL}
    BYPRODUCTS ${NAOS_BPF_AGENT_BINARY}
    COMMAND ${CMAKE_COMMAND} -E env
            "RUSTC=${NAOS_RUSTC_EXECUTABLE}"
            "RUSTC_BOOTSTRAP=1"
            "RUSTFLAGS=-C link-arg=-Wl,--hash-style=gnu -C link-arg=-Wl,-soname,libnaos_bpf_agent.so"
            "NAOS_IDL_COMPILER=${NAOS_IDL_COMPILER}"
            "NAOS_PYTHON=${Python3_EXECUTABLE}"
            ${Python3_EXECUTABLE} ${NAOS_RUST_BUILD_HELPER}
            --workspace ${PROJECT_SOURCE_DIR}
            --target-dir ${NAOS_BPF_AGENT_TARGET_DIR}
            --fingerprint-file ${NAOS_BPF_AGENT_TARGET_DIR}/.naos-rust-input.sha256
            --input-root ${NAOS_RUST_ROOT}/naos-bpf-agent
            --input-root ${PROJECT_SOURCE_DIR}/naos/src/usr/bin/bpf_program.cc
            --input-root ${PROJECT_SOURCE_DIR}/naos/src/usr/bin/bpf_program.h
            --input-root ${PROJECT_SOURCE_DIR}/naos/src/usr/bin/bpf_event.h
            --input-root ${PROJECT_SOURCE_DIR}/naos/third_party/rbpf
            --input-root ${PROJECT_SOURCE_DIR}/naos/third_party/libc
            --input-root ${PROJECT_SOURCE_DIR}/idl
            --input-root ${NAOS_SHARED_TARGET_JSON}
            --input-root ${NAOS_RUST_FORK_DIR}/library
            -- ${NAOS_CARGO_EXECUTABLE} build
            --manifest-path ${PROJECT_SOURCE_DIR}/Cargo.toml
            --locked --release --package naos-bpf-agent --features naos-cdylib
            --target ${NAOS_SHARED_TARGET_JSON}
            --target-dir ${NAOS_BPF_AGENT_TARGET_DIR}
            -Z build-std=std,panic_abort,proc_macro -Z json-target-spec
    COMMAND ${CMAKE_COMMAND} -E make_directory ${ROOT_FS_DIR}/lib
    COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_BPF_AGENT_BINARY} ${NAOS_BPF_AGENT_INSTALL}
    DEPENDS ${NAOS_RUST_SOURCES} ${NAOS_SHARED_TARGET_JSON}
    WORKING_DIRECTORY ${NAOS_RUST_ROOT}
    VERBATIM)
add_custom_target(naos_bpf_agent ALL DEPENDS ${NAOS_BPF_AGENT_INSTALL})

# perf and bpf use the symbol service as an ELF startup dependency so the
# loader maps and relocates it before either command enters user code.
foreach(command IN ITEMS perf bpf)
    if(TARGET ${command})
        add_dependencies(${command} naos_symbols)
    endif()
endforeach()

set(DLOPEN_RUST_PLUGIN_ROOT ${PROJECT_SOURCE_DIR}/tests/dynamic_linker/rust-plugin)
set(DLOPEN_RUST_PLUGIN_DIR ${CMAKE_CURRENT_BINARY_DIR}/dlopen-plugin-target)
set(DLOPEN_RUST_PLUGIN ${PROJECT_BINARY_DIR}/test-only/dlopen/dlopen-rust-plugin.so)
add_custom_command(
    OUTPUT ${DLOPEN_RUST_PLUGIN}
    COMMAND ${CMAKE_COMMAND} -E env
            "RUSTC=${NAOS_RUSTC_EXECUTABLE}"
            "RUSTC_BOOTSTRAP=1"
            ${Python3_EXECUTABLE} ${NAOS_RUST_BUILD_HELPER}
            --workspace ${PROJECT_SOURCE_DIR}
            --target-dir ${DLOPEN_RUST_PLUGIN_DIR}
            --fingerprint-file ${DLOPEN_RUST_PLUGIN_DIR}/.naos-rust-input.sha256
            --input-root ${DLOPEN_RUST_PLUGIN_ROOT}
            --input-root ${NAOS_SHARED_TARGET_JSON}
            --input-root ${NAOS_RUST_FORK_DIR}/library
            -- ${NAOS_CARGO_EXECUTABLE} build
            --manifest-path ${DLOPEN_RUST_PLUGIN_ROOT}/Cargo.toml
            --locked --release --target ${NAOS_SHARED_TARGET_JSON}
            --target-dir ${DLOPEN_RUST_PLUGIN_DIR}
            -Z build-std=core,compiler_builtins -Z json-target-spec
    COMMAND ${CMAKE_COMMAND} -E make_directory ${PROJECT_BINARY_DIR}/test-only/dlopen
    COMMAND ${CMAKE_COMMAND} -E copy
            ${DLOPEN_RUST_PLUGIN_DIR}/x86_64-unknown-naos-shared/release/libdlopen_rust_plugin.so
            ${DLOPEN_RUST_PLUGIN}
    DEPENDS ${NAOS_RUST_SOURCES} ${NAOS_SHARED_TARGET_JSON}
            ${DLOPEN_RUST_PLUGIN_ROOT}/Cargo.toml ${DLOPEN_RUST_PLUGIN_ROOT}/src/lib.rs
    WORKING_DIRECTORY ${NAOS_RUST_ROOT}
    VERBATIM)
add_custom_target(dlopen_rust_plugin DEPENDS ${DLOPEN_RUST_PLUGIN})

function(build_naos_loader target_dir output debug_file)
    set(binary ${target_dir}/x86_64-unknown-naos-shared/release/libld_naos.so)
    get_filename_component(output_dir ${output} DIRECTORY)
    get_filename_component(debug_dir ${debug_file} DIRECTORY)
    add_custom_command(
        OUTPUT ${output} ${debug_file}
        BYPRODUCTS ${binary}
        COMMAND ${CMAKE_COMMAND} -E env
                "RUSTC=${NAOS_RUSTC_EXECUTABLE}"
                "RUSTC_BOOTSTRAP=1"
                "RUSTFLAGS=-C link-arg=-Wl,-T,${NAOS_LD_NAOS_LINK_SCRIPT} -C link-arg=$<TARGET_FILE:naos_loader_mimalloc> -C link-arg=-Wl,-Bsymbolic -C link-arg=-Wl,--no-undefined -C link-arg=-Wl,-z,now"
                "NAOS_IDL_COMPILER=${NAOS_IDL_COMPILER}"
                "NAOS_PYTHON=${Python3_EXECUTABLE}"
                ${Python3_EXECUTABLE} ${NAOS_RUST_BUILD_HELPER}
                --workspace ${PROJECT_SOURCE_DIR}
                --target-dir ${target_dir}
                --fingerprint-file ${target_dir}/.naos-rust-input.sha256
                --input-root $<TARGET_FILE:naos_loader_mimalloc>
                --input-root ${NAOS_RUST_ROOT}
                --input-root ${PROJECT_SOURCE_DIR}/idl
                --input-root ${PROJECT_SOURCE_DIR}/doc/examples
                --input-root ${NAOS_RUST_FORK_DIR}/library
                --input-root ${PROJECT_SOURCE_DIR}/naos/third_party/virtio-drivers
                --input-root ${PROJECT_SOURCE_DIR}/naos/third_party/mio
                --input-root ${PROJECT_SOURCE_DIR}/naos/third_party/tokio
                -- ${NAOS_CARGO_EXECUTABLE} build
                --manifest-path ${PROJECT_SOURCE_DIR}/Cargo.toml
                --locked
                --release
                --package ld-naos ${ARGN}
                --config profile.release.strip=false
                --config profile.release.debug=2
                --target ${NAOS_SHARED_TARGET_JSON}
                --target-dir ${target_dir}
                -Z build-std=std,panic_abort,proc_macro
                -Z json-target-spec
        COMMAND ${CMAKE_COMMAND} -E make_directory ${output_dir} ${debug_dir}
        COMMAND ${CMAKE_OBJCOPY} --only-keep-debug ${binary} ${debug_file}
        COMMAND ${CMAKE_OBJCOPY} --strip-all --add-gnu-debuglink=${debug_file} ${binary} ${output}
        DEPENDS ${NAOS_RUST_SOURCES} ${NAOS_SHARED_TARGET_JSON} ${NAOS_LD_NAOS_LINK_SCRIPT}
                naos_loader_mimalloc
        WORKING_DIRECTORY ${NAOS_RUST_ROOT}
        VERBATIM)
endfunction()

build_naos_loader(${NAOS_LD_NAOS_TARGET_DIR} ${NAOS_LD_NAOS_SYSTEM_INSTALL} ${NAOS_LD_NAOS_DEBUG})
# The fault injector is opt-in and never staged to the normal boot tree.
set(DLOPEN_FAULT_LOADER ${PROJECT_BINARY_DIR}/test-only/dlopen/ld-naos)
build_naos_loader(${CMAKE_CURRENT_BINARY_DIR}/fault-loader-cargo-target
                  ${DLOPEN_FAULT_LOADER} ${DLOPEN_FAULT_LOADER}.dbg --features smoke-faults)
add_custom_target(dlopen_fault_loader DEPENDS ${DLOPEN_FAULT_LOADER})
add_custom_command(
    OUTPUT ${NAOS_LD_NAOS_INSTALL}
    COMMAND ${CMAKE_COMMAND} -E make_directory ${ROOT_FS_DIR}/bin
    COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_LD_NAOS_SYSTEM_INSTALL} ${NAOS_LD_NAOS_INSTALL}
    DEPENDS ${NAOS_LD_NAOS_SYSTEM_INSTALL}
    VERBATIM)
add_custom_target(ld-naos ALL DEPENDS ${NAOS_LD_NAOS_INSTALL} ${NAOS_LD_NAOS_DEBUG}
                  ${NAOS_LD_NAOS_SYSTEM_INSTALL})

add_custom_command(
    OUTPUT ${NAOS_VFS_INSTALL}
    COMMAND ${CMAKE_COMMAND} -E make_directory ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system
    COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_VFS_BINARY} ${NAOS_VFS_INSTALL}
    DEPENDS naos_rust_build ${NAOS_VFS_BINARY} ${NAOS_RUST_BUILD_CONFIG}
    VERBATIM)

add_custom_command(
    OUTPUT ${NAOS_RAMDISKD_INSTALL}
    COMMAND ${CMAKE_COMMAND} -E make_directory ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system
    COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_RAMDISKD_BINARY} ${NAOS_RAMDISKD_INSTALL}
    DEPENDS naos_rust_build ${NAOS_RAMDISKD_BINARY} ${NAOS_RUST_BUILD_CONFIG}
    VERBATIM)

add_custom_command(
    OUTPUT ${NAOS_EXFATD_INSTALL}
    COMMAND ${CMAKE_COMMAND} -E make_directory ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system
    COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_EXFATD_BINARY} ${NAOS_EXFATD_INSTALL}
    DEPENDS naos_rust_build ${NAOS_EXFATD_BINARY} ${NAOS_RUST_BUILD_CONFIG}
    VERBATIM)

add_custom_command(
    OUTPUT ${NAOS_EXT4D_INSTALL}
    COMMAND ${CMAKE_COMMAND} -E make_directory ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system
    COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_EXT4D_BINARY} ${NAOS_EXT4D_INSTALL}
    DEPENDS naos_rust_build ${NAOS_EXT4D_BINARY} ${NAOS_RUST_BUILD_CONFIG}
    VERBATIM)

add_custom_command(
    OUTPUT ${NAOS_FSCTL_INSTALL}
    COMMAND ${CMAKE_COMMAND} -E make_directory ${ROOT_FS_DIR}/bin
    COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_FSCTL_BINARY} ${NAOS_FSCTL_INSTALL}
    COMMAND ${CMAKE_COMMAND} -E create_symlink fsctl ${ROOT_FS_DIR}/bin/mount
    COMMAND ${CMAKE_COMMAND} -E create_symlink fsctl ${ROOT_FS_DIR}/bin/umount
    COMMAND ${CMAKE_COMMAND} -E create_symlink fsctl ${ROOT_FS_DIR}/bin/df
    DEPENDS naos_rust_build ${NAOS_FSCTL_BINARY} ${NAOS_RUST_BUILD_CONFIG}
    VERBATIM)

add_custom_command(
    OUTPUT ${NAOS_DMESG_INSTALL}
    COMMAND ${CMAKE_COMMAND} -E make_directory ${ROOT_FS_DIR}/bin
    COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_DMESG_BINARY} ${NAOS_DMESG_INSTALL}
    DEPENDS naos_rust_build ${NAOS_DMESG_BINARY} ${NAOS_RUST_BUILD_CONFIG}
    VERBATIM)

add_custom_command(
    OUTPUT ${NAOS_LOGCTL_INSTALL}
    COMMAND ${CMAKE_COMMAND} -E make_directory ${ROOT_FS_DIR}/bin
    COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_LOGCTL_BINARY} ${NAOS_LOGCTL_INSTALL}
    DEPENDS naos_rust_build ${NAOS_LOGCTL_BINARY} ${NAOS_RUST_BUILD_CONFIG}
    VERBATIM)

add_custom_command(
    OUTPUT ${NAOS_PLATFORMD_INSTALL}
    COMMAND ${CMAKE_COMMAND} -E make_directory ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system
    COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_PLATFORMD_BINARY} ${NAOS_PLATFORMD_INSTALL}
    DEPENDS naos_rust_build ${NAOS_PLATFORMD_BINARY} ${NAOS_RUST_BUILD_CONFIG}
    VERBATIM)

add_custom_command(
    OUTPUT ${NAOS_PCIED_INSTALL}
    COMMAND ${CMAKE_COMMAND} -E make_directory ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system
    COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_PCIED_BINARY} ${NAOS_PCIED_INSTALL}
    DEPENDS naos_rust_build ${NAOS_PCIED_BINARY} ${NAOS_RUST_BUILD_CONFIG}
    VERBATIM)

if(NAOS_PCIED_MSI_ROUTE_SMOKE)
    add_custom_command(
        OUTPUT ${NAOS_EDUD_INSTALL}
        COMMAND ${CMAKE_COMMAND} -E make_directory ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system
        COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_EDUD_BINARY} ${NAOS_EDUD_INSTALL}
        DEPENDS naos_rust_build ${NAOS_EDUD_BINARY} ${NAOS_RUST_BUILD_CONFIG}
        VERBATIM)
    add_custom_target(edud ALL DEPENDS ${NAOS_EDUD_INSTALL})
else()
    # A build tree may be reconfigured from the EDU smoke option back to a
    # production-like build. Do not leave the previous optional boot image
    # available for util/run.py to package in that configuration.
    add_custom_target(edud ALL
        COMMAND ${CMAKE_COMMAND} -E rm -f ${NAOS_EDUD_INSTALL}
        VERBATIM)
endif()

# The early-service file daemon ships on the boot media as its own Multiboot
# module (USERSPACE_FILESYSTEM_ADR §5.1); run.py picks it up from here.
add_custom_target(vfsd ALL DEPENDS ${NAOS_VFS_INSTALL})

add_custom_command(
    OUTPUT ${NAOS_INITD_INSTALL}
    COMMAND ${CMAKE_COMMAND} -E make_directory ${ROOT_FS_DIR}/bin/sys
    COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_INITD_BINARY} ${NAOS_INITD_INSTALL}
    DEPENDS naos_rust_build ${NAOS_INITD_BINARY} ${NAOS_RUST_BUILD_CONFIG}
    VERBATIM)

add_custom_command(
    OUTPUT ${NAOS_CONFIGSET_INSTALL}
    COMMAND ${CMAKE_COMMAND} -E make_directory ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system
    COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_SERVICES_MANIFEST} ${NAOS_CONFIGSET_INSTALL}
    DEPENDS ${NAOS_SERVICES_MANIFEST}
    VERBATIM)
add_custom_command(
    OUTPUT ${NAOS_INITD_CONFIG_HOST}
    COMMAND ${CMAKE_COMMAND} -E env
            "RUSTC=${NAOS_RUSTC_EXECUTABLE}"
            "NAOS_IDL_COMPILER=${NAOS_IDL_COMPILER}"
            "NAOS_PYTHON=${Python3_EXECUTABLE}"
            ${NAOS_CARGO_EXECUTABLE} build --locked --release
            --package initd-config --bin initd-config-host
            --target-dir ${NAOS_INITD_CONFIG_HOST_DIR}
    COMMAND ${CMAKE_COMMAND} -E make_directory ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/host
    COMMAND ${CMAKE_COMMAND} -E copy
            ${NAOS_INITD_CONFIG_HOST_DIR}/release/initd-config-host ${NAOS_INITD_CONFIG_HOST}
    DEPENDS ${NAOS_RUST_SOURCES} ${NAOS_RUST_ROOT}/initd-config/services.toml
    WORKING_DIRECTORY ${PROJECT_SOURCE_DIR}
    VERBATIM)
add_custom_target(initd ALL DEPENDS
                  ${NAOS_INITD_INSTALL} ${NAOS_CONFIGSET_INSTALL} ${NAOS_INITD_CONFIG_HOST})

# The optional volume-manager daemon ships on the boot media as its own
# Multiboot module (VFS ADR §7 item 1); grub.cfg and run.py pick it up from
# here when present.
add_custom_target(ramdiskd ALL DEPENDS ${NAOS_RAMDISKD_INSTALL})

# Both boot variants load ext4d (default rootfsd) and keep exfatd available.
add_custom_target(exfatd ALL DEPENDS ${NAOS_EXFATD_INSTALL})
add_custom_target(ext4d ALL DEPENDS ${NAOS_EXT4D_INSTALL})
add_custom_target(naos-fsctl ALL DEPENDS ${NAOS_FSCTL_INSTALL})
add_custom_target(naos-dmesg ALL DEPENDS ${NAOS_DMESG_INSTALL})
add_custom_target(naos-logctl ALL DEPENDS ${NAOS_LOGCTL_INSTALL})
add_custom_target(platformd ALL DEPENDS ${NAOS_PLATFORMD_INSTALL})
add_custom_target(pcied ALL DEPENDS ${NAOS_PCIED_INSTALL})

add_custom_command(
    OUTPUT ${NAOS_VIRTIOBLKD_INSTALL}
    COMMAND ${CMAKE_COMMAND} -E make_directory ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system
    COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_VIRTIOBLKD_BINARY} ${NAOS_VIRTIOBLKD_INSTALL}
    DEPENDS naos_rust_build ${NAOS_VIRTIOBLKD_BINARY} ${NAOS_RUST_BUILD_CONFIG}
    VERBATIM)
add_custom_target(virtioblkd ALL DEPENDS ${NAOS_VIRTIOBLKD_INSTALL})
add_custom_command(
    OUTPUT ${NAOS_VIRTIOIOD_INSTALL}
    COMMAND ${CMAKE_COMMAND} -E make_directory ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system
    COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_VIRTIOIOD_BINARY} ${NAOS_VIRTIOIOD_INSTALL}
    DEPENDS naos_rust_build ${NAOS_VIRTIOIOD_BINARY} ${NAOS_RUST_BUILD_CONFIG}
    VERBATIM)
add_custom_target(virtioiod ALL DEPENDS ${NAOS_VIRTIOIOD_INSTALL})

if(NAOS_PACKAGE_SMOKE_ENABLED AND NAOS_PCIED_MSI_ROUTE_SMOKE)
    add_custom_command(
        OUTPUT ${NAOS_VIRTIO_BLOCK_SMOKE_INSTALL}
        COMMAND ${CMAKE_COMMAND} -E make_directory ${ROOT_FS_DIR}/bin
        COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_VIRTIO_BLOCK_SMOKE_BINARY} ${NAOS_VIRTIO_BLOCK_SMOKE_INSTALL}
        DEPENDS naos_rust_build ${NAOS_VIRTIO_BLOCK_SMOKE_BINARY} ${NAOS_RUST_BUILD_CONFIG}
        VERBATIM)
    add_custom_target(virtio-block-smoke ALL DEPENDS ${NAOS_VIRTIO_BLOCK_SMOKE_INSTALL})
else()
    add_custom_target(virtio-block-smoke ALL
        COMMAND ${CMAKE_COMMAND} -E rm -f ${NAOS_VIRTIO_BLOCK_SMOKE_INSTALL}
        VERBATIM)
endif()
if(NAOS_PACKAGE_SMOKE_ENABLED AND NAOS_PCIED_MSI_ROUTE_SMOKE)
    add_custom_command(
        OUTPUT ${NAOS_VIRTIO_IO_SMOKE_INSTALL}
        COMMAND ${CMAKE_COMMAND} -E make_directory ${ROOT_FS_DIR}/bin
        COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_VIRTIO_IO_SMOKE_BINARY} ${NAOS_VIRTIO_IO_SMOKE_INSTALL}
        DEPENDS naos_rust_build ${NAOS_VIRTIO_IO_SMOKE_BINARY} ${NAOS_RUST_BUILD_CONFIG}
        VERBATIM)
    add_custom_target(virtio-io-smoke ALL DEPENDS ${NAOS_VIRTIO_IO_SMOKE_INSTALL})
else()
    add_custom_target(virtio-io-smoke ALL
        COMMAND ${CMAKE_COMMAND} -E rm -f ${NAOS_VIRTIO_IO_SMOKE_INSTALL}
        VERBATIM)
endif()

if(NAOS_PACKAGE_SMOKE_ENABLED)
    add_custom_command(
        OUTPUT ${NAOS_RUST_INSTALL}
        COMMAND ${CMAKE_COMMAND} -E make_directory ${ROOT_FS_DIR}/bin
        COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_RUST_BINARY} ${NAOS_RUST_INSTALL}
        DEPENDS naos_rust_build ${NAOS_RUST_BINARY} ${NAOS_RUST_BUILD_CONFIG}
        VERBATIM)
    add_custom_target(naos_rust_smoke ALL DEPENDS ${NAOS_RUST_INSTALL})

    add_library(naos_rust_tls_probe STATIC IMPORTED GLOBAL)
    set_target_properties(naos_rust_tls_probe PROPERTIES IMPORTED_LOCATION ${NAOS_RUST_TLS_PROBE_LIB})
    add_dependencies(naos_rust_tls_probe naos_rust_build)

    add_library(naos_rust_dlopen_probe STATIC IMPORTED GLOBAL)
    set_target_properties(naos_rust_dlopen_probe PROPERTIES IMPORTED_LOCATION ${NAOS_RUST_DLOPEN_PROBE_LIB})
    add_dependencies(naos_rust_dlopen_probe naos_rust_build)

    add_test(
        NAME rust_native_elf_contract_test
        COMMAND ${CMAKE_COMMAND}
                -DIMAGE=${NAOS_RUST_BINARY}
                -DTLS_IMAGE=${NAOS_RUST_BINARY}
                -DMAP=${NAOS_RUST_MAP}
                -P ${PROJECT_SOURCE_DIR}/tests/rust_native_elf_contract.cmake)
endif()


function(add_naos_special_service name binary install_path)
    add_custom_command(
        OUTPUT ${install_path}
        COMMAND ${CMAKE_COMMAND} -E make_directory ${ROOT_FS_DIR}/bin/sys
        COMMAND ${CMAKE_COMMAND} -E copy ${binary} ${install_path}
        DEPENDS naos_rust_build ${binary} ${NAOS_RUST_BUILD_CONFIG}
        VERBATIM)
    add_custom_target(${name} ALL DEPENDS ${install_path})
endfunction()
add_naos_special_service(vdevd ${NAOS_VDEVD_BINARY} ${NAOS_VDEVD_INSTALL})
add_naos_special_service(shmd ${NAOS_SHMD_BINARY} ${NAOS_SHMD_INSTALL})
add_naos_special_service(authd ${NAOS_AUTHD_BINARY} ${NAOS_AUTHD_INSTALL})
add_naos_special_service(fifod ${NAOS_FIFOD_BINARY} ${NAOS_FIFOD_INSTALL})
add_naos_special_service(udsd ${NAOS_UDSD_BINARY} ${NAOS_UDSD_INSTALL})
add_naos_special_service(netd ${NAOS_NETD_BINARY} ${NAOS_NETD_INSTALL})
add_naos_special_service(inputd ${NAOS_INPUTD_BINARY} ${NAOS_INPUTD_INSTALL})
add_naos_special_service(displayd ${NAOS_DISPLAYD_BINARY} ${NAOS_DISPLAYD_INSTALL})
add_naos_special_service(tmpfsd ${NAOS_TMPFSD_BINARY} ${NAOS_TMPFSD_INSTALL})
add_naos_special_service(gettyd ${NAOS_GETTYD_BINARY} ${NAOS_GETTYD_INSTALL})
add_naos_special_service(sshd ${NAOS_SSHD_BINARY} ${NAOS_SSHD_INSTALL})
add_naos_special_service(logd ${NAOS_LOGD_BINARY} ${NAOS_LOGD_INSTALL})
add_naos_special_service(timesyncd ${NAOS_TIMESYNCD_BINARY} ${NAOS_TIMESYNCD_INSTALL})

add_custom_command(
    OUTPUT ${NAOS_TOP_INSTALL}
    COMMAND ${CMAKE_COMMAND} -E make_directory ${ROOT_FS_DIR}/bin
    COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_TOP_BINARY} ${NAOS_TOP_INSTALL}
    COMMAND ${CMAKE_COMMAND} -E create_symlink naos-top ${ROOT_FS_DIR}/bin/top
    COMMAND ${CMAKE_COMMAND} -E create_symlink naos-top ${ROOT_FS_DIR}/bin/mpstat
    COMMAND ${CMAKE_COMMAND} -E create_symlink naos-top ${ROOT_FS_DIR}/bin/vmstat
    COMMAND ${CMAKE_COMMAND} -E create_symlink naos-top ${ROOT_FS_DIR}/bin/slabtop
    COMMAND ${CMAKE_COMMAND} -E create_symlink naos-top ${ROOT_FS_DIR}/bin/svcls
    COMMAND ${CMAKE_COMMAND} -E create_symlink naos-top ${ROOT_FS_DIR}/bin/svctop
    COMMAND ${CMAKE_COMMAND} -E create_symlink naos-top ${ROOT_FS_DIR}/bin/iostat
    COMMAND ${CMAKE_COMMAND} -E create_symlink naos-top ${ROOT_FS_DIR}/bin/iotop
    DEPENDS naos_rust_build ${NAOS_TOP_BINARY} ${NAOS_RUST_BUILD_CONFIG}
    VERBATIM)
add_custom_target(naos-top ALL DEPENDS ${NAOS_TOP_INSTALL})

add_custom_command(
    OUTPUT ${NAOS_PING_INSTALL}
    COMMAND ${CMAKE_COMMAND} -E make_directory ${ROOT_FS_DIR}/bin
    COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_PING_BINARY} ${NAOS_PING_INSTALL}
    DEPENDS naos_rust_build ${NAOS_PING_BINARY} ${NAOS_RUST_BUILD_CONFIG}
    VERBATIM)
add_custom_target(naos-ping ALL DEPENDS ${NAOS_PING_INSTALL})

add_custom_command(
    OUTPUT ${NAOS_NETCTL_INSTALL}
    COMMAND ${CMAKE_COMMAND} -E make_directory ${ROOT_FS_DIR}/bin
    COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_NETCTL_BINARY} ${NAOS_NETCTL_INSTALL}
    DEPENDS naos_rust_build ${NAOS_NETCTL_BINARY} ${NAOS_RUST_BUILD_CONFIG}
    VERBATIM)
add_custom_target(naos-netctl ALL DEPENDS ${NAOS_NETCTL_INSTALL})

add_custom_command(
    OUTPUT ${NAOS_EVTEST_INSTALL}
    COMMAND ${CMAKE_COMMAND} -E make_directory ${ROOT_FS_DIR}/bin
    COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_EVTEST_BINARY} ${NAOS_EVTEST_INSTALL}
    DEPENDS naos_rust_build ${NAOS_EVTEST_BINARY} ${NAOS_RUST_BUILD_CONFIG}
    VERBATIM)
add_custom_target(naos-evtest ALL DEPENDS ${NAOS_EVTEST_INSTALL})

add_custom_command(
    OUTPUT ${NAOS_DISPLAY_SMOKE_INSTALL}
    COMMAND ${CMAKE_COMMAND} -E make_directory ${ROOT_FS_DIR}/bin
    COMMAND ${CMAKE_COMMAND} -E copy ${NAOS_DISPLAY_SMOKE_BINARY} ${NAOS_DISPLAY_SMOKE_INSTALL}
    DEPENDS naos_rust_build ${NAOS_DISPLAY_SMOKE_BINARY} ${NAOS_RUST_BUILD_CONFIG}
    VERBATIM)
add_custom_target(naos-display-smoke ALL DEPENDS ${NAOS_DISPLAY_SMOKE_INSTALL})

foreach(_auth_tool IN ITEMS
    "userctl;${NAOS_USERCTL_BINARY};${NAOS_USERCTL_INSTALL}"
    "passwd;${NAOS_PASSWD_BINARY};${NAOS_PASSWD_INSTALL}"
    "login;${NAOS_LOGIN_BINARY};${NAOS_LOGIN_INSTALL}"
    "su;${NAOS_SU_BINARY};${NAOS_SU_INSTALL}"
    "sudo;${NAOS_SUDO_BINARY};${NAOS_SUDO_INSTALL}"
    "naos-id;${NAOS_NAOS_ID_BINARY};${NAOS_NAOS_ID_INSTALL}"
    "whoami;${NAOS_WHOAMI_BINARY};${NAOS_WHOAMI_INSTALL}"
    "sftp;${NAOS_SFTP_BINARY};${NAOS_SFTP_INSTALL}"
    "scp;${NAOS_SCP_BINARY};${NAOS_SCP_INSTALL}"
    "curl;${NAOS_CURL_BINARY};${NAOS_CURL_INSTALL}"
    "ipc-bench;${NAOS_IPC_BENCH_BINARY};${NAOS_IPC_BENCH_INSTALL}")
    list(GET _auth_tool 0 _tool_name)
    list(GET _auth_tool 1 _tool_bin)
    list(GET _auth_tool 2 _tool_dst)
    add_custom_command(
        OUTPUT ${_tool_dst}
        COMMAND ${CMAKE_COMMAND} -E make_directory ${ROOT_FS_DIR}/bin
        COMMAND ${CMAKE_COMMAND} -E copy ${_tool_bin} ${_tool_dst}
        DEPENDS naos_rust_build ${_tool_bin} ${NAOS_RUST_BUILD_CONFIG}
        VERBATIM)
    add_custom_target(naos-${_tool_name} ALL DEPENDS ${_tool_dst})
endforeach()

include(${CMAKE_CURRENT_SOURCE_DIR}/../coreutils-build.cmake)
