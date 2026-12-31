
file(GLOB_RECURSE DIR_SRCS CONFIGURE_DEPENDS *.cc *.cpp *.CC *.CPP)
file(GLOB_RECURSE DIR_SRCS_S CONFIGURE_DEPENDS *.S)

# The disabled configuration must not build the KASAN runtime: it depends on
# shadow-only paging support and allocator metadata, while ordinary call sites
# are already compiled out at their target boundaries.
if(NOT NAOS_KASAN_SHADOW)
    list(REMOVE_ITEM DIR_SRCS "${CMAKE_CURRENT_SOURCE_DIR}/mm/kasan.cc")
endif()
if(NOT NAOS_TEST_KASAN_MEMORY)
    list(REMOVE_ITEM DIR_SRCS "${CMAKE_CURRENT_SOURCE_DIR}/kasan_memory_test.cc")
endif()

if(NAOS_TEST_ACPI_FACS_RESERVATION_COLLISION)
    # Swap the production no-op provider for the boot-test fault fixture.
    list(REMOVE_ITEM DIR_SRCS "${CMAKE_CURRENT_SOURCE_DIR}/arch/acpi/facs_reservation_boot_test_hook_noop.cc")
    list(APPEND DIR_SRCS "${PROJECT_SOURCE_DIR}/tests/acpi_facs_reservation_collision_hook.cc")
endif()

SET(DIR_ALL ${DIR_SRCS} ${DIR_SRCS_S})

set(KERNEL_CXX_FLAGS "-mno-red-zone -fvisibility-inlines-hidden \
    -Wframe-larger-than=1024 -fno-bounds-check \
    -mno-sse -mno-sse2 -mno-avx -fno-omit-frame-pointer \
    -mno-omit-leaf-frame-pointer")

set_source_files_properties(${DIR_SRCS_S} PROPERTIES COMPILE_FLAGS "${ASM_X64}")
set_source_files_properties(${DIR_SRCS} PROPERTIES COMPILE_FLAGS 
  "${KERNEL_CXX_X64} ${FREE_CXX_FLAGS} ${KERNEL_CXX_FLAGS}")

if(NAOS_KASAN_SHADOW)
    # Runtime internals stay uninstrumented to avoid recursive checks on shadow metadata.
    set_source_files_properties(${DIR_SRCS} PROPERTIES COMPILE_OPTIONS "${NAOS_KASAN_KERNEL_INSTRUMENT_FLAGS}")
    set_source_files_properties(${CMAKE_CURRENT_SOURCE_DIR}/mm/kasan.cc
        PROPERTIES COMPILE_OPTIONS "-fno-sanitize=kernel-address")
endif()

# These translation units execute before the kernel image alias is installed,
# or keep references to physical AP trampoline symbols. Keep their code model
# independent from the high-linked kernel body and prevent LTO from importing
# their low-address references into kernel-model functions.
set(NAOS_KERNEL_LARGE_MODEL_SOURCES
    ${CMAKE_CURRENT_SOURCE_DIR}/kernel_bootstrap.cc
    ${CMAKE_CURRENT_SOURCE_DIR}/arch/boot.cc
    ${CMAKE_CURRENT_SOURCE_DIR}/arch/gdt_bootstrap.cc
    ${CMAKE_CURRENT_SOURCE_DIR}/arch/paging_bootstrap.cc
    ${CMAKE_CURRENT_SOURCE_DIR}/arch/smp_bootstrap.cc
    ${CMAKE_CURRENT_SOURCE_DIR}/arch/multiboot/multiboot2.cc)
set_source_files_properties(${NAOS_KERNEL_LARGE_MODEL_SOURCES} PROPERTIES
    COMPILE_OPTIONS "-mcmodel=large;-fno-lto")

