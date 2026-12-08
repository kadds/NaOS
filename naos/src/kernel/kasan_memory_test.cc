#include "kernel/common.hpp"
#include "kernel/log_early.hpp"

KLOG_MODULE(kernel);

namespace kernel
{
__attribute__((noinline)) void run_kasan_memory_negative_test()
{
#if defined(NAOS_TEST_KASAN_MEMORY_MODE_STRCPY_WRITE)
    static constexpr char trigger[] = "KASAN TEST trigger mode=strcpy_write\n";
    log::early::write_serial(trigger, sizeof(trigger) - 1);
    char destination[4]{};
    const char source[] = {'n', 'a', 'o', 's', '\0'};
    strcpy(destination, source);
    __asm__ __volatile__("" : : "r"(destination) : "memory");
#elif defined(NAOS_TEST_KASAN_MEMORY_MODE_STRSTR_READ)
    static constexpr char trigger[] = "KASAN TEST trigger mode=strstr_read\n";
    log::early::write_serial(trigger, sizeof(trigger) - 1);
    const char haystack[4] = {'n', 'a', 'o', 's'};
    const char needle[] = {'x', '\0'};
    const auto *match = strstr(haystack, needle);
    __asm__ __volatile__("" : : "r"(match) : "memory");
#elif defined(NAOS_TEST_KASAN_MEMORY_MODE_MEMCPY_READ)
    static constexpr char trigger[] = "KASAN TEST trigger mode=memcpy_read\n";
    log::early::write_serial(trigger, sizeof(trigger) - 1);
    const char source[4] = {'n', 'a', 'o', 's'};
    char destination[5]{};
    volatile size_t copy_size = sizeof(source) + 1;
    memcpy(destination, source, copy_size);
    __asm__ __volatile__("" : : "r"(destination) : "memory");
#elif defined(NAOS_TEST_KASAN_MEMORY_MODE_MEMCPY_WRITE)
    static constexpr char trigger[] = "KASAN TEST trigger mode=memcpy_write\n";
    log::early::write_serial(trigger, sizeof(trigger) - 1);
    const char source[5] = {'n', 'a', 'o', 's', '\0'};
    char destination[4]{};
    volatile size_t copy_size = sizeof(source);
    memcpy(destination, source, copy_size);
    __asm__ __volatile__("" : : "r"(destination) : "memory");
#else
#error "NAOS_TEST_KASAN_MEMORY requires a supported test mode"
#endif
}
} // namespace kernel
