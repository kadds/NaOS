__thread volatile unsigned int app_tls_initialized = 0x4e414f53;
__thread volatile unsigned int app_tls_zero;

int tls_probe(void)
{
    return app_tls_initialized == 0x4e414f53 && app_tls_zero == 0 ? 0 : 1;
}

void tls_probe_set(unsigned int value)
{
    app_tls_zero = value;
}

int tls_probe_expect(unsigned int value)
{
    return app_tls_initialized == 0x4e414f53 && app_tls_zero == value ? 0 : 1;
}
