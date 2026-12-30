//! Built-in 2D mouse pointer bitmap and ARGB8888 alpha blitter.

pub const DEFAULT_CURSOR_WIDTH: u32 = 16;
pub const DEFAULT_CURSOR_HEIGHT: u32 = 20;
pub const DEFAULT_CURSOR_HOTSPOT_X: i32 = 0;
pub const DEFAULT_CURSOR_HOTSPOT_Y: i32 = 0;

// Classic crisp arrow cursor:
// '.' = transparent, '#' = black outline, 'X' = white fill
const ARROW_PATTERN: [&str; 20] = [
    "#...............",
    "##..............",
    "#X#.............",
    "#XX#............",
    "#XXX#...........",
    "#XXXX#..........",
    "#XXXXX#.........",
    "#XXXXXX#........",
    "#XXXXXXX#.......",
    "#XXXXXXXX#......",
    "#XXXXXXXXX#.....",
    "#XXXXXX#####....",
    "#XXX#XX#........",
    "#XX#.#XX#.......",
    "#X#..#XX#.......",
    "##....#XX#......",
    "#.....#XX#......",
    ".......##.......",
    "................",
    "................",
];

/// Generate the default 16x20 ARGB8888 mouse cursor image (little-endian BGRA).
pub fn default_cursor_argb() -> Vec<u32> {
    let mut pixels = Vec::with_capacity((DEFAULT_CURSOR_WIDTH * DEFAULT_CURSOR_HEIGHT) as usize);
    for row in ARROW_PATTERN {
        for ch in row.bytes() {
            let px = match ch {
                b'#' => 0xFF00_0000, // opaque black outline
                b'X' => 0xFFFF_FFFF, // opaque white fill
                _ => 0x0000_0000,    // transparent
            };
            pixels.push(px);
        }
    }
    pixels
}

/// Convert ARGB8888 `u32` slice to little-endian byte slice for MemoryObject upload.
pub fn cursor_pixels_to_bytes(pixels: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(pixels.len() * 4);
    for &px in pixels {
        out.extend_from_slice(&px.to_le_bytes());
    }
    out
}

/// Porter-Duff source-over blend of a single ARGB8888 pixel onto an XRGB8888 destination pixel.
#[inline]
pub fn blend_argb_over_xrgb(src: u32, dst: u32) -> u32 {
    let a = (src >> 24) & 0xFF;
    if a == 0 {
        return dst;
    }
    if a == 255 {
        return src | 0xFF00_0000;
    }
    let inv_a = 255 - a;
    let sr = (src >> 16) & 0xFF;
    let sg = (src >> 8) & 0xFF;
    let sb = src & 0xFF;
    let dr = (dst >> 16) & 0xFF;
    let dg = (dst >> 8) & 0xFF;
    let db = dst & 0xFF;

    let r = (sr * a + dr * inv_a + 127) / 255;
    let g = (sg * a + dg * inv_a + 127) / 255;
    let b = (sb * a + db * inv_a + 127) / 255;
    0xFF00_0000 | (r << 16) | (g << 8) | b
}

/// Software-composite an ARGB8888 cursor onto an XRGB8888 framebuffer.
#[allow(clippy::too_many_arguments)]
pub fn blit_cursor_argb(
    dst: &mut [u32],
    dst_w: u32,
    dst_h: u32,
    cursor_x: i32,
    cursor_y: i32,
    cursor_w: u32,
    cursor_h: u32,
    hotspot_x: i32,
    hotspot_y: i32,
    cursor_pixels: &[u32],
) {
    let base_x = cursor_x - hotspot_x;
    let base_y = cursor_y - hotspot_y;
    for cy in 0..cursor_h as i32 {
        let dy = base_y + cy;
        if dy < 0 || dy >= dst_h as i32 {
            continue;
        }
        let dst_row = (dy as usize) * (dst_w as usize);
        let src_row = (cy as usize) * (cursor_w as usize);
        for cx in 0..cursor_w as i32 {
            let dx = base_x + cx;
            if dx < 0 || dx >= dst_w as i32 {
                continue;
            }
            let src_idx = src_row + (cx as usize);
            let dst_idx = dst_row + (dx as usize);
            if src_idx < cursor_pixels.len() && dst_idx < dst.len() {
                dst[dst_idx] = blend_argb_over_xrgb(cursor_pixels[src_idx], dst[dst_idx]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_cursor_has_expected_dimensions_and_outline() {
        let pixels = default_cursor_argb();
        assert_eq!(pixels.len(), (DEFAULT_CURSOR_WIDTH * DEFAULT_CURSOR_HEIGHT) as usize);
        assert_eq!(pixels[0], 0xFF00_0000); // top-left tip is black outline
        assert_eq!(pixels[2 * 16 + 1], 0xFFFF_FFFF); // interior is white
        assert_eq!(pixels[15], 0x0000_0000); // top-right is transparent
    }

    #[test]
    fn blit_cursor_clips_at_screen_edges() {
        let mut fb = vec![0xFF10_2030u32; 32 * 32];
        let cursor = default_cursor_argb();
        blit_cursor_argb(&mut fb, 32, 32, 28, 28, 16, 20, 0, 0, &cursor);
        assert_eq!(fb[28 * 32 + 28], 0xFF00_0000);
        assert_eq!(fb[30 * 32 + 29], 0xFFFF_FFFF);
        assert_eq!(fb[0], 0xFF10_2030);
    }
}
