//! Drawing primitives over the draw list and atlas: fills (square or
//! rounded), 1 px borders, rings, gradients, text, icons and images.

use super::draw::{Atlas, Color, DrawList, Quad, Rect, Region, WHITE_UV};
use super::icons::{self, Icon};
use super::text::{self, Font};

pub struct Painter<'a> {
    pub list: &'a mut DrawList,
    pub atlas: &'a mut Atlas,
}

impl Painter<'_> {
    fn quad(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, uv: (f32, f32, f32, f32), c: [u8; 4]) {
        self.list.push(Quad { x0, y0, x1, y1, u0: uv.0, v0: uv.1, u1: uv.2, v1: uv.3, left: c, right: c });
    }

    pub fn fill(&mut self, r: Rect, c: Color) {
        if c.a <= 0.0 {
            return;
        }
        let (u, v) = WHITE_UV;
        self.quad(r.x, r.y, r.right(), r.bottom(), (u, v, u, v), c.premul());
    }

    /// A left-to-right ramp.
    pub fn hgradient(&mut self, r: Rect, left: Color, right: Color) {
        let (u, v) = WHITE_UV;
        self.list.push(Quad { x0: r.x, y0: r.y, x1: r.right(), y1: r.bottom(), u0: u, v0: v, u1: u, v1: v, left: left.premul(), right: right.premul() });
    }

    /// A region's quadrant (0 tl, 1 tr, 2 bl, 3 br) into a corner box.
    fn corner(&mut self, g: Region, q: u32, x: f32, y: f32, r: f32, c: [u8; 4]) {
        let half = g.w as f32 / 2.0;
        let (u0, v0) = (g.x as f32 + if q & 1 == 1 { half } else { 0.0 }, g.y as f32 + if q & 2 == 2 { half } else { 0.0 });
        self.quad(x, y, x + r, y + r, (u0, v0, u0 + half, v0 + half), c);
    }

    /// A filled rectangle with round corners (radius in pixels).
    pub fn fill_round(&mut self, r: Rect, radius: f32, c: Color) {
        let rad = radius.round().min((r.w / 2.0).floor()).min((r.h / 2.0).floor());
        if rad < 1.0 {
            return self.fill(r, c);
        }
        if c.a <= 0.0 {
            return;
        }
        let pc = c.premul();
        let (u, v) = WHITE_UV;
        let w = (u, v, u, v);
        self.quad(r.x + rad, r.y, r.right() - rad, r.bottom(), w, pc);
        self.quad(r.x, r.y + rad, r.x + rad, r.bottom() - rad, w, pc);
        self.quad(r.right() - rad, r.y + rad, r.right(), r.bottom() - rad, w, pc);
        let g = self.atlas.disc(rad);
        self.corner(g, 0, r.x, r.y, rad, pc);
        self.corner(g, 1, r.right() - rad, r.y, rad, pc);
        self.corner(g, 2, r.x, r.bottom() - rad, rad, pc);
        self.corner(g, 3, r.right() - rad, r.bottom() - rad, rad, pc);
    }

    /// A border of `t` pixels inside `r`, with round corners.
    pub fn stroke_round(&mut self, r: Rect, radius: f32, t: f32, c: Color) {
        let rad = radius.round().min((r.w / 2.0).floor()).min((r.h / 2.0).floor());
        if c.a <= 0.0 {
            return;
        }
        if rad < 1.0 {
            return self.stroke(r, t, c);
        }
        let pc = c.premul();
        let (u, v) = WHITE_UV;
        let w = (u, v, u, v);
        self.quad(r.x + rad, r.y, r.right() - rad, r.y + t, w, pc);
        self.quad(r.x + rad, r.bottom() - t, r.right() - rad, r.bottom(), w, pc);
        self.quad(r.x, r.y + rad, r.x + t, r.bottom() - rad, w, pc);
        self.quad(r.right() - t, r.y + rad, r.right(), r.bottom() - rad, w, pc);
        let g = self.atlas.ring(rad, t);
        self.corner(g, 0, r.x, r.y, rad, pc);
        self.corner(g, 1, r.right() - rad, r.y, rad, pc);
        self.corner(g, 2, r.x, r.bottom() - rad, rad, pc);
        self.corner(g, 3, r.right() - rad, r.bottom() - rad, rad, pc);
    }

    /// A square border of `t` pixels inside `r`.
    pub fn stroke(&mut self, r: Rect, t: f32, c: Color) {
        self.fill(Rect::new(r.x, r.y, r.w, t), c);
        self.fill(Rect::new(r.x, r.bottom() - t, r.w, t), c);
        self.fill(Rect::new(r.x, r.y + t, t, r.h - 2.0 * t), c);
        self.fill(Rect::new(r.right() - t, r.y + t, t, r.h - 2.0 * t), c);
    }

    /// A filled circle.
    pub fn disc(&mut self, cx: f32, cy: f32, radius: f32, c: Color) {
        let g = self.atlas.disc(radius);
        let n = g.w as f32;
        let (x, y) = ((cx - n / 2.0).round(), (cy - n / 2.0).round());
        self.quad(x, y, x + n, y + n, (g.x as f32, g.y as f32, (g.x + g.w) as f32, (g.y + g.h) as f32), c.premul());
    }

    /// Text with its baseline at `y`; returns the width drawn.
    pub fn text(&mut self, x: f32, y: f32, font: Font, size: f32, spacing: f32, c: Color, s: &str) -> f32 {
        let pc = c.premul();
        let mut pen = x;
        let mut prev = None;
        for ch in s.chars() {
            if let Some(p) = prev {
                pen += text::kern(font, size, p, ch);
            }
            let g = text::glyph(self.atlas, font, size, ch);
            if g.w > 0 {
                let gx = pen.round() + g.left as f32;
                let gy = y.round() + g.top as f32;
                self.quad(gx, gy, gx + g.w as f32, gy + g.h as f32, (g.x as f32, g.y as f32, (g.x + g.w) as f32, (g.y + g.h) as f32), pc);
            }
            pen += g.advance.round() + spacing;
            prev = Some(ch);
        }
        if prev.is_some() { pen - spacing - x } else { 0.0 }
    }

    pub fn measure(&mut self, font: Font, size: f32, spacing: f32, s: &str) -> f32 {
        text::measure(self.atlas, font, size, spacing, s)
    }

    /// Text in a CSS line box (top, line height) at x.
    pub fn text_box(&mut self, x: f32, top: f32, line_h: f32, font: Font, size: f32, spacing: f32, c: Color, s: &str) -> f32 {
        let b = text::baseline(font, size, top, line_h);
        self.text(x, b, font, size, spacing, c, s)
    }

    /// Text ending at `right`.
    pub fn text_right(&mut self, right: f32, y: f32, font: Font, size: f32, spacing: f32, c: Color, s: &str) -> f32 {
        let w = self.measure(font, size, spacing, s);
        self.text((right - w).round(), y, font, size, spacing, c, s);
        w
    }

    /// Text centred horizontally in `r` and vertically on its line box.
    pub fn text_center(&mut self, r: Rect, font: Font, size: f32, spacing: f32, c: Color, s: &str) -> f32 {
        let w = self.measure(font, size, spacing, s);
        let b = text::baseline(font, size, r.y, r.h);
        self.text((r.x + (r.w - w) / 2.0).round(), b, font, size, spacing, c, s);
        w
    }

    /// An icon centred on (cx, cy).
    pub fn icon(&mut self, icon: Icon, cx: f32, cy: f32, size: f32, c: Color) {
        let g = icons::icon(self.atlas, icon, size);
        let n = g.w as f32;
        let (x, y) = ((cx - n / 2.0).round(), (cy - n / 2.0).round());
        self.quad(x, y, x + n, y + n, (g.x as f32, g.y as f32, (g.x + g.w) as f32, (g.y + g.h) as f32), c.premul());
    }

    /// An atlas region stretched over `r`, tinted (white = as stored).
    pub fn region(&mut self, g: Region, r: Rect, c: Color) {
        self.quad(r.x, r.y, r.right(), r.bottom(), (g.x as f32, g.y as f32, (g.x + g.w) as f32, (g.y + g.h) as f32), c.premul());
    }
}
