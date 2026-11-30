# GCC 15+ libstdc++ enables _GLIBCXX_ASSERTIONS for -g builds and emits a
# hosted __glibcxx_assert_fail reference. NaOS userland is freestanding and
# links without libstdc++, so suppress that header default in this subtree.
add_definitions(-D_GLIBCXX_NO_ASSERTIONS)

add_subdirectory(init)
add_subdirectory(ttyd)
add_subdirectory(consoled)
add_subdirectory(bin)
add_subdirectory(rust)
add_subdirectory(smoke)
include(${CMAKE_CURRENT_SOURCE_DIR}/busybox-build.cmake)

add_custom_target(make-rfs-symbol ALL
    COMMAND ${UTIL_LN} ${ROOT_FS_DIR}
    DEPENDS kernel nanobox init ttyd consoled busybox vfsd exfatd platformd pcied edud virtioblkd
            virtio-block-smoke naos_rust_smoke
            naos_smoke_suite reboot make-kernel-symbol ${UTIL_LN}
    WORKING_DIRECTORY ${PROJECT_SOURCE_DIR})

add_custom_target(update-fake-resource ALL
    COMMAND cp -rf ./run/fakeroot/* ${ROOT_FS_DIR}
    COMMAND ${CMAKE_COMMAND} -E make_directory ${ROOT_FS_DIR}/bin/sys
    COMMAND ${CMAKE_COMMAND} -E rm -f
            ${ROOT_FS_DIR}/bin/naos-vfsd
            ${ROOT_FS_DIR}/bin/naos-ramdiskd
            ${ROOT_FS_DIR}/bin/naos-exfatd
            ${ROOT_FS_DIR}/bin/exfatd
            ${ROOT_FS_DIR}/bin/sys/exfatd
    DEPENDS make-rfs-symbol
    WORKING_DIRECTORY ${PROJECT_SOURCE_DIR})
