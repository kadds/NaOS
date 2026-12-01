SECTIONS
{
    __naos_tls_start = ADDR(.tdata);
    __naos_tls_file_end = ADDR(.tdata) + SIZEOF(.tdata);
    __naos_tls_memory_end = ADDR(.tbss) + SIZEOF(.tbss);
    ASSERT(MAX(ALIGNOF(.tdata), ALIGNOF(.tbss)) == 8,
           "pinned mimalloc TLS probe expects p_align=8")
}
INSERT AFTER .tbss;
