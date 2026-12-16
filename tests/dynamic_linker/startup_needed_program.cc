#include <naos/syscall.h>
#include <stdint.h>
#include <stdio.h>

[[gnu::weak]] void *__dso_handle;

extern "C" {
thread_local uint64_t naos_startup_tls = 37;
}
extern "C" int naos_startup_needed_value();

extern "C" __attribute__((visibility("default"))) int naos_startup_main_value() { return 23; }

int main()
{
    const int result = naos_startup_needed_value();
    if (result != 60)
    {
        _s_log("startup-needed smoke: failed\n");
        fputs("startup-needed smoke: failed\n", stdout);
        return 1;
    }
    _s_log("startup-needed smoke: main exports and TLS passed\n");
    fputs("startup-needed smoke: main exports and TLS passed\n", stdout);
    return 0;
}
