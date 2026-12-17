set(CMAKE_RUNTIME_OUTPUT_DIRECTORY ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/rfsroot/bin)

# Older build trees may still have these applet names as symlinks to nanobox.
# Remove them before the standalone executable targets link to the same paths.
file(REMOVE
    ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/free
    ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/ps
    ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/poweroff)

set(EXTEND_LDS "")
if(CMAKE_COMPILER_IS_GNUCXX)
    set(EXTEND_LDS "-Wl,-T ${CMAKE_CURRENT_SOURCE_DIR}/../link.ld")
endif()

function(add_naos_command target)
    add_executable(${target} ${ARGN})
    add_dependencies(${target} naos_system_idl)
    target_include_directories(${target} PRIVATE ${NAOS_SYSTEM_GENERATED_INCLUDE_DIR} ${PROJECT_SOURCE_DIR}/naos/include)
    set_source_files_properties(${ARGN} PROPERTIES COMPILE_FLAGS "${CXX_X64} ${NAOS_USER_CXX_FLAGS}")
    set_target_properties(${target} PROPERTIES
        LINK_FLAGS "${CXX_X64} ${NAOS_USER_CXX_FLAGS} ${LINKER_X64} ${NAOS_USER_LINK_FLAGS} ${EXTEND_LDS}")
    target_link_libraries(${target} freelibcxx mlibc crt1)

    add_custom_command(TARGET ${target} POST_BUILD
        COMMAND ${UTIL_STRIP} ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/${target}
                ${DEBUG_OUTPUT_DIRECTORY}/rfsroot/bin/${target}
        VERBATIM)
endfunction()

# These commands use NaOS-owned kernel/service protocols that BusyBox cannot
# implement through procfs or sysinfo. Keep them as single-purpose binaries;
# ordinary command-line utilities come from the configured BusyBox applets.
add_naos_command(free free.cc)
add_naos_command(ps ps.cc)
add_naos_command(poweroff poweroff.cc power_transition_command.cc)
add_naos_command(reboot reboot_main.cc power_transition_command.cc)
add_naos_command(perf symbol_command.cc symbol_image.cc perf_script.cc perf_record.cc)
target_compile_definitions(perf PRIVATE NAOS_PERF=1)
add_naos_command(bpf symbol_command.cc symbol_image.cc bpf_verify.cc bpf_program.cc bpf_resolve.cc bpf_attach_naos.cc)
# Link the installed Rust symbol service as an ELF startup dependency. Its
# producing target is declared in the later Rust subdirectory.
foreach(target IN ITEMS perf bpf)
    target_link_libraries(${target} ${PROJECT_BINARY_DIR}/bin/system/lib/libnaos_symbols.so)
    # ld-naos provides the shared crate's allocator imports through its
    # synthetic runtime module after mapping the executable's startup scope.
    target_link_options(${target} PRIVATE -Wl,--allow-shlib-undefined)
endforeach()
foreach(target IN ITEMS perf bpf)
    target_include_directories(${target} PRIVATE
        ${PROJECT_SOURCE_DIR}/naos/src/usr/rust/naos-sys/include
        ${PROJECT_SOURCE_DIR}/naos/src/usr/rust/naos-symbols/include)
endforeach()
