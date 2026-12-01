SECTIONS
{
    __naos_tls_start = ADDR(.tdata);
    __naos_tls_file_end = ADDR(.tdata) + SIZEOF(.tdata);
    __naos_tls_memory_end = ADDR(.tbss) + SIZEOF(.tbss);
    ASSERT(MAX(ALIGNOF(.tdata), ALIGNOF(.tbss)) == 4,
           "TLS probe expects a 4-byte PT_TLS alignment")
}
INSERT AFTER .tbss;
