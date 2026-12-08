#include "kernel/framebuffer.hpp"
#include "freelibcxx/string.hpp"
#include "freelibcxx/unicode.hpp"
#include "kernel/common.hpp"
#include "kernel/common/font/font.hpp"
#include "kernel/common/font/font_16X8.hpp"
#include "kernel/log.hpp"
#include "kernel/mm/kasan.hpp"

KLOG_MODULE(kernel);
namespace fb
{
NAOS_KASAN_NOSAN void framebuffer_backend::commit(u32 row, u32 col, cell_t cell)
{
    u32 *dst = reinterpret_cast<u32 *>(fb_.ptr);
    auto glyph = font_->get_glyph(cell.codepoint);

    dst += (fb_.pitch / sizeof(u32)) * (row * font_height_) + col * font_width_;

    if (unlikely((row + 1) * font_height_ > fb_.height) || (col + 1) * font_width_ > fb_.width)
    {
        KLOG_PANIC("row check fail");
        return;
    }

    if (likely(cell.fg == cell.bg))
    {
        for (u32 i = 0; i < font_height_; i++)
        {
            for (u32 j = 0; j < font_width_; ++j)
                dst[j] = cell.fg;
            dst += fb_.pitch / sizeof(u32);
        }
    }
    else
    {
#if defined(NAOS_KASAN_SHADOW)
        const u64 glyph_bytes =
            glyph.line_bytes == 0 || font_height_ == 0 ? 0 : static_cast<u64>(font_height_ - 1) * glyph.line_bytes + 1;
        if (glyph_bytes != 0)
            memory::kasan::check_if_tracked(glyph.bytes.get(), glyph_bytes, false);
#endif
        for (u32 i = 0; i < font_height_; i++)
        {
            for (u32 j = 0; j < font_width_; j++)
            {
                dst[j] = glyph.hit(j, i) ? cell.fg : cell.bg;
            }
            dst += fb_.pitch / sizeof(u32);
        }
    }
}

NAOS_KASAN_NOSAN bool framebuffer_backend::render_text_row(const cell_t *cells, u32 count, u32 *pixels,
                                                           u64 pixel_capacity) const
{
    if (cells == nullptr || pixels == nullptr || font_width_ == 0 || font_height_ == 0 || count == 0)
        return false;

    const u64 pixel_width = static_cast<u64>(count) * font_width_;
    const u64 required_pixels = pixel_width * font_height_;
    if (required_pixels > pixel_capacity)
        return false;

    for (u32 col = 0; col < count; ++col)
    {
        const auto &cell = cells[col];
        font::glyph glyph{};
        if (cell.fg != cell.bg)
        {
            glyph = font_->get_glyph(cell.codepoint);
#if defined(NAOS_KASAN_SHADOW)
            const u64 glyph_bytes =
                glyph.line_bytes == 0 ? 0 : static_cast<u64>(font_height_ - 1) * glyph.line_bytes + 1;
            if (glyph_bytes != 0)
                memory::kasan::check_if_tracked(glyph.bytes.get(), glyph_bytes, false);
#endif
        }

        for (u32 y = 0; y < font_height_; ++y)
        {
            auto *line = pixels + static_cast<u64>(y) * pixel_width + static_cast<u64>(col) * font_width_;
            if (cell.fg == cell.bg)
            {
                for (u32 x = 0; x < font_width_; ++x)
                    line[x] = cell.fg;
                continue;
            }
            for (u32 x = 0; x < font_width_; ++x)
                line[x] = glyph.hit(x, y) ? cell.fg : cell.bg;
        }
    }
    return true;
}

NAOS_KASAN_NOSAN bool framebuffer_backend::commit_text_row(u32 row, u32 col, u32 count, const u32 *pixels) const
{
    if (pixels == nullptr || font_width_ == 0 || font_height_ == 0 || count == 0)
        return false;

    const u64 pixel_width = static_cast<u64>(count) * font_width_;
    const u64 start_pixel = static_cast<u64>(col) * font_width_;
    const u64 pitch_pixels = fb_.pitch / sizeof(u32);
    const u64 columns = fb_.width / font_width_;
    const u64 rows = fb_.height / font_height_;
    if (row >= rows || col >= columns || count > columns - col || start_pixel + pixel_width > pitch_pixels ||
        start_pixel + pixel_width > fb_.width)
        return false;

    auto *destination = static_cast<u32 *>(fb_.ptr);
    for (u32 y = 0; y < font_height_; ++y)
    {
        const u64 scanline = static_cast<u64>(row) * font_height_ + y;
        memcpy(destination + scanline * pitch_pixels + start_pixel, pixels + static_cast<u64>(y) * pixel_width,
               pixel_width * sizeof(u32));
    }
    return true;
}

NAOS_KASAN_NOSAN void framebuffer_backend::commit_placeholder(u32 row, u32 col, bool show)
{
    u32 *dst = reinterpret_cast<u32 *>(fb_.ptr);

    dst += (fb_.pitch / sizeof(u32)) * (row * font_height_) + col * font_width_;

    if (unlikely((row + 1) * font_height_ > fb_.height) || (col + 1) * font_width_ > fb_.width)
    {
        KLOG_PANIC("row check fail");
        return;
    }

    for (u32 i = 0; i < font_height_; i++)
    {
        for (u32 j = 0; j < font_width_; ++j)
            dst[j] = show ? 0xA0A0A0 : 0x0;
        dst += fb_.pitch / sizeof(u32);
    }
}

} // namespace fb
