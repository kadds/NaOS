#pragma once
#include "kernel/log.hpp"
#include "kernel/mm/kasan.hpp"

namespace log::early
{
NAOS_KASAN_NOSAN void initialize();
NAOS_KASAN_NOSAN bool runtime_started();
NAOS_KASAN_NOSAN void mark_runtime_started();
NAOS_KASAN_NOSAN [[noreturn]] void halt();
NAOS_KASAN_NOSAN bool enabled(level value);
NAOS_KASAN_NOSAN void emit(level severity, module source, const char *file, u32 line, bool raw, const char *message,
                           u64 length);
NAOS_KASAN_NOSAN u64 copy_records(record *destination, u64 capacity);
NAOS_KASAN_NOSAN void write_serial(const char *data, u64 length);
NAOS_KASAN_NOSAN u64 timestamp();
} // namespace log::early

namespace log
{
bool enabled_runtime(level value, module source);
namespace detail
{
void emit_runtime_message(level severity, module source, const char *file, u32 line, bool raw, const char *message,
                          u64 length);
void emit_runtime_user_message(const char *process_name, const char *file, u32 line, bool raw, const char *message,
                               u64 length);
} // namespace detail
} // namespace log