# Keep startup-only code out of GCC's KASAN pass. Runtime allocator and page-table
# entry points stay in their instrumented translation units.
set(NAOS_KASAN_EARLY_SOURCES
    ${CMAKE_CURRENT_SOURCE_DIR}/kernel_bootstrap.cc
    ${CMAKE_CURRENT_SOURCE_DIR}/cmdline_bootstrap.cc
    ${CMAKE_CURRENT_SOURCE_DIR}/early_memory.cc
    ${CMAKE_CURRENT_SOURCE_DIR}/arch/boot.cc
    ${CMAKE_CURRENT_SOURCE_DIR}/arch/com_bootstrap.cc
    ${CMAKE_CURRENT_SOURCE_DIR}/arch/cpu_bootstrap.cc
    ${CMAKE_CURRENT_SOURCE_DIR}/arch/gdt_bootstrap.cc
    ${CMAKE_CURRENT_SOURCE_DIR}/arch/paging_bootstrap.cc
    ${CMAKE_CURRENT_SOURCE_DIR}/arch/paging_bootstrap_ops.cc
    ${CMAKE_CURRENT_SOURCE_DIR}/arch/smp_bootstrap.cc
    ${CMAKE_CURRENT_SOURCE_DIR}/arch/tss_bootstrap.cc
    ${CMAKE_CURRENT_SOURCE_DIR}/arch/multiboot/multiboot2.cc
    ${CMAKE_CURRENT_SOURCE_DIR}/kernel.cc
    ${CMAKE_CURRENT_SOURCE_DIR}/arch/arch.cc
    ${CMAKE_CURRENT_SOURCE_DIR}/mm/memblock.cc
    ${CMAKE_CURRENT_SOURCE_DIR}/mm/memory_bootstrap.cc
    ${CMAKE_CURRENT_SOURCE_DIR}/mm/vmemmap.cc
    ${CMAKE_CURRENT_SOURCE_DIR}/log_early.cc)
if(NAOS_KASAN_SHADOW)
    foreach(source IN LISTS NAOS_KASAN_EARLY_SOURCES)
        list(FIND NAOS_KERNEL_LARGE_MODEL_SOURCES ${source} large_model_index)
        if(NOT large_model_index EQUAL -1)
            set(source_options "-mcmodel=large;-fno-lto;-fno-sanitize=kernel-address")
        else()
            set(source_options "-fno-lto;-fno-sanitize=kernel-address")
        endif()
        set_source_files_properties(${source} PROPERTIES COMPILE_OPTIONS "${source_options}")
    endforeach()
endif()

set(CMAKE_RUNTIME_OUTPUT_DIRECTORY ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/system)
add_definitions(-DOS_KERNEL)
add_executable(kernel ${DIR_ALL})
if(NAOS_BOOT_MEMORY_PROFILE)
    set_property(SOURCE ${CMAKE_CURRENT_SOURCE_DIR}/mm/zone.cc
        APPEND PROPERTY COMPILE_DEFINITIONS NAOS_BOOT_MEMORY_PROFILE=1)
endif()
target_include_directories(kernel PRIVATE
    ${PROJECT_SOURCE_DIR}/naos/includes
    ${NAOS_SYSTEM_GENERATED_INCLUDE_DIR}
    ${PROJECT_SOURCE_DIR}/naos/include
)
target_link_libraries(kernel freelibcxx_kernel)
target_link_libraries(kernel naos_ipc_core_kernel)
if(NAOS_KERNEL_CODE_PATCHING AND NOT (CMAKE_BUILD_TYPE STREQUAL "Debug") AND NOT NAOS_KASAN_SHADOW)
    set(NAOS_KERNEL_CODE_PATCHING_EFFECTIVE 1)
else()
    set(NAOS_KERNEL_CODE_PATCHING_EFFECTIVE 0)
endif()
message(STATUS "NaOS kernel code patching: ${NAOS_KERNEL_CODE_PATCHING_EFFECTIVE} (option=${NAOS_KERNEL_CODE_PATCHING}, build_type=${CMAKE_BUILD_TYPE}, kasan=${NAOS_KASAN_SHADOW})")
target_compile_definitions(kernel PRIVATE NAOS_KERNEL_CODE_PATCHING_ENABLED=${NAOS_KERNEL_CODE_PATCHING_EFFECTIVE})
set_source_files_properties(
    ${CMAKE_CURRENT_SOURCE_DIR}/mm/kasan.cc
    PROPERTIES COMPILE_DEFINITIONS "NAOS_KASAN_SHADOW_OFFSET=${NAOS_KASAN_SHADOW_OFFSET}")
if(NAOS_KASAN_SHADOW)
    target_compile_definitions(kernel PRIVATE NAOS_KASAN_SHADOW=1)
    if(NAOS_KASAN_QUARANTINE_BYTES STREQUAL "auto")
        target_compile_definitions(kernel PRIVATE NAOS_KASAN_QUARANTINE_AUTO=1)
    else()
        target_compile_definitions(kernel PRIVATE NAOS_KASAN_QUARANTINE_BYTES=${NAOS_KASAN_QUARANTINE_BYTES})
    endif()
