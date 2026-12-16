
set(MLIBC ${CMAKE_CURRENT_SOURCE_DIR}/mlibc)

# NaOS's ELF contract rejects IRELATIVE relocations. mlibc enables its
# optional x86-64 strcmp IFUNC whenever the compiler accepts the GNU
# attribute, even though that is broader than NaOS's supported relocation
# subset. Disable the generated build configuration here, without patching the
# upstream mlibc source tree; generic strcmp remains available.
set(NAOS_MLIBC_INTERNAL_CONFIG ${MLIBC}/build/internal-config.h)
set(NAOS_MLIBC_IFUNC_CONFIG ${CMAKE_CURRENT_SOURCE_DIR}/disable_mlibc_ifunc.cmake)
include(${NAOS_MLIBC_IFUNC_CONFIG})

# mlibc is bootstrapped outside this CMake project, but its archive is consumed
# by every NaOS userland target. Track its source tree and keep the external
# Ninja graph in this build graph so an incremental CMake build cannot link an
# archive compiled from stale sysdeps sources.
find_program(NAOS_NINJA_EXECUTABLE NAMES ninja REQUIRED)
find_program(NAOS_MESON_EXECUTABLE NAMES meson REQUIRED)
file(GLOB_RECURSE NAOS_MLIBC_SOURCES CONFIGURE_DEPENDS
  ${MLIBC}/meson.build
  ${MLIBC}/meson_options.txt
  ${MLIBC}/abis/naos/*
  ${MLIBC}/include/*
  ${MLIBC}/options/*
  ${MLIBC}/sysdeps/naos/*
  ${MLIBC}/subprojects/cxxshim/*
  ${MLIBC}/subprojects/freestnd-c-hdrs/*
  ${MLIBC}/subprojects/freestnd-cxx-hdrs/*
  ${MLIBC}/subprojects/frigg/*
  ${NAOS_SYSTEM_IDL_SOURCES}
  ${NAOS_SYSTEM_IDL_FRAGMENT_SOURCES}
)
set(NAOS_MLIBC_STAMP ${CMAKE_CURRENT_BINARY_DIR}/mlibc.stamp)
add_custom_command(
  OUTPUT ${NAOS_MLIBC_STAMP}
  COMMAND ${NAOS_MESON_EXECUTABLE} configure ${MLIBC}/build -Ddefault_library_paths=/bin/sys/lib
  COMMAND ${CMAKE_COMMAND} -DNAOS_MLIBC_INTERNAL_CONFIG=${NAOS_MLIBC_INTERNAL_CONFIG}
          -P ${NAOS_MLIBC_IFUNC_CONFIG}
  COMMAND ${NAOS_NINJA_EXECUTABLE} -C ${MLIBC}/build
  COMMAND ${CMAKE_COMMAND} -E touch ${NAOS_MLIBC_STAMP}
  DEPENDS ${NAOS_MLIBC_SOURCES} ${CMAKE_CURRENT_SOURCE_DIR}/CMakeLists.txt ${NAOS_MLIBC_IFUNC_CONFIG}
  BYPRODUCTS
    ${MLIBC}/build/libc.a
    ${MLIBC}/build/libm.a
    ${MLIBC}/build/sysdeps/naos/crt1.o
  USES_TERMINAL
  VERBATIM
)
add_custom_target(naos_mlibc_build DEPENDS ${NAOS_MLIBC_STAMP})

add_library(mlibc STATIC IMPORTED GLOBAL)

set_target_properties(mlibc PROPERTIES IMPORTED_LOCATION ${MLIBC}/build/libc.a)
add_dependencies(mlibc naos_mlibc_build)

target_include_directories(mlibc SYSTEM INTERFACE 
  ${MLIBC}/build
  ${NAOS_SYSTEM_GENERATED_INCLUDE_DIR}
  ${MLIBC}/sysdeps/naos/include 
  ${MLIBC}/options/posix/include 
  ${MLIBC}/options/bsd/include 
  ${MLIBC}/options/ansi/include
  ${MLIBC}/options/elf/include
  ${MLIBC}/options/lsb/include
  ${MLIBC}/options/internal/include
)

target_include_directories(mlibc SYSTEM INTERFACE ${MLIBC}/subprojects/frigg/include)
# target_link_directories(mlibc PRIVATE ${CMAKE_SOURCE_DIR}/naos/libc/mlibc/build/)

add_library(mlibc_m STATIC IMPORTED GLOBAL)
set_target_properties(mlibc_m PROPERTIES IMPORTED_LOCATION ${MLIBC}/build/libm.a)
add_dependencies(mlibc_m naos_mlibc_build)

add_library(crt1 OBJECT IMPORTED GLOBAL)
set(NAOS_CRT1_OBJECT ${CMAKE_CURRENT_BINARY_DIR}/crt1.o)
set(NAOS_CRT1_SOURCE ${PROJECT_SOURCE_DIR}/naos/src/usr/crt1.S)
add_custom_command(
  OUTPUT ${NAOS_CRT1_OBJECT}
  COMMAND ${CMAKE_C_COMPILER} -m64 -fPIE -c ${NAOS_CRT1_SOURCE} -o ${NAOS_CRT1_OBJECT}
  DEPENDS ${NAOS_CRT1_SOURCE}
  VERBATIM
)
add_custom_target(naos_crt1_build DEPENDS ${NAOS_CRT1_OBJECT})
set_target_properties(crt1 PROPERTIES IMPORTED_OBJECTS ${NAOS_CRT1_OBJECT})
add_dependencies(crt1 naos_crt1_build)
set(NAOS_CRT1_OBJECT ${NAOS_CRT1_OBJECT} PARENT_SCOPE)
