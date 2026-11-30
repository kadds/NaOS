#include "kernel/log_early.hpp"
#include "kernel/arch/com.hpp"
#include "kernel/arch/klib.hpp"
#include "kernel/early_memory.hpp"
#include <atomic>

namespace log
{
namespace
{
constexpr u64 early_storage_size = 8 * 1024;
constexpr u64 early_slot_count = early_storage_size / sizeof(record) > 0 ? early_storage_size / sizeof(record) : 1;
static_assert(early_slot_count > 0);

record early_ring[early_slot_count]{};
arch::device::com::serial early_serial;
std::atomic<bool> runtime_log_started{false};
u64 early_head = 0;
u64 early_count = 0;
u64 early_sequence = 1;
u64 early_tsc_origin = 0;
bool early_serial_ready = false;

u64 bounded_length(const char *value, u64 limit)
{
    if (value == nullptr)
        return 0;
    u64 length = 0;
    while (length < limit && value[length] != 0)
        ++length;
    return length;
}

void copy_bounded(char *destination, u64 capacity, const char *source, u64 length, bool &truncated)
{
    const u64 copied = length < capacity ? length : capacity;
    if (copied != 0)
        memory::bootstrap::copy(destination, source, copied);
    destination[copied] = 0;
    truncated = copied != length;
}

void record_message(record &item, level severity, module source, const char *file, u32 line, bool raw,
                    const char *message, u64 length)
{
    memory::bootstrap::clear(&item, sizeof(item));
    item.header.sequence = early_sequence++;
    item.header.timestamp = read_tsc_ordered() - early_tsc_origin;
    item.header.line = line;
    item.header.level = static_cast<u8>(severity);
    item.header.module = static_cast<u8>(source);
    item.header.flags = bootstrap_record | early_record | unknown_context | (raw ? raw_record : 0);

    bool truncated = false;
    const u64 file_length = bounded_length(file, max_file_length + 1);
    copy_bounded(item.file, max_file_length, file, file_length, truncated);
    item.header.file_length = static_cast<u8>(bounded_length(item.file, max_file_length));
    if (truncated)
        item.header.flags |= file_truncated;

    const u64 message_length = length < max_message_length ? length : max_message_length;
    if (message_length != 0)
        memory::bootstrap::copy(item.message, message, message_length);
    item.message[message_length] = 0;
    item.header.message_length = static_cast<u16>(message_length);
    if (message_length != length)
        item.header.flags |= message_truncated;
}

void append_record(const record &item)
{
    early_ring[early_head] = item;
    early_head = (early_head + 1) % early_slot_count;
    if (early_count < early_slot_count)
        ++early_count;
}

void write_early_record(const record &item)
{
    if (!early_serial_ready)
        return;

    static constexpr char prefix[] = "[early] ";
    static constexpr char newline[] = "\r\n";
    early::write_serial(prefix, sizeof(prefix) - 1);
    early::write_serial(item.message, item.header.message_length);
    early::write_serial(newline, sizeof(newline) - 1);
}

void append_early_char(char *message, u64 &length, char value)
{
    if (length < max_message_length)
        message[length] = value;
    if (length != ~u64{0})
        ++length;
}

void append_early_text(char *message, u64 &length, const char *text)
{
    if (text == nullptr)
        text = "(null)";
    for (u64 index = 0; text[index] != 0; ++index)
        append_early_char(message, length, text[index]);
}

void append_early_number(char *message, u64 &length, u64 value, u32 base, bool uppercase, u32 width = 0,
                         char padding = ' ')
{
    char digits[sizeof(value) * 8];
    u32 digit_count = 0;
    do
    {
        const u32 digit = static_cast<u32>(value % base);
        digits[digit_count++] = static_cast<char>(digit < 10 ? '0' + digit : (uppercase ? 'A' : 'a') + digit - 10);
        value /= base;
    } while (value != 0);

    while (width > digit_count)
    {
        append_early_char(message, length, padding);
        --width;
    }
    while (digit_count != 0)
        append_early_char(message, length, digits[--digit_count]);
}

void append_early_argument(char *message, u64 &length, const early::format_arg &argument, char spec, u32 width,
                           char padding)
{
    if (argument.kind == early::format_arg_kind::string || spec == 's')
    {
        append_early_text(message, length, argument.string);
        return;
    }
    if (argument.kind == early::format_arg_kind::character || spec == 'c')
    {
        append_early_char(message, length, static_cast<char>(argument.value));
        return;
    }
    if (argument.kind == early::format_arg_kind::boolean)
    {
        append_early_text(message, length, argument.value == 0 ? "false" : "true");
        return;
    }
    if (argument.kind == early::format_arg_kind::unsupported)
    {
        append_early_text(message, length, "<?> ");
        return;
    }

    const bool pointer = argument.kind == early::format_arg_kind::pointer;
    const bool negative = argument.kind == early::format_arg_kind::signed_integer &&
                          static_cast<i64>(argument.value) < 0 && spec != 'x' && spec != 'X' && spec != 'p';
    const u64 magnitude = negative ? u64{0} - argument.value : argument.value;
    const bool hexadecimal = pointer || spec == 'x' || spec == 'X' || spec == 'p';
    const bool uppercase = spec == 'X';
    if (pointer)
        append_early_text(message, length, "0x");
    else if (negative)
        append_early_char(message, length, '-');
    append_early_number(message, length, magnitude, hexadecimal ? 16 : 10, uppercase, width, padding);
}

u64 format_early_message(char *message, const char *format, u64 format_length, const early::format_arg *args,
                         u64 arg_count)
{
    u64 length = 0;
    u64 argument_index = 0;
    for (u64 index = 0; index < format_length; ++index)
    {
        if (format[index] == '{' && index + 1 < format_length && format[index + 1] == '{')
        {
            append_early_char(message, length, '{');
            ++index;
            continue;
        }
        if (format[index] == '}' && index + 1 < format_length && format[index + 1] == '}')
        {
            append_early_char(message, length, '}');
            ++index;
            continue;
        }
        if (format[index] == '{')
        {
            u64 end = index + 1;
            char spec = 0;
            char padding = ' ';
            u32 width = 0;
            if (end < format_length && format[end] == ':')
            {
                ++end;
                if (end < format_length && format[end] == '0')
                {
                    padding = '0';
                    ++end;
                }
                while (end < format_length && format[end] >= '0' && format[end] <= '9')
                {
                    if (width < 128)
                        width = width * 10 + static_cast<u32>(format[end] - '0');
                    ++end;
                }
                if (end < format_length && format[end] != '}')
                    spec = format[end++];
            }
            if (end < format_length && format[end] == '}' && argument_index < arg_count)
            {
                append_early_argument(message, length, args[argument_index++], spec, width, padding);
                index = end;
                continue;
            }
        }
        append_early_char(message, length, format[index]);
    }

    message[length < max_message_length ? length : max_message_length] = 0;
    return length;
}
} // namespace

namespace early
{
void emit_formatted(level severity, module source, const char *file, u32 line, bool raw, const char *format,
                    u64 format_length, const format_arg *args, u64 arg_count)
{
    char message[max_message_length + 1]{};
    const u64 message_length = format_early_message(message, format, format_length, args, arg_count);
    emit(severity, source, file, line, raw, message, message_length);
}

void initialize()
{
    early_tsc_origin = read_tsc_ordered();
    early_serial.bootstrap_init(arch::device::com::base_control_ports[0]);
    early_serial_ready = true;
}

bool runtime_started() { return runtime_log_started.load(std::memory_order_acquire); }

void mark_runtime_started() { runtime_log_started.store(true, std::memory_order_release); }

NAOS_KASAN_NOSAN [[noreturn]] void halt()
{
    __asm__ __volatile__("cli" ::: "memory");
    for (;;)
        __asm__ __volatile__("hlt" ::: "memory");
}

bool enabled(level value) { return static_cast<u8>(value) >= static_cast<u8>(level::info); }

u64 timestamp() { return read_tsc_ordered() - early_tsc_origin; }

void write_serial(const char *data, u64 length)
{
    if (!early_serial_ready)
        return;
    for (u64 index = 0; index < length; ++index)
        (void)early_serial.try_write(static_cast<byte>(data[index]), 1000);
}

void emit(level severity, module source, const char *file, u32 line, bool raw, const char *message, u64 length)
{
    if (raw && (message == nullptr || length == 0))
        return;
    record item{};
    record_message(item, severity, source, file, line, raw, message, length);
    append_record(item);
    write_early_record(item);
}

u64 copy_records(record *destination, u64 capacity)
{
    if (destination == nullptr || capacity == 0 || early_count == 0)
        return 0;

    const u64 copied = early_count < capacity ? early_count : capacity;
    const u64 skipped = early_count - copied;
    const u64 start = (early_head + early_slot_count - early_count + skipped) % early_slot_count;
    for (u64 index = 0; index < copied; ++index)
        destination[index] = early_ring[(start + index) % early_slot_count];
    return copied;
}
} // namespace early

NAOS_KASAN_NOSAN void early_init() { early::initialize(); }

NAOS_KASAN_NOSAN bool enabled(level value, module source)
{
    if (!early::runtime_started())
        return early::enabled(value);
    return enabled_runtime(value, source);
}

namespace detail
{
NAOS_KASAN_NOSAN void emit_message(level severity, module source, const char *file, u32 line, bool raw,
                                   const char *message, u64 length)
{
    if (!early::runtime_started())
    {
        early::emit(severity, source, file, line, raw, message, length);
        return;
    }
    emit_runtime_message(severity, source, file, line, raw, message, length);
}

NAOS_KASAN_NOSAN void emit_user_message(const char *process_name, const char *file, u32 line, bool raw,
                                        const char *message, u64 length)
{
    if (!early::runtime_started())
        return;
    emit_runtime_user_message(process_name, file, line, raw, message, length);
}
} // namespace detail
} // namespace log
