set(CMAKE_RUNTIME_OUTPUT_DIRECTORY ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/rfsroot/bin)

add_executable(naos-smoke-suite main.cc mlibc_tls.cc dlopen_smoke.cc image_snapshot.cc
    ${PROJECT_SOURCE_DIR}/tests/dynamic_linker/loader_abi.cc)
set_source_files_properties(main.cc mlibc_tls.cc dlopen_smoke.cc image_snapshot.cc
    ${PROJECT_SOURCE_DIR}/tests/dynamic_linker/loader_abi.cc
    PROPERTIES COMPILE_FLAGS "${CXX_X64} ${NAOS_USER_CXX_FLAGS}")
target_include_directories(naos-smoke-suite PRIVATE
    ${NAOS_SYSTEM_GENERATED_INCLUDE_DIR}
    ${PROJECT_SOURCE_DIR}/naos/include
    ${PROJECT_SOURCE_DIR}/naos/src/usr/rust/naos-sys/include)
if(NAOS_TEST_RAW_CHANNEL_ORPHANS)
    target_compile_definitions(naos-smoke-suite PRIVATE NAOS_TEST_RAW_CHANNEL_ORPHANS=1)
endif()
set_target_properties(naos-smoke-suite PROPERTIES
    LINK_FLAGS "${CXX_X64} ${NAOS_USER_CXX_FLAGS} ${LINKER_X64} ${NAOS_USER_LINK_FLAGS} -Wl,-T,${CMAKE_CURRENT_SOURCE_DIR}/../link.ld")
target_link_options(naos-smoke-suite PRIVATE -Wl,--export-dynamic-symbol=observation_fixture)
target_link_libraries(naos-smoke-suite naos_rust_tls_probe naos_rust_dlopen_probe mlibc crt1)

add_custom_target(naos_smoke_suite ALL DEPENDS
    ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/naos-smoke-suite)

add_custom_command(TARGET naos-smoke-suite POST_BUILD
    COMMAND ${UTIL_STRIP} ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/naos-smoke-suite
            ${DEBUG_OUTPUT_DIRECTORY}/rfsroot/bin/naos-smoke-suite)

set(DLOPEN_SMOKE_PLUGIN ${PROJECT_BINARY_DIR}/test-only/dlopen/dlopen-smoke-plugin.so)
set(DLOPEN_DEPENDENCY_PLUGIN ${PROJECT_BINARY_DIR}/test-only/dlopen/libdlopendep.so)
add_custom_command(
    OUTPUT ${DLOPEN_DEPENDENCY_PLUGIN}
    COMMAND ${CMAKE_COMMAND} -E make_directory ${PROJECT_BINARY_DIR}/test-only/dlopen
    COMMAND ${CMAKE_CXX_COMPILER} -m64 -fPIC -shared -nostdlib -fno-exceptions -fno-rtti
            -Wl,--hash-style=gnu,-z,now,-z,relro,--build-id=sha1,--strip-all
            -Wl,-soname,libdlopendep.so
            ${PROJECT_SOURCE_DIR}/tests/dynamic_linker/plugin_dependency.cc
            -o ${DLOPEN_DEPENDENCY_PLUGIN}
    DEPENDS ${PROJECT_SOURCE_DIR}/tests/dynamic_linker/plugin_dependency.cc
    VERBATIM)
add_custom_target(dlopen_smoke_dependency DEPENDS ${DLOPEN_DEPENDENCY_PLUGIN})
set(DLOPEN_FIXTURES ${PROJECT_BINARY_DIR}/test-only/dlopen)
function(add_dlopen_branch library symbol)
    add_custom_command(
        OUTPUT ${DLOPEN_FIXTURES}/${library}.so
        COMMAND ${CMAKE_CXX_COMPILER} -m64 -fPIC -shared -nostdlib -fno-exceptions -fno-rtti
                -Wl,--hash-style=gnu,-z,now,-z,relro,--build-id=sha1,--strip-all,-soname,${library}.so
                -DBRANCH_NAME=${symbol} ${PROJECT_SOURCE_DIR}/tests/dynamic_linker/plugin_branch.cc
                -L${DLOPEN_FIXTURES} -ldlopendep -o ${DLOPEN_FIXTURES}/${library}.so
        DEPENDS ${PROJECT_SOURCE_DIR}/tests/dynamic_linker/plugin_branch.cc ${DLOPEN_DEPENDENCY_PLUGIN}
        VERBATIM)
endfunction()
add_dlopen_branch(libdlopenlft left_branch)
add_dlopen_branch(libdlopenrgt right_branch)
add_custom_command(
    OUTPUT ${DLOPEN_FIXTURES}/dlopen-diamond.so
    COMMAND ${CMAKE_CXX_COMPILER} -m64 -fPIC -shared -nostdlib -fno-exceptions -fno-rtti
            -Wl,--hash-style=gnu,-z,now,-z,relro,--build-id=sha1,--strip-all
            ${PROJECT_SOURCE_DIR}/tests/dynamic_linker/plugin_diamond.cc
            -L${DLOPEN_FIXTURES} -ldlopenlft -ldlopenrgt -o ${DLOPEN_FIXTURES}/dlopen-diamond.so
    DEPENDS ${PROJECT_SOURCE_DIR}/tests/dynamic_linker/plugin_diamond.cc
            ${DLOPEN_FIXTURES}/libdlopenlft.so ${DLOPEN_FIXTURES}/libdlopenrgt.so
    VERBATIM)
