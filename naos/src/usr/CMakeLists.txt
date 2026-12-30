# GCC 15+ libstdc++ enables _GLIBCXX_ASSERTIONS for -g builds and emits a
# hosted __glibcxx_assert_fail reference. NaOS userland is freestanding and
# links without libstdc++, so suppress that header default in this subtree.
add_definitions(-D_GLIBCXX_NO_ASSERTIONS)

add_subdirectory(ttyd)
add_subdirectory(consoled)
add_subdirectory(bin)
add_subdirectory(rust)
if(NAOS_PACKAGE_SMOKE_ENABLED)
    add_subdirectory(smoke)
    set(NAOS_GUEST_SMOKE_TARGETS virtio-block-smoke virtio-io-smoke naos_rust_smoke naos_smoke_suite)
endif()
include(${CMAKE_CURRENT_SOURCE_DIR}/busybox-build.cmake)

add_custom_target(make-rfs-symbol ALL
    COMMAND ${UTIL_LN} ${ROOT_FS_DIR} ${NAOS_COREUTILS_COMMANDS}
    DEPENDS kernel initd ttyd consoled busybox naos_coreutils naos-top vfsd ext4d exfatd platformd pcied edud
            virtioblkd virtioiod vdevd shmd authd fifod udsd netd inputd displayd tmpfsd gettyd sshd logd timesyncd
            naos-fsctl naos-dmesg naos-logctl naos-ping naos-netctl naos-evtest naos-display-smoke
            naos-userctl naos-passwd naos-login naos-su naos-sudo naos-naos-id naos-whoami naos-sftp naos-scp naos-curl
            ld-naos naos_symbols naos_bpf_agent perf bpf free ps poweroff reboot make-kernel-symbol
            ${UTIL_LN} ${NAOS_GUEST_SMOKE_TARGETS}
    WORKING_DIRECTORY ${PROJECT_SOURCE_DIR}
    VERBATIM)

add_custom_target(update-fake-resource ALL
    COMMAND cp -rf ./run/fakeroot/* ${ROOT_FS_DIR}
    COMMAND ${CMAKE_COMMAND} -E make_directory ${ROOT_FS_DIR}/etc
    COMMAND ${CMAKE_COMMAND} -E copy ./run/cfg/virtio-console.toml ${ROOT_FS_DIR}/etc/virtio-console.toml
    COMMAND ${CMAKE_COMMAND} -E rm -f ${ROOT_FS_DIR}/etc/init.sh
            ${ROOT_FS_DIR}/bin/dlopen-smoke-plugin.so
            ${ROOT_FS_DIR}/bin/dlopen-rust-plugin.so
            ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system/lib/libdlopendep.so
    COMMAND ${CMAKE_COMMAND} -E make_directory ${ROOT_FS_DIR}/bin/sys
    COMMAND ${CMAKE_COMMAND} -E make_directory ${ROOT_FS_DIR}/tmp
    COMMAND ${CMAKE_COMMAND} -E touch ${ROOT_FS_DIR}/tmp/.keep
    COMMAND ${CMAKE_COMMAND} -E rm -f
            ${ROOT_FS_DIR}/bin/naos-vfsd
            ${ROOT_FS_DIR}/bin/naos-ramdiskd
            ${ROOT_FS_DIR}/bin/naos-exfatd
            ${ROOT_FS_DIR}/bin/exfatd
            ${ROOT_FS_DIR}/bin/sys/exfatd
    DEPENDS make-rfs-symbol
    WORKING_DIRECTORY ${PROJECT_SOURCE_DIR})

if(NOT NAOS_PACKAGE_SMOKE_ENABLED)
    add_custom_command(TARGET update-fake-resource POST_BUILD
        COMMAND ${CMAKE_COMMAND} -E rm -f
                ${ROOT_FS_DIR}/bin/naos-smoke-suite
                ${ROOT_FS_DIR}/bin/rust-smoke-suite
                ${ROOT_FS_DIR}/bin/startup-needed-smoke
                ${ROOT_FS_DIR}/bin/virtio-block-smoke
                ${ROOT_FS_DIR}/bin/virtio-io-smoke
        VERBATIM)
endif()
