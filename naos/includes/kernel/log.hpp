#pragma once

#include "freelibcxx/formatter.hpp"
#include "kernel/arch/regs.hpp"
#include "kernel/common.hpp"
#include <atomic>
#include <type_traits>

namespace task
{
struct wait_queue_t;
} // namespace task

namespace log
{
enum class level : u8;
enum class module : u8;

namespace early
{
enum class format_arg_kind : u8
{
    signed_integer,
    unsigned_integer,
    boolean,
    character,
    string,
    pointer,
    unsupported,
};

struct format_arg
{
    format_arg_kind kind;
    u64 value;
    const char *string;
};

bool runtime_started();
[[noreturn]] void halt();
void emit_formatted(level severity, module source, const char *file, u32 line, bool raw, const char *format,
                    u64 format_length, const format_arg *args, u64 arg_count);

template <typename T>
__attribute__((no_sanitize_address)) NAOS_ALWAYS_INLINE format_arg make_format_arg(const T &value) noexcept
{
    using value_type = std::remove_cvref_t<T>;
    if constexpr (std::is_array_v<value_type> &&
                  std::is_same_v<std::remove_cv_t<std::remove_extent_t<value_type>>, char>)
    {
        return {format_arg_kind::string, 0, reinterpret_cast<const char *>(value)};
    }
    else if constexpr (std::is_pointer_v<value_type> &&
                       std::is_same_v<std::remove_cv_t<std::remove_pointer_t<value_type>>, char>)
    {
        return {format_arg_kind::string, 0, reinterpret_cast<const char *>(value)};
    }
    else if constexpr (std::is_same_v<value_type, bool>)
    {
        return {format_arg_kind::boolean, value ? 1UL : 0UL, nullptr};
    }
    else if constexpr (std::is_same_v<value_type, char>)
    {
        return {format_arg_kind::character, static_cast<u8>(value), nullptr};
    }
    else if constexpr (std::is_enum_v<value_type>)
    {
        using underlying_type = std::underlying_type_t<value_type>;
        if constexpr (std::is_signed_v<underlying_type>)
            return {format_arg_kind::signed_integer, static_cast<u64>(static_cast<i64>(value)), nullptr};
        else
            return {format_arg_kind::unsigned_integer, static_cast<u64>(value), nullptr};
    }
    else if constexpr (std::is_integral_v<value_type> && std::is_signed_v<value_type>)
    {
        return {format_arg_kind::signed_integer, static_cast<u64>(static_cast<i64>(value)), nullptr};
    }
    else if constexpr (std::is_integral_v<value_type>)
    {
        return {format_arg_kind::unsigned_integer, static_cast<u64>(value), nullptr};
    }
    else if constexpr (std::is_pointer_v<value_type>)
    {
        return {format_arg_kind::pointer, reinterpret_cast<u64>(value), nullptr};
    }
    else if constexpr (std::is_null_pointer_v<value_type>)
    {
        return {format_arg_kind::pointer, 0, nullptr};
    }
    else
    {
        return {format_arg_kind::unsupported, 0, nullptr};
    }
}

template <typename... Args>
__attribute__((no_sanitize_address)) NAOS_ALWAYS_INLINE void
emit_formatted(level severity, module source, const char *file, u32 line, bool raw,
               freelibcxx::format_string<std::type_identity_t<Args>...> format, const Args &...args)
{
    if constexpr (sizeof...(Args) == 0)
    {
        emit_formatted(severity, source, file, line, raw, format.value, format.length, nullptr, 0);
    }
    else
    {
        const format_arg packed_args[] = {make_format_arg(args)...};
        emit_formatted(severity, source, file, line, raw, format.value, format.length, packed_args, sizeof...(Args));
    }
}
} // namespace early

enum class level : u8
{
    trace,
    debug,
    info,
    warning,
    error,
    panic,
};

constexpr bool record_has_metadata_prefix(level value) noexcept { return value != level::panic; }

enum class module : u8
{
    kernel,
    arch,
    acpi,
    mm,
    task,
    sched,
    ipc,
    fs,
    dev,
    io,
    tty,
    test,
};

enum record_flags : u8
{
    /// The timestamp is a TSC tick delta from early logger initialization.
    early_record = 1 << 0,
    message_truncated = 1 << 1,
    raw_record = 1 << 2,
    file_truncated = 1 << 3,
    unknown_context = 1 << 4,
    nmi_record = 1 << 5,
    user_record = 1 << 6,
    bootstrap_record = 1 << 7,
};

constexpr u16 max_message_length = 512;
constexpr u8 max_file_length = 95;
constexpr u8 max_process_name_length = 12;

struct record_header
{
    u64 sequence = 0;
    // Runtime records use event-clock microseconds; early records use TSC ticks.
    u64 timestamp = 0;
    u32 cpu_id = 0;
    u32 pid = 0;
    u32 tid = 0;
    u32 line = 0;
    u16 message_length = 0;
    u8 level = 0;
    u8 flags = 0;
    u8 module = 0;
    u8 file_length = 0;
};

struct record
{
    record_header header;
    char file[max_file_length + 1]{};
    char process_name[max_process_name_length + 1]{};
    char message[max_message_length + 1]{};
};

struct sink_config
{
    bool enabled = false;
    level minimum = level::info;
    bool color = false;
};

struct configuration
{
    level retention_level = level::info;
    sink_config console{true, level::info, true};
    sink_config serial{true, level::debug, false};
    sink_config dmesg{true, level::info, true};
    bool emergency_serial = true;
};

const char *level_name(level value);
const char *module_name(module value);
bool enabled(level value, module source);
const configuration &config();

void early_init();
void init();
void start_workers();
void flush_sinks();
void drain_sinks(u64 timeout_us = 250'000);
void request_console_flush();
/// Ask a log worker to emit the periodic tickless-clock summary line.
void request_timer_summary();
NoReturn void keep_panic(const regs_t *regs = nullptr);

template <typename T> void *hex(T value)
{
    if constexpr (std::is_pointer_v<T>)
        return reinterpret_cast<void *>(value);
    else
        return reinterpret_cast<void *>(static_cast<uintptr_t>(value));
}

namespace detail
{
void emit_message(level severity, module source, const char *file, u32 line, bool raw, const char *message, u64 length);
void emit_user_message(const char *process_name, const char *file, u32 line, bool raw, const char *message, u64 length);
void emit_nmi_message(module source, const char *file, u32 line, const char *message, u64 length);
void emit_panic_message(module source, const char *file, u32 line, bool raw, const char *message, u64 length,
                        const regs_t *regs);
/// Synchronous, allocation-free formatter for a KASAN fatal report.
/// The callback writes at most capacity bytes and must not retain buffer or context.
using kasan_panic_formatter = u64 (*)(char *buffer, u64 capacity, const void *context) noexcept;
/// Claim fatal ownership, format into the emergency buffer, output, then halt.
NoReturn void kasan_panic(kasan_panic_formatter formatter, const void *context);
/// Emit a static/preformatted message through the same claim-and-halt path.
NoReturn void kasan_panic(const char *message, u64 length);

template <typename... Args>
__attribute__((no_sanitize_address, noinline)) void
emit(level severity, module source, const char *file, u32 line, bool raw,
     freelibcxx::format_string<std::type_identity_t<Args>...> format, const Args &...args)
{
    if (!early::runtime_started())
    {
        early::emit_formatted(severity, source, file, line, raw, format, args...);
        return;
    }

    char message[max_message_length + 1]{};
    const auto result = freelibcxx::format_to(freelibcxx::span<char>(message, max_message_length), format, args...);
    emit_message(severity, source, file, line, raw, message, result.written);
}

template <typename... Args>
__attribute__((no_sanitize_address, noinline)) NoReturn void
panic(module source, const char *file, u32 line, freelibcxx::format_string<std::type_identity_t<Args>...> format,
      const Args &...args)
{
    if (!early::runtime_started())
    {
        early::emit_formatted(level::panic, source, file, line, false, format, args...);
        early::halt();
    }

    char message[max_message_length + 1]{};
    const auto result = freelibcxx::format_to(freelibcxx::span<char>(message, max_message_length), format, args...);
    emit_panic_message(source, file, line, false, message, result.written, nullptr);
    keep_panic();
}

template <typename... Args>
__attribute__((no_sanitize_address, noinline)) NoReturn void
panic_stack(module source, const char *file, u32 line, const regs_t *regs,
            freelibcxx::format_string<std::type_identity_t<Args>...> format, const Args &...args)
{
    if (!early::runtime_started())
    {
        early::emit_formatted(level::panic, source, file, line, false, format, args...);
        early::halt();
    }

    char message[max_message_length + 1]{};
    const auto result = freelibcxx::format_to(freelibcxx::span<char>(message, max_message_length), format, args...);
    emit_panic_message(source, file, line, false, message, result.written, regs);
    keep_panic(regs);
}

template <typename... Args>
__attribute__((no_sanitize_address, noinline)) void raw(module source, const char *file, u32 line,
                                                        freelibcxx::format_string<std::type_identity_t<Args>...> format,
                                                        const Args &...args)
{
    if (!early::runtime_started())
    {
        early::emit_formatted(level::info, source, file, line, true, format, args...);
        return;
    }

    char message[max_message_length + 1]{};
    const auto result = freelibcxx::format_to(freelibcxx::span<char>(message, max_message_length), format, args...);
    emit_message(level::info, source, file, line, true, message, result.written);
}

template <typename... Args>
__attribute__((no_sanitize_address, noinline)) void nmi(module source, const char *file, u32 line,
                                                        freelibcxx::format_string<std::type_identity_t<Args>...> format,
                                                        const Args &...args)
{
    if (!early::runtime_started())
    {
        early::emit_formatted(level::error, source, file, line, false, format, args...);
        return;
    }

    char message[max_message_length + 1]{};
    const auto result = freelibcxx::format_to(freelibcxx::span<char>(message, max_message_length), format, args...);
    emit_nmi_message(source, file, line, message, result.written);
}

template <typename... Args>
__attribute__((no_sanitize_address, noinline)) void
assert_runtime(const char *expression, const char *file, u32 line,
               freelibcxx::format_string<std::type_identity_t<Args>...> format, const Args &...args)
{
    if (!early::runtime_started())
    {
        static constexpr char message[] = "assertion failed during early boot";
        emit_message(level::panic, module::kernel, file, line, false, message, sizeof(message) - 1);
        early::halt();
    }

    char message[max_message_length + 1]{};
    freelibcxx::format_detail::writer output{freelibcxx::span<char>(message, max_message_length)};
    output.put("assertion failed: ");
    output.put(expression);
    output.put(' ');
    const auto result = freelibcxx::format_to(
        freelibcxx::span<char>(message + output.written, max_message_length - output.written), format, args...);
    output.written += result.written;
    raw(module::kernel, file, line, "{}", message);
    panic(module::kernel, file, line, "from assert failed");
}
} // namespace detail

struct read_result
{
    u64 next_cursor = 0;
    u64 written = 0;
    u64 dropped = 0;
};

struct ring_info
{
    u64 oldest_sequence = 0;
    u64 committed_sequence = 0;
    u64 capacity_slots = 0;
    u64 retained_slots = 0;
    u64 total_dropped = 0;
};

/// Read formatted plain-text records from the runtime retention ring starting
/// at `cursor`, advancing `cursor` past each record written into `buffer`.
i64 read_records(u64 &cursor, char *buffer, u64 capacity);
/// Stateless multi-reader scan of the runtime retention ring.
read_result read_records_stateless(u64 cursor, char *buffer, u64 capacity, bool color, level min_level,
                                   bool allow_truncate_first = true);
/// Inspect runtime retention ring bounds and drop counters.
ring_info get_ring_info();
/// Wait queue notified whenever a new runtime log record is committed.
task::wait_queue_t &klog_readers_wait_queue() noexcept;
} // namespace log

#define KLOG_MODULE(name) constexpr ::log::module klog_module = ::log::module::name

#define KLOG_TRACE(...)                                                                                                \
    do                                                                                                                 \
    {                                                                                                                  \
        if (::log::enabled(::log::level::trace, klog_module))                                                          \
            ::log::detail::emit(::log::level::trace, klog_module, __FILE__, __LINE__, false, __VA_ARGS__);             \
    } while (0)

#define KLOG_DEBUG(...)                                                                                                \
    do                                                                                                                 \
    {                                                                                                                  \
        if (::log::enabled(::log::level::debug, klog_module))                                                          \
            ::log::detail::emit(::log::level::debug, klog_module, __FILE__, __LINE__, false, __VA_ARGS__);             \
    } while (0)

#define KLOG_DEBUG_RAW(...)                                                                                            \
    do                                                                                                                 \
    {                                                                                                                  \
        if (::log::enabled(::log::level::debug, klog_module))                                                          \
            ::log::detail::emit(::log::level::debug, klog_module, __FILE__, __LINE__, true, __VA_ARGS__);              \
    } while (0)

#define KLOG_INFO(...)                                                                                                 \
    do                                                                                                                 \
    {                                                                                                                  \
        if (::log::enabled(::log::level::info, klog_module))                                                           \
            ::log::detail::emit(::log::level::info, klog_module, __FILE__, __LINE__, false, __VA_ARGS__);              \
    } while (0)

#define KLOG_WARN(...)                                                                                                 \
    do                                                                                                                 \
    {                                                                                                                  \
        if (::log::enabled(::log::level::warning, klog_module))                                                        \
            ::log::detail::emit(::log::level::warning, klog_module, __FILE__, __LINE__, false, __VA_ARGS__);           \
    } while (0)

#define KLOG_ERROR(...)                                                                                                \
    do                                                                                                                 \
    {                                                                                                                  \
        if (::log::enabled(::log::level::error, klog_module))                                                          \
            ::log::detail::emit(::log::level::error, klog_module, __FILE__, __LINE__, false, __VA_ARGS__);             \
    } while (0)

#define KLOG_PANIC(...) ::log::detail::panic(klog_module, __FILE__, __LINE__, __VA_ARGS__)

#define KLOG_RAW(...)                                                                                                  \
    do                                                                                                                 \
    {                                                                                                                  \
        if (::log::enabled(::log::level::info, klog_module))                                                           \
            ::log::detail::raw(klog_module, __FILE__, __LINE__, __VA_ARGS__);                                          \
    } while (0)

#define KLOG_NMI(...)                                                                                                  \
    do                                                                                                                 \
    {                                                                                                                  \
        if (::log::enabled(::log::level::debug, klog_module))                                                          \
            ::log::detail::nmi(klog_module, __FILE__, __LINE__, __VA_ARGS__);                                          \
    } while (0)

#define KLOG_PANIC_STACK(regs, ...) ::log::detail::panic_stack(klog_module, __FILE__, __LINE__, regs, __VA_ARGS__)

#ifdef _DEBUG
#define kassert(exp, ...)                                                                                              \
    do                                                                                                                 \
    {                                                                                                                  \
        if (unlikely(!(exp)))                                                                                          \
            ::log::detail::assert_runtime(#exp, __FILE__, __LINE__, __VA_ARGS__);                                      \
    } while (0)
#else
// Neither the condition nor diagnostic arguments are evaluated in Release.
// Required work must happen before the assertion, never inside its arguments.
#define kassert(exp, ...) void(0)
#endif

extern "C" NoReturn void panic_once(const char *string);
