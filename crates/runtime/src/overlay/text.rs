//! The overlay's fonts (embedded, SIL Open Font License: see
//! `assets/fonts/OFL-*.txt`): Barlow Semi Condensed 400/500/600/700 and
//! JetBrains Mono 400/500/600, rasterised with ab_glyph into the atlas at
//! the final pixel size.

use super::draw::{Atlas, Key, Region};
use ab_glyph::{Font as _, FontRef, PxScale, ScaleFont as _};
use std::sync::OnceLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Font {
    Sans400,
    Sans500,
    Sans600,
    Sans700,
    Mono400,
    Mono500,
    Mono600,
}

const DATA: [&[u8]; 7] = [
    include_bytes!("../../assets/fonts/BarlowSemiCondensed-Regular.ttf"),
    include_bytes!("../../assets/fonts/BarlowSemiCondensed-Medium.ttf"),
    include_bytes!("../../assets/fonts/BarlowSemiCondensed-SemiBold.ttf"),
    include_bytes!("../../assets/fonts/BarlowSemiCondensed-Bold.ttf"),
    include_bytes!("../../assets/fonts/JetBrainsMono-Regular.ttf"),
    include_bytes!("../../assets/fonts/JetBrainsMono-Medium.ttf"),
    include_bytes!("../../assets/fonts/JetBrainsMono-SemiBold.ttf"),
];

fn fonts() -> &'static [FontRef<'static>; 7] {
    static F: OnceLock<[FontRef<'static>; 7]> = OnceLock::new();
    F.get_or_init(|| std::array::from_fn(|i| FontRef::try_from_slice(DATA[i]).expect("embedded font")))
}

/// Pixel size rounded to a quarter pixel (the atlas key).
fn quant(size: f32) -> u16 {
    (size * 4.0).round().max(1.0) as u16
}

/// ab_glyph's scale for a CSS font-size (the em, not ascent - descent).
fn px_scale(f: &FontRef<'static>, size: f32) -> PxScale {
    let upem = f.units_per_em().unwrap_or(1000.0);
    PxScale::from(size * f.height_unscaled() / upem)
}

/// Ascent and descent (negative) in pixels at a CSS font-size.
pub fn metrics(font: Font, size: f32) -> (f32, f32) {
    let f = &fonts()[font as usize];
    let s = f.as_scaled(px_scale(f, quant(size) as f32 / 4.0));
    (s.ascent(), s.descent())
}

/// The baseline of a line of text in a CSS line box (half-leading).
pub fn baseline(font: Font, size: f32, top: f32, line_height: f32) -> f32 {
    let (a, d) = metrics(font, size);
    (top + (line_height - (a - d)) / 2.0 + a).round()
}

/// A glyph's atlas region, rasterised on first use.
pub fn glyph(atlas: &mut Atlas, font: Font, size: f32, c: char) -> Region {
    let q = quant(size);
    let key = Key::Glyph(font as u8, q, c);
    if let Some(r) = atlas.get(&key) {
        return r;
    }
    let f = &fonts()[font as usize];
    let scale = px_scale(f, q as f32 / 4.0);
    let sf = f.as_scaled(scale);
    let id = f.glyph_id(c);
    let advance = sf.h_advance(id);
    let g = id.with_scale_and_position(scale, ab_glyph::point(0.0, 0.0));
    match f.outline_glyph(g) {
        Some(o) => {
            let b = o.px_bounds();
            let (w, h) = (b.width() as u32, b.height() as u32);
            let mut cov = vec![0f32; (w * h) as usize];
            o.draw(|x, y, v| {
                if x < w && y < h {
                    cov[(y * w + x) as usize] = v;
                }
            });
            atlas.insert(key, w, h, b.min.x as i32, b.min.y as i32, advance, &Atlas::coverage_to_rgba(&cov))
        }
        None => atlas.insert(key, 0, 0, 0, 0, advance, &[]),
    }
}

/// Kerning between two characters, in pixels.
pub fn kern(font: Font, size: f32, a: char, b: char) -> f32 {
    let f = &fonts()[font as usize];
    let sf = f.as_scaled(px_scale(f, quant(size) as f32 / 4.0));
    sf.kern(f.glyph_id(a), f.glyph_id(b))
}

/// The width of a string (letter spacing after every character but the last).
pub fn measure(atlas: &mut Atlas, font: Font, size: f32, spacing: f32, s: &str) -> f32 {
    let mut w = 0.0;
    let mut prev = None;
    let mut n = 0;
    for c in s.chars() {
        if let Some(p) = prev {
            w += kern(font, size, p, c);
        }
        w += glyph(atlas, font, size, c).advance.round() + spacing;
        prev = Some(c);
        n += 1;
    }
    if n > 0 { w - spacing } else { 0.0 }
}

/// `s` cut to fit `max` pixels, with an ellipsis when cut.
pub fn ellipsize(atlas: &mut Atlas, font: Font, size: f32, spacing: f32, s: &str, max: f32) -> String {
    if measure(atlas, font, size, spacing, s) <= max {
        return s.to_string();
    }
    let chars: Vec<char> = s.chars().collect();
    let mut n = chars.len();
    while n > 0 {
        let t: String = chars[..n].iter().collect::<String>().trim_end().to_string() + "…";
        if measure(atlas, font, size, spacing, &t) <= max {
            return t;
        }
        n -= 1;
    }
    "…".into()
}

/// Greedy word wrap into at most `lines` lines; the last is ellipsized.
pub fn wrap(atlas: &mut Atlas, font: Font, size: f32, s: &str, max: f32, lines: usize) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let words: Vec<&str> = s.split_whitespace().collect();
    let mut i = 0;
    while i < words.len() {
        let w = words[i];
        let cand = if cur.is_empty() { w.to_string() } else { format!("{cur} {w}") };
        if cur.is_empty() || measure(atlas, font, size, 0.0, &cand) <= max {
            cur = cand;
            i += 1;
        } else {
            if out.len() + 1 >= lines {
                break;
            }
            out.push(std::mem::take(&mut cur));
        }
    }
    if i < words.len() {
        // The rest goes on the last line, cut.
        let rest = words[i..].join(" ");
        let last = if cur.is_empty() { rest } else { format!("{cur} {rest}") };
        out.push(ellipsize(atlas, font, size, 0.0, &last, max));
    } else if !cur.is_empty() {
        out.push(ellipsize(atlas, font, size, 0.0, &cur, max));
    }
    out
}
