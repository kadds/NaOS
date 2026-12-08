#include "kernel/common.hpp"
#include "kernel/log.hpp"
#include <sys/types.h>

KLOG_MODULE(kernel);

extern "C" void abort() { KLOG_PANIC("abort"); }

extern "C" void __cxa_pure_virtual()
{
    while (1)
        ;
}

void operator delete(void *p, size_t size) { KLOG_INFO("delete {} size {}", log::hex(p), size); }

void operator delete(void *p) { KLOG_INFO("delete {}", log::hex(p)); }
