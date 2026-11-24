#include "freelibcxx/iterator.hpp"
#include "freelibcxx/string.hpp"
#include "kernel/cmdline.hpp"
#include "kernel/common.hpp"
#include "kernel/kernel.hpp"
#include "kernel/mm/memory.hpp"

namespace cmdline
{
bool early_get(const char *key, char *&out_buf, u64 &len)
{
    const int key_len = strlen(key);
    char *const command_line = static_cast<char *>(memory::pa2va(phy_addr_t::from(kernel_args->command_line)));
    const char *pos = strstr(command_line, key);
    while (pos != nullptr)
    {
        char *const begin = const_cast<char *>(pos) + key_len;
        if (*begin == '=')
        {
            char *cursor = begin + 1;
            while (*cursor != 0 && *cursor != ' ')
                ++cursor;
            len = cursor - begin - 1;
            out_buf = begin + 1;
            return true;
        }
        pos = strstr(pos + key_len, key);
    }
    len = 0;
    return false;
}

bool early_has_flag(const char *key)
{
    char *const command_line = static_cast<char *>(memory::pa2va(phy_addr_t::from(kernel_args->command_line)));
    const u64 key_length = strlen(key);
    char *cursor = command_line;
    while (*cursor != 0)
    {
        while (*cursor == ' ')
            ++cursor;
        char *end = cursor;
        while (*end != 0 && *end != ' ')
            ++end;
        if (static_cast<u64>(end - cursor) == key_length && memcmp(cursor, key, key_length) == 0)
            return true;
        cursor = end;
    }
    return false;
}

space_t early_get_space(const char *key, space_t default_value)
{
    u64 len = 0;
    char *begin = nullptr;
    if (!early_get(key, begin, len) || len == 0)
        return default_value;

    auto value = freelibcxx::const_string_view(begin, len);
    const auto iter =
        freelibcxx::find_if(value.begin(), value.end(), [](const char ch) { return !(ch >= '0' && ch <= '9'); });
    const auto index = iter.get() - value.begin().get();
    const auto number = value.substr(0, index).to_uint64();
    if (!number.has_value())
        return default_value;

    char unit = value.last();
    if (unit < 'a')
        unit += 'a' - 'A';
    if (unit == 'k')
        return space_t::from_kib(*number);
    if (unit == 'm')
        return space_t::from_mib(*number);
    if (unit == 'g')
        return space_t::from_gib(*number);
    return default_value;
}

bool early_get_bool(const char *key, bool default_value)
{
    u64 len = 0;
    char *begin = nullptr;
    if (!early_get(key, begin, len) || len == 0)
        return default_value;
    return (len == 2 && begin[0] == 'o' && begin[1] == 'n') ||
           (len == 4 && begin[0] == 't' && begin[1] == 'r' && begin[2] == 'u' && begin[3] == 'e');
}

int early_get_int(const char *key, int default_value)
{
    u64 len = 0;
    char *begin = nullptr;
    if (!early_get(key, begin, len) || len == 0)
        return default_value;
    return freelibcxx::const_string_view(begin, len).to_int().value_or(default_value);
}

u32 early_get_uint(const char *key, u32 default_value)
{
    u64 len = 0;
    char *begin = nullptr;
    if (!early_get(key, begin, len) || len == 0)
        return default_value;
    return freelibcxx::const_string_view(begin, len).to_uint().value_or(default_value);
}
} // namespace cmdline
