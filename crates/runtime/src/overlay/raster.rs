//! The draw list rasterised on the CPU into an ARGB image: how frame dumps
//! (`ITC_DUMP_FRAMES`) show the overlay without a window. Nearest
//! sampling and premultiplied "over", as the GPU pipeline does.

use super::draw::{ATLAS, Atlas, DrawList};

/// Draws `list` over `argb` (0xAARRGGBB words, width x height).
pub fn draw(list: &DrawList, atlas: &Atlas, argb: &mut [u32], width: u32, height: u32) {
    for q in &list.quads {
        let (x0, x1) = (q.x0.max(0.0), q.x1.min(width as f32));
        let (y0, y1) = (q.y0.max(0.0), q.y1.min(height as f32));
        if x1 <= x0 || y1 <= y0 {
            continue;
        }
        let (w, h) = (q.x1 - q.x0, q.y1 - q.y0);
        let (du, dv) = ((q.u1 - q.u0) / w, (q.v1 - q.v0) / h);
        let gradient = q.left != q.right;
        // Pixels whose centres fall inside the quad (the GPU's rule).
        let (px0, px1) = ((x0 - 0.5).ceil() as u32, (x1 - 0.5).ceil() as u32);
        let (py0, py1) = ((y0 - 0.5).ceil() as u32, (y1 - 0.5).ceil() as u32);
        for py in py0..py1.min(height) {
            let v = q.v0 + (py as f32 + 0.5 - q.y0) * dv;
            let ty = (v.floor() as i64).clamp(0, ATLAS as i64 - 1) as u32;
            for px in px0..px1.min(width) {
                let fx = px as f32 + 0.5 - q.x0;
                let u = q.u0 + fx * du;
                let tx = (u.floor() as i64).clamp(0, ATLAS as i64 - 1) as u32;
                let t = ((ty * ATLAS + tx) * 4) as usize;
                let tex = &atlas.pixels[t..t + 4];
                let c = if gradient {
                    let k = (fx / w).clamp(0.0, 1.0);
                    std::array::from_fn::<f32, 4, _>(|i| q.left[i] as f32 + (q.right[i] as f32 - q.left[i] as f32) * k)
                } else {
                    std::array::from_fn::<f32, 4, _>(|i| q.left[i] as f32)
                };
                // texel x colour, both premultiplied (0..255 each).
                let s: [f32; 4] = std::array::from_fn(|i| tex[i] as f32 * c[i] / 255.0);
                if s[3] <= 0.0 && s[0] <= 0.0 && s[1] <= 0.0 && s[2] <= 0.0 {
                    continue;
                }
                let i = (py * width + px) as usize;
                let d = argb[i];
                let inv = 1.0 - s[3] / 255.0;
                let blend = |src: f32, dst: u32| (src + dst as f32 * inv + 0.5).min(255.0) as u32;
                let r = blend(s[0], (d >> 16) & 0xFF);
                let g = blend(s[1], (d >> 8) & 0xFF);
                let b = blend(s[2], d & 0xFF);
                argb[i] = 0xFF00_0000 | r << 16 | g << 8 | b;
            }
        }
    }
}
