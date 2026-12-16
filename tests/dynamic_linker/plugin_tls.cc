#include <cstdint>

alignas(65536) thread_local int initialized_tls = 9;
thread_local char uninitialized_tls[32];

extern "C" {
__attribute__((visibility("hidden"))) void *__dso_handle = &__dso_handle;
int __cxa_atexit(void (*)(void *), void *, void *);
int __cxa_thread_atexit_impl(void (*)(void *), void *, void *);
int atexit(void (*)());
void dependency_exit(void *);
}

namespace
{
int *lifetime_counter;
int exit_order;
void (*report_exit)(int);

void nested_exit() { exit_order = exit_order * 10 + 4; }

void plain_exit()
{
    exit_order = exit_order * 10 + 3;
    if (atexit(nested_exit))
        exit_order = -1;
}

struct thread_lifetime
{
    int *counter = nullptr;
    ~thread_lifetime()
    {
        if (counter)
            ++*counter;
    }
};
thread_local thread_lifetime worker;

struct module_lifetime
{
    ~module_lifetime()
    {
        auto *counter = __atomic_load_n(&lifetime_counter, __ATOMIC_ACQUIRE);
        if (counter)
            ++*counter;
        if (report_exit)
            report_exit(exit_order);
    }
};
module_lifetime lifetime;
} // namespace

extern "C" int tls_value(int value, int *destructor_counter)
{
    if (initialized_tls != 9 || uninitialized_tls[0] != 0)
        return -1;
    initialized_tls = value;
    uninitialized_tls[0] = static_cast<char>(value);
    __atomic_store_n(&lifetime_counter, destructor_counter, __ATOMIC_RELEASE);
    worker.counter = destructor_counter;
    return initialized_tls;
}

extern "C" int watch_exit(void (*report)(int))
{
    // Reverse registration order gives worker, dependency, plain, nested,
    // dependency, then the global object's destructor.
    if (__cxa_thread_atexit_impl(dependency_exit, &exit_order, __dso_handle) || tls_value(17, &exit_order) != 17 ||
        __cxa_atexit(dependency_exit, &exit_order, __dso_handle) || atexit(plain_exit))
        return -1;
    report_exit = report;
    return 0;
}
