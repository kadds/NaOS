#pragma once
#include "kernel/common.hpp"
#include "kernel/mm/kasan.hpp"
namespace naos::syscall
{
ExportC void *system_call_table[];
using syscall_init_function = void (*)(void);
extern "C" syscall_init_function __syscall_init_start[];
extern "C" syscall_init_function __syscall_init_end[];

void initialize();

#define SYSCALL(idx, name) ::naos::syscall::system_call_table[idx] = ((void *)&(name));
#define BEGIN_SYSCALL                                                                                                  \
    static NAOS_KASAN_NOSAN __attribute__((noinline)) void syscall_init()                                              \
    {
#define END_SYSCALL                                                                                                    \
    }                                                                                                                  \
                                                                                                                       \
    static ::naos::syscall::syscall_init_function syscall_init_ptr Section(".syscall_init")                            \
        __attribute__((__used__)) = &syscall_init;
} // namespace naos::syscall