add_custom_command(
    OUTPUT ${DLOPEN_SMOKE_PLUGIN}
    COMMAND ${CMAKE_CXX_COMPILER} -m64 -fPIC -shared -nostdlib -fno-exceptions -fno-rtti
            -Wl,--hash-style=gnu,-z,now,-z,relro,--build-id=sha1,--strip-all
            ${PROJECT_SOURCE_DIR}/tests/dynamic_linker/plugin_fixture.cc
            ${PROJECT_SOURCE_DIR}/tests/dynamic_linker/plugin_tls.cc
            -ftls-model=global-dynamic
            -L${PROJECT_BINARY_DIR}/test-only/dlopen -ldlopendep -o ${DLOPEN_SMOKE_PLUGIN}
    DEPENDS ${PROJECT_SOURCE_DIR}/tests/dynamic_linker/plugin_fixture.cc
            ${PROJECT_SOURCE_DIR}/tests/dynamic_linker/plugin_tls.cc ${DLOPEN_DEPENDENCY_PLUGIN}
    VERBATIM)
add_custom_target(dlopen_smoke_plugin DEPENDS ${DLOPEN_SMOKE_PLUGIN} ${DLOPEN_FIXTURES}/dlopen-diamond.so)
add_dependencies(dlopen_smoke_plugin dlopen_smoke_dependency)
add_dependencies(dlopen_smoke_plugin dlopen_rust_plugin)
add_dependencies(naos_smoke_suite dlopen_smoke_plugin)

# Link the regular CLI sources with a test-only observation point. Neither
# binary is installed in the normal system tree.
foreach(command IN ITEMS perf bpf)
    set(target dlopen-${command})
    if(command STREQUAL "perf")
        set(offline_source ../bin/perf_script.cc ../bin/perf_record.cc)
    else()
        set(offline_source ../bin/bpf_verify.cc ../bin/bpf_program.cc ../bin/bpf_resolve.cc ../bin/bpf_attach_naos.cc)
    endif()
    add_executable(${target} ../bin/symbol_command.cc ../bin/symbol_image.cc symbol_frames.cc ${offline_source})
    set_source_files_properties(../bin/symbol_command.cc ../bin/symbol_image.cc symbol_frames.cc ${offline_source}
        PROPERTIES COMPILE_FLAGS "${CXX_X64} ${NAOS_USER_CXX_FLAGS}")
    target_include_directories(${target} PRIVATE
        ${NAOS_SYSTEM_GENERATED_INCLUDE_DIR}
        ${PROJECT_SOURCE_DIR}/naos/include
        ${PROJECT_SOURCE_DIR}/naos/src/usr/rust/naos-sys/include
        ${PROJECT_SOURCE_DIR}/naos/src/usr/rust/naos-symbols/include)
    set_target_properties(${target} PROPERTIES
        RUNTIME_OUTPUT_DIRECTORY ${DLOPEN_FIXTURES}
        LINK_FLAGS "${CXX_X64} ${NAOS_USER_CXX_FLAGS} ${LINKER_X64} ${NAOS_USER_LINK_FLAGS} -Wl,--wrap=dlclose,-T,${CMAKE_CURRENT_SOURCE_DIR}/../link.ld")
    target_link_libraries(${target} freelibcxx mlibc crt1)
    add_dependencies(naos_smoke_suite ${target})
endforeach()
target_compile_definitions(dlopen-perf PRIVATE NAOS_PERF=1)

set(STARTUP_NEEDED_LIBRARY ${DLOPEN_FIXTURES}/libnaosstart.so)
add_custom_command(
    OUTPUT ${STARTUP_NEEDED_LIBRARY}
    COMMAND ${CMAKE_CXX_COMPILER} -m64 -fPIC -shared -nostdlib -fno-exceptions -fno-rtti
            -ftls-model=global-dynamic
            -Wl,--hash-style=gnu,-z,now,-z,relro,--build-id=sha1,--strip-all
            -Wl,-soname,libnaosstart.so
            ${PROJECT_SOURCE_DIR}/tests/dynamic_linker/startup_needed_library.cc
            -o ${STARTUP_NEEDED_LIBRARY}
    DEPENDS ${PROJECT_SOURCE_DIR}/tests/dynamic_linker/startup_needed_library.cc
    VERBATIM)
add_custom_target(startup_needed_library DEPENDS ${STARTUP_NEEDED_LIBRARY})

add_executable(startup-needed-smoke ${PROJECT_SOURCE_DIR}/tests/dynamic_linker/startup_needed_program.cc)
set_source_files_properties(${PROJECT_SOURCE_DIR}/tests/dynamic_linker/startup_needed_program.cc
    PROPERTIES COMPILE_FLAGS "${CXX_X64} ${NAOS_USER_CXX_FLAGS}")
target_include_directories(startup-needed-smoke PRIVATE ${PROJECT_SOURCE_DIR}/naos/include)
set_target_properties(startup-needed-smoke PROPERTIES
    LINK_FLAGS "${CXX_X64} ${NAOS_USER_CXX_FLAGS} ${LINKER_X64} ${NAOS_USER_LINK_FLAGS} -Wl,--export-dynamic-symbol=naos_startup_main_value,--export-dynamic-symbol=naos_startup_tls -Wl,-T,${CMAKE_CURRENT_SOURCE_DIR}/../link.ld")
target_link_libraries(startup-needed-smoke PRIVATE ${STARTUP_NEEDED_LIBRARY} mlibc crt1)
add_dependencies(startup-needed-smoke startup_needed_library)
add_custom_command(TARGET startup-needed-smoke POST_BUILD
    COMMAND ${UTIL_STRIP} ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/startup-needed-smoke
            ${DEBUG_OUTPUT_DIRECTORY}/rfsroot/bin/startup-needed-smoke
    VERBATIM)
add_dependencies(naos_smoke_suite startup-needed-smoke)
