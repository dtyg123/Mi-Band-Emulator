use ab_glyph::{Font, FontRef, PxScale};
use std::collections::BTreeMap;

pub const FRAME_WIDTH: usize = 336;
pub const FRAME_HEIGHT: usize = 480;
pub const FRAME_BYTES: usize = FRAME_WIDTH * FRAME_HEIGHT * 3;

/// One text line captured from the firmware's glyph rasteriser.
///
/// `chars` keeps every glyph ever seen on the line, because the guest caches
/// rasterised glyphs and does not call the rasteriser again on scroll. The
/// per-frame scroll offsets (`dx`, `dy`, and per-glyph `offs`) let the display
/// repair redraw the whole line at its real on-screen position.
#[derive(Clone)]
pub struct FontLine {
    pub ox: i16,
    pub oy: i16,
    pub chars: BTreeMap<i16, u32>,
    pub bbox: [i32; 4],
    pub frame: u64,
    pub glyphs: Vec<(u32, i32, i32)>,
    pub dx: i32,
    pub dy: i32,
    pub offs: BTreeMap<i16, (i32, i32)>,
}

#[derive(Clone, Copy, Debug)]
pub struct GlyphCapture {
    pub codepoint: u32,
    pub ox: i16,
    pub oy: i16,
    pub context: u64,
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
    pub pixels: u32,
}

/// Rasterize only the ink box. LVGL already applied the bearings and advance.
pub fn glyph_mask(font: &FontRef<'_>, ch: char, w: usize, h: usize) -> Option<Vec<u8>> {
    let id = font.glyph_id(ch);
    if id.0 == 0 || w == 0 || h == 0 {
        return None;
    }
    let bounds = font.outline_glyph(id.with_scale(128.0))?.px_bounds();
    let scale = PxScale {
        x: 128.0 * w as f32 / bounds.width().max(1.0),
        y: 128.0 * h as f32 / bounds.height().max(1.0),
    };
    let outline = font.outline_glyph(id.with_scale(scale))?;
    let mut mask = vec![0; w * h];
    outline.draw(|x, y, a| {
        if (x as usize) < w && (y as usize) < h {
            mask[y as usize * w + x as usize] = (255.0 * a).round() as u8;
        }
    });
    Some(mask)
}
