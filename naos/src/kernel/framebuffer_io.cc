#include "kernel/framebuffer.hpp"

#include "freelibcxx/algorithm.hpp"
#include "kernel/common.hpp"
#include "kernel/mm/kasan.hpp"

namespace fb
{
u64 framebuffer_backend::write_bytes(i64 &offset, const byte *data, u64 size) const
{
    if (offset < 0 || static_cast<u64>(offset) >= frame_bytes() || size == 0)
        return 0;

    const u64 available = frame_bytes() - static_cast<u64>(offset);
    const u64 count = freelibcxx::min(size, available);
#if defined(NAOS_KASAN_SHADOW)
    memory::kasan::check_if_tracked(data, count, false);
#endif
    auto *device = static_cast<volatile u8 *>(fb_.ptr) + offset;
    const auto *input = reinterpret_cast<const u8 *>(data);
    for (u64 index = 0; index < count; ++index)
        device[index] = input[index];
    offset += count;
    return count;
}
} // namespace fb