endif()
if(NAOS_TEST_KASAN_MEMORY)
    string(TOUPPER "${NAOS_TEST_KASAN_MEMORY_MODE}" NAOS_TEST_KASAN_MEMORY_MODE_DEFINE)
    set_source_files_properties(
        ${CMAKE_CURRENT_SOURCE_DIR}/kernel_runtime_main.cc
        PROPERTIES COMPILE_DEFINITIONS "NAOS_TEST_KASAN_MEMORY=1")
    set_source_files_properties(
        ${CMAKE_CURRENT_SOURCE_DIR}/kasan_memory_test.cc
        PROPERTIES COMPILE_DEFINITIONS
            "NAOS_TEST_KASAN_MEMORY=1;NAOS_TEST_KASAN_MEMORY_MODE_${NAOS_TEST_KASAN_MEMORY_MODE_DEFINE}=1")
endif()
if(NAOS_TEST_RAW_CHANNEL_ORPHANS)
    target_compile_definitions(kernel PRIVATE NAOS_TEST_RAW_CHANNEL_ORPHANS=1)
endif()
if(NAOS_TEST_ACPI_INIT_CAPABILITY_ROLLBACK)
    target_compile_definitions(kernel PRIVATE NAOS_TEST_ACPI_INIT_CAPABILITY_ROLLBACK=1)
endif()
if(NAOS_TEST_ACPI_GLOBAL_LOCK_WAKE)
    target_compile_definitions(kernel PRIVATE NAOS_TEST_ACPI_GLOBAL_LOCK_WAKE=1)
endif()
if(NAOS_TEST_ACPI_GLOBAL_LOCK_OWNER_EXIT)
    target_compile_definitions(kernel PRIVATE NAOS_TEST_ACPI_GLOBAL_LOCK_OWNER_EXIT=1)
endif()
if(NAOS_TEST_ACPI_GLOBAL_LOCK_RELEASE_FAILURE)
    target_compile_definitions(kernel PRIVATE NAOS_TEST_ACPI_GLOBAL_LOCK_RELEASE_FAILURE=1)
endif()
if(NAOS_TEST_ACPI_GLOBAL_LOCK_SOFTWARE_FALLBACK)
    target_compile_definitions(kernel PRIVATE NAOS_TEST_ACPI_GLOBAL_LOCK_SOFTWARE_FALLBACK=1)
endif()

set(KERNEL_LINK_TAG "-Wl,-T ${CMAKE_CURRENT_SOURCE_DIR}/arch/kernel.ld")
set(NAOS_KASAN_KERNEL_LINK_FLAGS "")
if(NAOS_KASAN_SHADOW AND CMAKE_CXX_COMPILER_ID STREQUAL "GNU")
    # GCC defers its address-instrumentation pass for LTO objects until link.
    # nodefaultlibs in FREE_LINKER_FLAGS keeps the freestanding runtime local.
    set(NAOS_KASAN_KERNEL_LINK_FLAGS
        "-fsanitize=kernel-address -fasan-shadow-offset=${NAOS_KASAN_SHADOW_OFFSET} --param=asan-globals=1 --param=asan-stack=1 --param=asan-use-after-return=1 --param=asan-instrumentation-with-call-threshold=0 -fsanitize-address-use-after-scope")
endif()

set_target_properties(kernel PROPERTIES LINK_FLAGS "${KERNEL_CXX_X64} ${FREE_CXX_FLAGS} ${NAOS_KASAN_KERNEL_LINK_FLAGS} ${KERNEL_CXX_FLAGS} ${LINKER_X64} \
  ${KERNEL_LINK_TAG} ${FREE_LINKER_FLAGS} -Bsymbolic -Wl,--build-id=sha1")

Set(Target ${CMAKE_RUNTIME_OUTPUT_DIRECTORY}/kernel)

Set(To ${DEBUG_OUTPUT_DIRECTORY}/system/kernel)
add_custom_command(TARGET kernel
    POST_BUILD
    COMMAND ${UTIL_EXTRA} ${Target} ${To} i386:x86-64
)
add_custom_target(make-kernel-symbol ALL
    COMMAND ${Python3_EXECUTABLE} ${UTIL_MKSYMBOL}
            --build-dir ${CMAKE_BINARY_DIR}
            --input ${DEBUG_OUTPUT_DIRECTORY}/system/kernel.dbg
            --output ${ROOT_FS_DIR}/data/ksybs
    DEPENDS kernel)
