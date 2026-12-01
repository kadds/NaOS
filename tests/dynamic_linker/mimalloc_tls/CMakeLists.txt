cmake_minimum_required(VERSION 3.18)
project(naos_mimalloc_tls_probe C ASM)

if(NOT DEFINED NAOS_ROOT)
    message(FATAL_ERROR "NAOS_ROOT must name the NaOS source tree")
endif()
get_filename_component(NAOS_ROOT "${NAOS_ROOT}" ABSOLUTE)
set(MIMALLOC_DIR "${NAOS_ROOT}/naos/third_party/mimalloc")
set(RUST_DIR "${NAOS_ROOT}/naos/src/usr/rust")

# Mirrors the NaOS archive source/definition/flag list; -fPIE replaces -fno-pic here.
set(NAOS_MIMALLOC_SOURCES
    ${MIMALLOC_DIR}/src/alloc.c
    ${MIMALLOC_DIR}/src/alloc-aligned.c
    ${MIMALLOC_DIR}/src/arena.c
    ${MIMALLOC_DIR}/src/bitmap.c
    ${MIMALLOC_DIR}/src/heap.c
    ${MIMALLOC_DIR}/src/init.c
    ${MIMALLOC_DIR}/src/libc.c
    ${MIMALLOC_DIR}/src/options.c
    ${MIMALLOC_DIR}/src/os.c
    ${MIMALLOC_DIR}/src/page.c
    ${MIMALLOC_DIR}/src/random.c
    ${MIMALLOC_DIR}/src/segment.c
    ${MIMALLOC_DIR}/src/segment-map.c
    ${MIMALLOC_DIR}/src/stats.c
    ${RUST_DIR}/mimalloc_prim.c
    ${RUST_DIR}/mimalloc_compat.c)

add_library(naos_mimalloc STATIC ${NAOS_MIMALLOC_SOURCES})
target_include_directories(naos_mimalloc BEFORE PRIVATE
    ${RUST_DIR}/mimalloc_compat/include
    ${MIMALLOC_DIR}/include
    ${NAOS_ROOT}/naos/include)
target_compile_definitions(naos_mimalloc PRIVATE
    __wasi__
    MI_NO_GETENV=1
    MI_DEFAULT_DISALLOW_ARENA_ALLOC=1
    MI_DEFAULT_ALLOW_LARGE_OS_PAGES=0
    MI_DEFAULT_RESERVE_HUGE_OS_PAGES=0
    MI_DEFAULT_RESERVE_OS_MEMORY=0
    MI_USE_BUILTIN_THREAD_POINTER=1)
target_compile_options(naos_mimalloc PRIVATE
    -m64 -mcmodel=small -std=c11 -ffreestanding -fno-builtin -fno-common
    -fno-exceptions -fno-stack-protector -fno-asynchronous-unwind-tables -fno-unwind-tables
    -fvisibility=hidden -fPIE -ftls-model=local-exec -U__linux__ -U_LINUX)
set_target_properties(naos_mimalloc PROPERTIES POSITION_INDEPENDENT_CODE OFF)

add_executable(mimalloc_tls_context
    ${CMAKE_CURRENT_SOURCE_DIR}/../mimalloc_tls_context.c
    ${CMAKE_CURRENT_SOURCE_DIR}/mimalloc_tls_context.S)
target_include_directories(mimalloc_tls_context PRIVATE ${MIMALLOC_DIR}/include)
target_compile_options(mimalloc_tls_context PRIVATE
    -fPIE -fno-stack-protector -fno-asynchronous-unwind-tables -ftls-model=local-exec)
# This TLS-symbol-only probe never calls mimalloc; unused NaOS runtime references remain unresolved.
target_link_options(mimalloc_tls_context PRIVATE
    -pie -Wl,-z,text -Wl,-z,now -Wl,--unresolved-symbols=ignore-all
    -Wl,-T,${CMAKE_CURRENT_SOURCE_DIR}/mimalloc_tls_symbols.ld)
target_link_libraries(mimalloc_tls_context PRIVATE naos_mimalloc)
