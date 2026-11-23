use cosmic_text::{Attrs, Buffer, Family, FontSystem, Metrics, Shaping, SwashCache, SwashContent};

use crate::color::Color;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }

    pub fn right(&self) -> i32 {
        self.x + self.w
    }

    pub fn bottom(&self) -> i32 {
        self.y + self.h
    }

    pub fn intersect(&self, other: &Rect) -> Rect {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let r = self.right().min(other.right());
        let b = self.bottom().min(other.bottom());
        Rect::new(x, y, (r - x).max(0), (b - y).max(0))
    }

    pub fn union(&self, other: &Rect) -> Rect {
        if self.is_empty() {
            return *other;
        }
        if other.is_empty() {
            return *self;
        }
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let r = self.right().max(other.right());
        let b = self.bottom().max(other.bottom());
        Rect::new(x, y, r - x, b - y)
    }
}

pub fn union_opt(a: Option<Rect>, b: Rect) -> Option<Rect> {
    if b.is_empty() {
        return a;
    }
    Some(a.map_or(b, |a| a.union(&b)))
}

/// A premultiplied ARGB8888 image, laid out exactly like a `wl_shm` buffer.
pub struct Canvas {
    pub width: i32,
    pub height: i32,
    pub pixels: Vec<u32>,
}

impl Canvas {
    pub fn new(width: i32, height: i32) -> Self {
        let len = width.max(0) as usize * height.max(0) as usize;
        Self {
            width,
            height,
            pixels: vec![0; len],
        }
    }

    pub fn bounds(&self) -> Rect {
        Rect::new(0, 0, self.width, self.height)
    }

    pub fn fill(&mut self, rect: Rect, color: Color, clip: Rect) {
        let r = rect.intersect(&clip).intersect(&self.bounds());
        if r.is_empty() || color.a == 0 {
            return;
        }
        let src = color.premultiplied();
        let w = self.width as usize;
        for y in r.y..r.bottom() {
            let row = &mut self.pixels
                [y as usize * w + r.x as usize..y as usize * w + r.right() as usize];
            if color.a == 255 {
                row.fill(src);
            } else {
                for px in row {
                    *px = blend(*px, src, 255);
                }
            }
        }
    }

    /// Copies `rect` into `dst`, a mapped `wl_shm` buffer of the same size.
    pub fn copy_to(&self, dst: &mut [u8], rect: Rect) {
        let r = rect.intersect(&self.bounds());
        if r.is_empty() {
            return;
        }
        let w = self.width as usize;
        for y in r.y as usize..r.bottom() as usize {
            let start = y * w + r.x as usize;
            let end = y * w + r.right() as usize;
            let src = &self.pixels[start..end];
            let out = &mut dst[start * 4..end * 4];
            for (chunk, px) in out.chunks_exact_mut(4).zip(src) {
                chunk.copy_from_slice(&px.to_le_bytes());
            }
        }
    }
}

