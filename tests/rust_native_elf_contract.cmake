find_program(NAOS_READELF readelf REQUIRED)

execute_process(COMMAND ${NAOS_READELF} -h ${IMAGE}
                OUTPUT_VARIABLE ELF_HEADER
                RESULT_VARIABLE ELF_HEADER_STATUS)
if(NOT ELF_HEADER_STATUS EQUAL 0 OR NOT ELF_HEADER MATCHES "Type:[ \\t]+DYN")
    message(FATAL_ERROR "Rust native executable is not ET_DYN: ${IMAGE}")
endif()

execute_process(COMMAND ${NAOS_READELF} -lW ${IMAGE}
                OUTPUT_VARIABLE ELF_PROGRAM_HEADERS
                RESULT_VARIABLE ELF_PROGRAM_HEADERS_STATUS)
string(REGEX MATCHALL "INTERP[ \\t]+" ELF_INTERP_SEGMENTS "${ELF_PROGRAM_HEADERS}")
list(LENGTH ELF_INTERP_SEGMENTS ELF_INTERP_COUNT)
if(NOT ELF_PROGRAM_HEADERS_STATUS EQUAL 0 OR NOT ELF_INTERP_COUNT EQUAL 1 OR
   NOT ELF_PROGRAM_HEADERS MATCHES "Requesting program interpreter: /bin/ld-naos")
    message(FATAL_ERROR "Rust native executable does not use the NaOS interpreter: ${IMAGE}")
endif()

execute_process(COMMAND ${NAOS_READELF} -dW ${IMAGE}
                OUTPUT_VARIABLE ELF_DYNAMIC
                RESULT_VARIABLE ELF_DYNAMIC_STATUS)
if(NOT ELF_DYNAMIC_STATUS EQUAL 0 OR NOT ELF_DYNAMIC MATCHES "Dynamic section" OR
   ELF_DYNAMIC MATCHES "\\(NEEDED\\)")
    message(FATAL_ERROR "Rust native executable must have a dynamic table without DT_NEEDED libraries")
endif()

execute_process(COMMAND ${NAOS_READELF} -W --dyn-syms ${IMAGE}
                OUTPUT_VARIABLE ELF_SYMBOLS
                RESULT_VARIABLE ELF_SYMBOLS_STATUS)
string(REPLACE "\n" ";" ELF_SYMBOL_LINES "${ELF_SYMBOLS}")
foreach(ELF_SYMBOL_LINE IN LISTS ELF_SYMBOL_LINES)
    if(ELF_SYMBOL_LINE MATCHES " UND +[^ ]")
        set(ELF_HAS_UNRESOLVED_DYNAMIC_IMPORT TRUE)
    endif()
endforeach()
if(NOT ELF_SYMBOLS_STATUS EQUAL 0 OR ELF_HAS_UNRESOLVED_DYNAMIC_IMPORT)
    message(FATAL_ERROR "Rust native executable has unresolved dynamic imports")
endif()

file(READ ${MAP} LINK_MAP)
if(LINK_MAP MATCHES "mlibc|crt1|libstdc")
    message(FATAL_ERROR "Rust native link map contains a compatibility runtime")
endif()

if(DEFINED TLS_IMAGE)
    execute_process(COMMAND ${NAOS_READELF} -l ${TLS_IMAGE}
                    OUTPUT_VARIABLE TLS_PROGRAM_HEADERS
                    RESULT_VARIABLE TLS_PROGRAM_HEADERS_STATUS)
    if(NOT TLS_PROGRAM_HEADERS_STATUS EQUAL 0 OR NOT TLS_PROGRAM_HEADERS MATCHES "TLS")
        message(FATAL_ERROR "Rust TLS smoke has no PT_TLS segment: ${TLS_IMAGE}")
    endif()
endif()
