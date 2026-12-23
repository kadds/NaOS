#include "kernel/cmdline.hpp"
#include "freelibcxx/hash_map.hpp"
#include "freelibcxx/iterator.hpp"
#include "freelibcxx/string.hpp"
#include "kernel/common.hpp"
#include "kernel/kernel.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/memory.hpp"
#include "kernel/mm/new.hpp"

KLOG_MODULE(kernel);
namespace cmdline
{
freelibcxx::hash_map<freelibcxx::string, freelibcxx::string> *cmdmap;

void init()
{
    char *cmdline = (char *)memory::pa2va(phy_addr_t::from(kernel_args->command_line));
    cmdmap = memory::New<freelibcxx::hash_map<freelibcxx::string, freelibcxx::string>>(memory::KernelCommonAllocatorV,
                                                                                       memory::KernelCommonAllocatorV);
    KLOG_DEBUG("cmdline address {}. {}", log::hex(cmdline), cmdline);

    const freelibcxx::string ss(memory::KernelCommonAllocatorV, cmdline);
    freelibcxx::const_string_view sv = ss.view();
    const auto arr = sv.split(' ', memory::KernelCommonAllocatorV);
    for (auto item : arr)
    {
        freelibcxx::const_string_view views[2];
        int n = item.split_n<2>('=', views);
        if (n >= 1)
        {
            const freelibcxx::const_string_view value = n >= 2 ? views[1] : freelibcxx::const_string_view();
            cmdmap->insert(views[0].to_string(memory::KernelCommonAllocatorV),
                           value.to_string(memory::KernelCommonAllocatorV));
        }
    }
}

freelibcxx::optional<freelibcxx::string> get(const char *key)
{
    return cmdmap->get(freelibcxx::string::from_cstr(key));
}

bool get_bool(const char *key, bool default_value)
{
    auto value = get(key);
    if (!value.has_value())
    {
        return default_value;
    }
    if (*value == "on" || *value == "true" || *value == "1" || *value == "yes")
        return true;
    if (*value == "off" || *value == "false" || *value == "0" || *value == "no")
        return false;
    return default_value;
}

i64 get_int(const char *key, i64 default_value)
{
    auto value = get(key);
    if (value.has_value())
    {
        return value->view().to_int64().value_or(default_value);
    }
    return default_value;
}

u64 get_uint(const char *key, u64 default_value)
{
    auto value = get(key);
    if (value.has_value())
    {
        return value->view().to_uint64().value_or(default_value);
    }
    return default_value;
}

space_t get_space(const char *key, space_t default_value)
{
    auto value = get(key);
    if (!value.has_value())
    {
        return default_value;
    }
    auto val = value->view();
    auto iter = freelibcxx::find_if(val.begin(), val.end(), [](const char ch) { return !(ch >= '0' && ch <= '9'); });
    auto index = iter.get() - val.begin().get();
    auto numval = val.substr(0, index).to_uint64();
    if (!numval.has_value())
    {
        return default_value;
    }
    size_t num = *numval;

    char c = val.last();

    space_t ret = default_value;
    if (c < 'a')
    {
        c += 'a' - 'A';
    }
    if (c == 'k')
    {
        ret = space_t::from_kib(num);
    }
    else if (c == 'm')
    {
        ret = space_t::from_mib(num);
    }
    else if (c == 'g')
    {
        ret = space_t::from_gib(num);
    }
    return ret;
}

} // namespace cmdline
