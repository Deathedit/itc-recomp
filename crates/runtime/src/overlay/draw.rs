//! The overlay's draw list and its texture atlas.
//!
//! Everything is an axis-aligned quad in swapchain pixels with a UV
//! rectangle in one RGBA8 atlas (premultiplied) and a colour per side
//! (left/right, for the scrim's ramp), multiplied together. Solid fills
//! sample a white block, glyphs and icons are white × coverage, achievement
//! icons are their own colours. The GPU path (`vk.rs`) and the CPU path
//! (`raster.rs`, for frame dumps) draw the same list.

use std::collections::HashMap;

pub const ATLAS: u32 = 1024;

/// A straight-alpha colour.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

impl Color {
    pub const fn hex(rgb: u32, a: f32) -> Color {
        Color { r: ((rgb >> 16) & 0xFF) as f32 / 255.0, g: ((rgb >> 8) & 0xFF) as f32 / 255.0, b: (rgb & 0xFF) as f32 / 255.0, a }
    }
    pub const fn white(a: f32) -> Color {
        Color { r: 1.0, g: 1.0, b: 1.0, a }
    }
    pub fn alpha(self, k: f32) -> Color {
        Color { a: self.a * k, ..self }
    }
    pub fn premul(self) -> [u8; 4] {
        let a = self.a.clamp(0.0, 1.0);
        let q = |v: f32| (v.clamp(0.0, 1.0) * a * 255.0 + 0.5) as u8;
        [q(self.r), q(self.g), q(self.b), (a * 255.0 + 0.5) as u8]
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Rect {
        Rect { x, y, w, h }
    }
    pub fn right(&self) -> f32 {
        self.x + self.w
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.h
    }
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && y >= self.y && x < self.right() && y < self.bottom()
    }
    pub fn inset(&self, d: f32) -> Rect {
        Rect::new(self.x + d, self.y + d, (self.w - 2.0 * d).max(0.0), (self.h - 2.0 * d).max(0.0))
    }
    pub fn intersect(&self, o: &Rect) -> Rect {
        let x = self.x.max(o.x);
        let y = self.y.max(o.y);
        Rect::new(x, y, (self.right().min(o.right()) - x).max(0.0), (self.bottom().min(o.bottom()) - y).max(0.0))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Quad {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
    /// Atlas texels.
    pub u0: f32,
    pub v0: f32,
    pub u1: f32,
    pub v1: f32,
    /// Premultiplied colour at the left and right edges.
    pub left: [u8; 4],
    pub right: [u8; 4],
}

#[derive(Default)]
pub struct DrawList {
    pub quads: Vec<Quad>,
    clip: Vec<Rect>,
}

impl DrawList {
    pub fn clear(&mut self) {
        self.quads.clear();
        self.clip.clear();
    }

    pub fn push_clip(&mut self, r: Rect) {
        let r = match self.clip.last() {
            Some(c) => c.intersect(&r),
            None => r,
        };
        self.clip.push(r);
    }

    pub fn pop_clip(&mut self) {
        self.clip.pop();
    }

    /// A quad, cut to the clip rectangle (its UVs follow).
    pub fn push(&mut self, mut q: Quad) {
        if q.x1 <= q.x0 || q.y1 <= q.y0 {
            return;
        }
        if let Some(c) = self.clip.last() {
            let (w, h) = (q.x1 - q.x0, q.y1 - q.y0);
            let (du, dv) = ((q.u1 - q.u0) / w, (q.v1 - q.v0) / h);
            let (l, r, ox) = (q.left, q.right, q.x0);
            if q.x0 < c.x {
                q.u0 += (c.x - q.x0) * du;
                q.x0 = c.x;
            }
            if q.x1 > c.right() {
                q.u1 -= (q.x1 - c.right()) * du;
                q.x1 = c.right();
            }
            if q.y0 < c.y {
                q.v0 += (c.y - q.y0) * dv;
                q.y0 = c.y;
            }
            if q.y1 > c.bottom() {
                q.v1 -= (q.y1 - c.bottom()) * dv;
                q.y1 = c.bottom();
            }
            if q.x1 <= q.x0 || q.y1 <= q.y0 {
                return;
            }
            if l != r {
                // Keep the ramp's colours at the cut edges.
                let lerp = |t: f32| -> [u8; 4] { std::array::from_fn(|i| (l[i] as f32 + (r[i] as f32 - l[i] as f32) * t).round() as u8) };
                q.left = lerp((q.x0 - ox) / w);
                q.right = lerp((q.x1 - ox) / w);
            }
        }
        self.quads.push(q);
    }

    /// Scales quads `from..` about (cx, cy), moves them by (dx, dy) and
    /// multiplies their colours by `alpha` (the toast's animation).
    pub fn transform_from(&mut self, from: usize, cx: f32, cy: f32, scale: f32, dx: f32, dy: f32, alpha: f32) {
        let k = alpha.clamp(0.0, 1.0);
        for q in &mut self.quads[from..] {
            q.x0 = cx + (q.x0 - cx) * scale + dx;
            q.x1 = cx + (q.x1 - cx) * scale + dx;
            q.y0 = cy + (q.y0 - cy) * scale + dy;
            q.y1 = cy + (q.y1 - cy) * scale + dy;
            if k < 1.0 {
                for c in [&mut q.left, &mut q.right] {
                    for v in c.iter_mut() {
                        *v = (*v as f32 * k + 0.5) as u8;
                    }
                }
            }
        }
    }
}

/// What an atlas region holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Key {
    /// Font, size in quarter pixels, character.
    Glyph(u8, u16, char),
    /// An anti-aliased disc of this radius (quarter pixels).
    Disc(u16),
    /// A ring: radius and thickness (quarter pixels).
    Ring(u16, u16),
    /// Icon id, size in pixels.
    Icon(u8, u16),
    /// An image (achievement icon id) at this size in pixels.
    Image(u32, u16),
}

/// An atlas region and, for glyphs, where it sits against the pen.
#[derive(Clone, Copy, Debug, Default)]
pub struct Region {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub left: i32,
    pub top: i32,
    pub advance: f32,
}

pub struct Atlas {
    /// RGBA8, premultiplied.
    pub pixels: Vec<u8>,
    map: HashMap<Key, Region>,
    shelf_x: u32,
    shelf_y: u32,
    shelf_h: u32,
    /// Rows changed since the GPU copy last took them.
    pub dirty: Option<(u32, u32)>,
    /// Bumped when the atlas is emptied (every region moved).
    pub generation: u64,
}

/// The white block solid fills sample (its centre texel).
pub const WHITE_UV: (f32, f32) = (2.0, 2.0);

impl Default for Atlas {
    fn default() -> Atlas {
        let mut a = Atlas { pixels: vec![0; (ATLAS * ATLAS * 4) as usize], map: HashMap::new(), shelf_x: 0, shelf_y: 0, shelf_h: 0, dirty: None, generation: 0 };
        a.reset();
        a
    }
}

impl Atlas {
    /// Empties the atlas (it filled up, or the scale changed).
    pub fn reset(&mut self) {
        self.pixels.fill(0);
        self.map.clear();
        for y in 0..4 {
            for x in 0..4 {
                let i = ((y * ATLAS + x) * 4) as usize;
                self.pixels[i..i + 4].copy_from_slice(&[255; 4]);
            }
        }
        self.shelf_x = 4;
        self.shelf_y = 0;
        self.shelf_h = 4;
        self.dirty = Some((0, ATLAS));
        self.generation += 1;
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn get(&self, key: &Key) -> Option<Region> {
        self.map.get(key).copied()
    }

    /// Room for a w x h region (1 px apart); None when full.
    fn allocate(&mut self, w: u32, h: u32) -> Option<(u32, u32)> {
        if w + 1 > ATLAS || h + 1 > ATLAS {
            return None;
        }
        if self.shelf_x + w + 1 > ATLAS {
            self.shelf_y += self.shelf_h;
            self.shelf_x = 0;
            self.shelf_h = 0;
        }
        if self.shelf_y + h + 1 > ATLAS {
            return None;
        }
        let at = (self.shelf_x, self.shelf_y);
        self.shelf_x += w + 1;
        self.shelf_h = self.shelf_h.max(h + 1);
        Some(at)
    }

    /// Stores a region made by `fill` (coverage or RGBA rows, see `put`).
    /// When the atlas is full it is emptied first; regions handed out
    /// earlier this frame stay valid until the next frame rebuilds.
    pub fn insert(&mut self, key: Key, w: u32, h: u32, left: i32, top: i32, advance: f32, rgba: &[u8]) -> Region {
        let (x, y) = match self.allocate(w, h) {
            Some(p) => p,
            None => {
                tracing::debug!("[overlay] atlas full ({} regions): emptied", self.map.len());
                self.reset();
                self.allocate(w, h).unwrap_or((0, 0))
            }
        };
        for row in 0..h {
            let src = &rgba[(row * w * 4) as usize..((row + 1) * w * 4) as usize];
            let dst = (((y + row) * ATLAS + x) * 4) as usize;
            self.pixels[dst..dst + src.len()].copy_from_slice(src);
        }
        if h > 0 {
            self.dirty = Some(match self.dirty {
                Some((a, b)) => (a.min(y), b.max(y + h)),
                None => (y, y + h),
            });
        }
        let r = Region { x, y, w, h, left, top, advance };
        self.map.insert(key, r);
        r
    }

    /// RGBA for white × coverage.
    pub fn coverage_to_rgba(cov: &[f32]) -> Vec<u8> {
        let mut out = Vec::with_capacity(cov.len() * 4);
        for &c in cov {
            let v = (c.clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
            out.extend_from_slice(&[v, v, v, v]);
        }
        out
    }

    /// A disc of radius r pixels (2r x 2r region), 4x4 supersampled.
    pub fn disc(&mut self, r: f32) -> Region {
        let key = Key::Disc((r * 4.0).round() as u16);
        if let Some(g) = self.get(&key) {
            return g;
        }
        let n = (2.0 * r).ceil().max(1.0) as u32;
        let c = n as f32 / 2.0;
        let cov: Vec<f32> = (0..n * n).map(|i| ss(i % n, i / n, |x, y| ((x - c).hypot(y - c) <= r) as u8 as f32)).collect();
        self.insert(key, n, n, 0, 0, 0.0, &Self::coverage_to_rgba(&cov))
    }

    /// A ring of outer radius r and thickness t pixels.
    pub fn ring(&mut self, r: f32, t: f32) -> Region {
        let key = Key::Ring((r * 4.0).round() as u16, (t * 4.0).round() as u16);
        if let Some(g) = self.get(&key) {
            return g;
        }
        let n = (2.0 * r).ceil().max(1.0) as u32;
        let c = n as f32 / 2.0;
        let cov: Vec<f32> = (0..n * n)
            .map(|i| {
                ss(i % n, i / n, |x, y| {
                    let d = (x - c).hypot(y - c);
                    (d <= r && d >= r - t) as u8 as f32
                })
            })
            .collect();
        self.insert(key, n, n, 0, 0, 0.0, &Self::coverage_to_rgba(&cov))
    }
}

/// 4x4 supersampling of pixel (px, py).
fn ss(px: u32, py: u32, f: impl Fn(f32, f32) -> f32) -> f32 {
    let mut s = 0.0;
    for j in 0..4 {
        for i in 0..4 {
            s += f(px as f32 + (i as f32 + 0.5) / 4.0, py as f32 + (j as f32 + 0.5) / 4.0);
        }
    }
    s / 16.0
}
