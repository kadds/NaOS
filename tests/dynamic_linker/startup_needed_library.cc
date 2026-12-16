#include <stdint.h>

extern "C" int naos_startup_main_value();
extern "C" thread_local uint64_t naos_startup_tls;

extern "C" int naos_startup_needed_value() { return naos_startup_main_value() + static_cast<int>(naos_startup_tls); }
