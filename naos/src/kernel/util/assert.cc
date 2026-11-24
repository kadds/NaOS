#include "kernel/util/assert.hpp"
#include "kernel/kernel.hpp"
#include "kernel/log.hpp"
KLOG_MODULE(kernel);
namespace freelibcxx
{
void assert_fail(const char *expr, const char *file, int line, const char *msg)
{
    KLOG_PANIC("{} assert fail at {}:{} with {}", expr, file, line, msg);
}
} // namespace freelibcxx

namespace std
{
void __glibcxx_assert_fail(const char *file, int line, const char *function, const char *condition) noexcept
{
    freelibcxx::assert_fail(condition, file, line, function);

    // Keep this implementation non-returning without changing the declaration
    // supplied by the selected standard library headers.
    while (true)
    {
    }
}
} // namespace std