/// Source-over blend of premultiplied `src`, scaled by `coverage`.
#[inline]
fn blend(dst: u32, src: u32, coverage: u32) -> u32 {
    let mul = |c: u32, m: u32| (c * m + 127) / 255;
    let sa = mul(src >> 24, coverage);
    if sa == 0 {
        return dst;
    }
    let inv = 255 - sa;
    let ch = |shift: u32| {
        let s = mul((src >> shift) & 0xff, coverage);
        let d = (dst >> shift) & 0xff;
        (s + mul(d, inv)).min(255)
    };
    (ch(24).max(sa) << 24) | (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

/// One line of shaped text at a fixed physical pixel size.
pub struct Text {
    buffer: Buffer,
    pub content: String,
    pub width: i32,
    pub height: i32,
}

impl Text {
    pub fn new(fonts: &mut FontSystem, family: &str, px: f32) -> Self {
        let px = px.max(1.0);
        let mut buffer = Buffer::new(fonts, Metrics::new(px, (px * 1.3).ceil()));
        buffer.set_size(None, None);
        let mut text = Self {
            buffer,
            content: String::new(),
            width: 0,
            height: 0,
        };
        text.shape(fonts, family);
        text
    }

    /// Returns whether the text changed.
    pub fn set(&mut self, fonts: &mut FontSystem, family: &str, content: &str) -> bool {
        if self.content == content {
            return false;
        }
        self.content.clear();
        self.content.push_str(content);
        self.shape(fonts, family);
        true
    }

    fn shape(&mut self, fonts: &mut FontSystem, family: &str) {
        let attrs = Attrs::new().family(Family::Name(family));
        self.buffer
            .set_text(&self.content, &attrs, Shaping::Advanced, None);
        self.buffer.shape_until_scroll(fonts, false);
        let mut width = 0.0f32;
        for run in self.buffer.layout_runs() {
            width = width.max(run.line_w);
        }
        self.width = width.ceil() as i32;
        self.height = self.buffer.metrics().line_height.ceil() as i32;
    }

    /// Horizontal advance of `content` laid out with this text's size.
    pub fn advance_of(fonts: &mut FontSystem, family: &str, px: f32, content: &str) -> f32 {
        let mut t = Text::new(fonts, family, px);
        t.set(fonts, family, content);
        t.width as f32
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &self,
        canvas: &mut Canvas,
        fonts: &mut FontSystem,
        cache: &mut SwashCache,
        x: i32,
        y: i32,
        color: Color,
        clip: Rect,
    ) {
        if self.content.is_empty() {
            return;
        }
        let clip = clip.intersect(&canvas.bounds());
        if clip
            .intersect(&Rect::new(x, y, self.width, self.height))
            .is_empty()
        {
            return;
        }
        let src = color.premultiplied();
        let w = canvas.width as usize;
        for run in self.buffer.layout_runs() {
            for glyph in run.glyphs {
                let phys = glyph.physical((x as f32, y as f32 + run.line_y), 1.0);
                let Some(image) = cache.get_image(fonts, phys.cache_key) else {
                    continue;
                };
                let gx = phys.x + image.placement.left;
                let gy = phys.y - image.placement.top;
                let gw = image.placement.width as i32;
                let gh = image.placement.height as i32;
                let area = Rect::new(gx, gy, gw, gh).intersect(&clip);
                if area.is_empty() {
                    continue;
                }
                for py in area.y..area.bottom() {
                    let sy = (py - gy) as usize;
                    for px in area.x..area.right() {
                        let sx = (px - gx) as usize;
                        let idx = py as usize * w + px as usize;
                        match image.content {
                            SwashContent::Mask => {
                                let m = image.data[sy * gw as usize + sx] as u32;
                                if m != 0 {
                                    canvas.pixels[idx] = blend(canvas.pixels[idx], src, m);
                                }
                            }
                            SwashContent::SubpixelMask => {
                                let o = (sy * gw as usize + sx) * 4;
                                let d = &image.data[o..o + 3];
                                let m = (d[0] as u32 + d[1] as u32 + d[2] as u32) / 3;
                                if m != 0 {
                                    canvas.pixels[idx] = blend(canvas.pixels[idx], src, m);
                                }
                            }
                            SwashContent::Color => {
                                let o = (sy * gw as usize + sx) * 4;
                                let d = &image.data[o..o + 4];
                                let c = Color::rgba(d[0], d[1], d[2], d[3]).premultiplied();
                                canvas.pixels[idx] = blend(canvas.pixels[idx], c, 255);
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_ops() {
        let a = Rect::new(0, 0, 10, 10);
        let b = Rect::new(5, 5, 10, 10);
        assert_eq!(a.intersect(&b), Rect::new(5, 5, 5, 5));
        assert_eq!(a.union(&b), Rect::new(0, 0, 15, 15));
        assert!(a.intersect(&Rect::new(20, 20, 1, 1)).is_empty());
        assert_eq!(Rect::default().union(&b), b);
    }

    #[test]
    fn blending() {
        let white = Color::rgb(255, 255, 255).premultiplied();
        let black = Color::rgb(0, 0, 0).premultiplied();
        assert_eq!(blend(black, white, 255), white);
        assert_eq!(blend(black, white, 0), black);
        let half = blend(black, white, 128);
        assert_eq!(half >> 24, 0xff);
        assert_eq!((half >> 16) & 0xff, 128);
    }

    #[test]
    fn copy_is_little_endian_argb() {
        let mut c = Canvas::new(2, 1);
        c.fill(Rect::new(0, 0, 1, 1), Color::rgb(1, 2, 3), c.bounds());
        let mut out = vec![0u8; 8];
        c.copy_to(&mut out, c.bounds());
        assert_eq!(&out[..4], &[3, 2, 1, 255]);
        assert_eq!(&out[4..], &[0, 0, 0, 0]);
    }
}
