//! Resolves (EDRAM → guest memory): the rectangle and destination from the
//! registers and the resolve draw's vertices, and the CPU side of the copy
//! (format conversion, tiling, endian swap).

use super::regs::{self, CopyControl, CopyDestInfo};
use super::texture::{fmt, f32_to_float24};
use super::tiling;
use crate::memory::{physical, physical_to_guest};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Resolve {
    pub control: CopyControl,
    pub dest: CopyDestInfo,
    /// Physical address of the destination.
    pub dest_base: u32,
    pub dest_pitch: u32,
    pub dest_height: u32,
    /// The rectangle x0, y0, x1, y1 (exclusive) after the window offset:
    /// both the source pixels in the render target (EDRAM) and the
    /// destination texels relative to RB_COPY_DEST_BASE.
    pub rect: (i32, i32, i32, i32),
    /// The window offset already applied to `rect` (for traces).
    pub window_offset: (i32, i32),
}

/// The rectangle of a resolve draw: D3D puts three screen-space float2
/// corners in vertex fetch constant 0. Pixel coverage follows the top-left
/// rule after undoing the half-pixel offset. The window offset moves the
/// rectangle like any draw's vertices, and the copy writes render target
/// pixel (x, y) to destination texel (x, y): with predicated tiling D3D
/// offsets RB_COPY_DEST_BASE to each band's first row (and shortens the
/// height) instead of offsetting the destination coordinates, e.g. band 2
/// of a 1280x720 target: screen rows 256..512, window offset (0, -256),
/// destination base at row 256, so rows 0..256 relative to it.
pub fn decode(regs: &[u32]) -> Option<Resolve> {
    let control = CopyControl::decode(regs[regs::RB_COPY_CONTROL as usize]);
    let dest = CopyDestInfo::decode(regs[regs::RB_COPY_DEST_INFO as usize]);
    let pitch_reg = regs[regs::RB_COPY_DEST_PITCH as usize];
    let (dest_pitch, dest_height) = (pitch_reg & 0x3FFF, (pitch_reg >> 16) & 0x3FFF);
    let (addr, endian, size) = regs::vertex_fetch(regs, 0);
    if size < 24 {
        return None;
    }
    let g = physical_to_guest(physical(addr));
    let half = if regs[regs::PA_SU_VTX_CNTL as usize] & 1 == 0 { 0.5 } else { 0.0 };
    let v: Vec<f32> = (0..6).map(|i| f32::from_bits(tiling::gpu_load(g + i * 4, endian)) + half).collect();
    let xs = [v[0], v[2], v[4]];
    let ys = [v[1], v[3], v[5]];
    let px = |f: f32| (f - 0.5).ceil() as i32; // first pixel whose centre is at or right of f
    let x0 = px(xs.iter().cloned().fold(f32::MAX, f32::min));
    let y0 = px(ys.iter().cloned().fold(f32::MAX, f32::min));
    let x1 = px(xs.iter().cloned().fold(f32::MIN, f32::max));
    let y1 = px(ys.iter().cloned().fold(f32::MIN, f32::max));
    let mut window_offset = (0, 0);
    if regs::ScModeCntl::decode(regs[regs::PA_SU_SC_MODE_CNTL as usize]).window_offset_enable {
        window_offset = regs::window_offset(regs[regs::PA_SC_WINDOW_OFFSET as usize]);
    }
    let (ox, oy) = window_offset;
    // Pixels moved above or left of the target's origin don't exist.
    Some(Resolve {
        control,
        dest,
        dest_base: regs[regs::RB_COPY_DEST_BASE as usize],
        dest_pitch,
        dest_height,
        rect: ((x0 + ox).max(0), (y0 + oy).max(0), (x1 + ox).max(0), (y1 + oy).max(0)),
        window_offset,
    })
}

/// Bytes per texel of a resolve destination format, None if unsupported.
pub fn dest_bpp(format: u32) -> Option<u32> {
    Some(match format {
        fmt::K_8 => 1,
        fmt::K_5_6_5 | fmt::K_1_5_5_5 | fmt::K_4_4_4_4 | fmt::K_8_8 | fmt::K_16 | fmt::K_16_FLOAT => 2,
        fmt::K_8_8_8_8
        | fmt::K_8_8_8_8_A
        | fmt::K_8_8_8_8_AS_16_16_16_16
        | fmt::K_8_8_8_8_GAMMA_EDRAM
        | fmt::K_2_10_10_10
        | fmt::K_2_10_10_10_AS_16_16_16_16
        | fmt::K_2_10_10_10_FLOAT_EDRAM
        | fmt::K_16_16
        | fmt::K_16_16_FLOAT
        | fmt::K_32_FLOAT
        | fmt::K_24_8
        | fmt::K_24_8_FLOAT
        | fmt::K_10_11_11
        | fmt::K_11_11_10
        | fmt::K_10_11_11_AS_16_16_16_16
        | fmt::K_11_11_10_AS_16_16_16_16 => 4,
        fmt::K_16_16_16_16 | fmt::K_16_16_16_16_FLOAT | fmt::K_32_32_FLOAT => 8,
        fmt::K_32_32_32_32_FLOAT => 16,
        _ => return None,
    })
}

fn unorm(v: f32, bits: u32) -> u64 {
    let max = ((1u64 << bits) - 1) as f32;
    (v.clamp(0.0, 1.0) * max + 0.5) as u64
}


pub fn f32_to_f16(f: f32) -> u16 {
    let b = f.to_bits();
    let sign = ((b >> 16) & 0x8000) as u16;
    let e = ((b >> 23) & 0xFF) as i32;
    let m = b & 0x7F_FFFF;
    if e == 0xFF {
        return sign | 0x7C00 | if m != 0 { 0x200 } else { 0 };
    }
    let e16 = e - 127 + 15;
    if e16 >= 0x1F {
        return sign | 0x7C00;
    }
    if e16 <= 0 {
        if e16 < -10 {
            return sign;
        }
        let m = m | 0x80_0000;
        let shift = (14 - e16) as u32;
        let r = (m >> shift) + ((m >> (shift - 1)) & 1);
        return sign | r as u16;
    }
    let r = ((e16 as u32) << 10) | (m >> 13);
    let round = (m >> 12) & 1;
    sign | (r + round) as u16
}

pub fn f16_to_f32(h: u16) -> f32 {
    let sign = ((h as u32) & 0x8000) << 16;
    let e = ((h >> 10) & 0x1F) as u32;
    let m = (h & 0x3FF) as u32;
    let bits = if e == 0 {
        if m == 0 {
            sign
        } else {
            return f32::from_bits(sign) + if sign != 0 { -1.0 } else { 1.0 } * m as f32 * 2f32.powi(-24);
        }
    } else if e == 0x1F {
        sign | 0x7F80_0000 | (m << 13)
    } else {
        sign | ((e + 127 - 15) << 23) | (m << 13)
    };
    f32::from_bits(bits)
}

/// The 7e3 float of k_2_10_10_10_FLOAT (10 bits: 3-bit exponent, 7-bit
/// mantissa, bias 3), range 0..31.875.
pub fn f32_to_float10_7e3(f: f32) -> u64 {
    let f = f.clamp(0.0, 31.875);
    if f < 0.25 {
        // Denormals; rounding up to 128 gives the smallest normal (0.25).
        return (f / 0.25 * 128.0 + 0.5) as u64;
    }
    let e = f.log2().floor() as i32;
    let m = ((f / 2f32.powi(e) - 1.0) * 128.0 + 0.5) as u64;
    let (e, m) = if m >= 128 { (e + 1, 0) } else { (e, m) };
    (((e + 3) as u64) << 7 | m).min(0x3FF)
}

/// The value of a 10-bit 7e3 float.
pub fn float10_7e3_to_f32(v: u32) -> f32 {
    let (e, m) = ((v >> 7) & 7, (v & 0x7F) as f32 / 128.0);
    if e == 0 { m * 0.25 } else { 2f32.powi(e as i32 - 3) * (1.0 + m) }
}

/// Packs an RGBA colour into a destination texel (component X in the low
/// bits), after the exponent bias and the optional red/blue swap.
pub fn pack(format: u32, rgba: [f32; 4], swap: bool, exp_bias: i32) -> u64 {
    let s = 2f32.powi(exp_bias);
    let mut c = rgba.map(|v| v * s);
    if swap {
        c.swap(0, 2);
    }
    let [r, g, b, a] = c;
    match format {
        fmt::K_8 => unorm(r, 8),
        fmt::K_8_8 => unorm(r, 8) | unorm(g, 8) << 8,
        fmt::K_5_6_5 => unorm(r, 5) | unorm(g, 6) << 5 | unorm(b, 5) << 11,
        fmt::K_1_5_5_5 => unorm(r, 5) | unorm(g, 5) << 5 | unorm(b, 5) << 10 | unorm(a, 1) << 15,
        fmt::K_4_4_4_4 => unorm(r, 4) | unorm(g, 4) << 4 | unorm(b, 4) << 8 | unorm(a, 4) << 12,
        fmt::K_16 => unorm(r, 16),
        fmt::K_16_FLOAT => f32_to_f16(r) as u64,
        fmt::K_2_10_10_10 | fmt::K_2_10_10_10_AS_16_16_16_16 => {
            unorm(r, 10) | unorm(g, 10) << 10 | unorm(b, 10) << 20 | unorm(a, 2) << 30
        }
        fmt::K_2_10_10_10_FLOAT_EDRAM => {
            f32_to_float10_7e3(r) | f32_to_float10_7e3(g) << 10 | f32_to_float10_7e3(b) << 20 | unorm(a, 2) << 30
        }
        // Fixed-point 16-bit destinations are unorm, like 8_8_8_8: the race
        // resolves its 7e3 scene to k_16_16_16_16 with exp bias -3 and
        // samples it unsigned with vertex colour 8 to undo the bias, and its
        // motion vectors (0.5 = still) go through k_16_16 the same way.
        fmt::K_10_11_11 | fmt::K_10_11_11_AS_16_16_16_16 => unorm(r, 11) | unorm(g, 11) << 11 | unorm(b, 10) << 22,
        fmt::K_11_11_10 | fmt::K_11_11_10_AS_16_16_16_16 => unorm(r, 10) | unorm(g, 11) << 10 | unorm(b, 11) << 21,
        fmt::K_16_16 => unorm(r, 16) | unorm(g, 16) << 16,
        fmt::K_16_16_FLOAT => f32_to_f16(r) as u64 | (f32_to_f16(g) as u64) << 16,
        fmt::K_16_16_16_16 => unorm(r, 16) | unorm(g, 16) << 16 | unorm(b, 16) << 32 | unorm(a, 16) << 48,
        fmt::K_16_16_16_16_FLOAT => {
            f32_to_f16(r) as u64 | (f32_to_f16(g) as u64) << 16 | (f32_to_f16(b) as u64) << 32 | (f32_to_f16(a) as u64) << 48
        }
        fmt::K_32_FLOAT => r.to_bits() as u64,
        fmt::K_32_32_FLOAT => r.to_bits() as u64 | (g.to_bits() as u64) << 32,
        fmt::K_24_8 => unorm(r, 24) << 8,
        fmt::K_24_8_FLOAT => (f32_to_float24(r) as u64) << 8,
        // k_8_8_8_8 and the rest of the 32 bpp formats.
        _ => unorm(r, 8) | unorm(g, 8) << 8 | unorm(b, 8) << 16 | unorm(a, 8) << 24,
    }
}

/// Byte offset of texel (x, y) in a destination surface.
pub fn dest_offset(x: u32, y: u32, pitch: u32, bpp: u32, tiled: bool) -> u32 {
    if tiled { tiling::tiled_offset_2d(x, y, pitch, bpp.trailing_zeros()) * bpp } else { (y * pitch + x) * bpp }
}

/// Writes one texel into guest memory (read-modify-write of the dwords it
/// touches, in the GPU's endian view).
pub fn store_texel(guest_base: u32, offset: u32, bpp: u32, endian: u32, value: u64) {
    if bpp >= 4 {
        for i in 0..bpp / 4 {
            let word = if i < 2 { (value >> (32 * i)) as u32 } else { 0 };
            tiling::gpu_store(guest_base + offset + i * 4, endian, word);
        }
    } else {
        let a = guest_base + (offset & !3);
        let shift = (offset & 3) * 8;
        let mask = (((1u64 << (bpp * 8)) - 1) as u32) << shift;
        let old = tiling::gpu_load(a, endian);
        tiling::gpu_store(a, endian, (old & !mask) | (((value as u32) << shift) & mask));
    }
}

/// The CPU half of a resolve: `texel(x, y)` gives the source colour for
/// destination texel (x, y); every texel of the rectangle is packed and
/// stored. Returns the number of texels written.
pub fn write_rect(r: &Resolve, mut texel: impl FnMut(u32, u32) -> [f32; 4]) -> u32 {
    let Some(bpp) = dest_bpp(r.dest.format) else { return 0 };
    let g = physical_to_guest(physical(r.dest_base));
    let (x0, y0, x1, y1) = r.rect;
    let (w, h) = (r.dest_pitch as i32, if r.dest_height != 0 { r.dest_height as i32 } else { i32::MAX });
    let mut n = 0;
    for y in y0..y1.min(h) {
        for x in x0..x1.min(w) {
            let v = pack(r.dest.format, texel(x as u32, y as u32), r.dest.swap, r.dest.exp_bias);
            store_texel(g, dest_offset(x as u32, y as u32, r.dest_pitch, bpp, !r.dest.linear), bpp, r.dest.endian & 3, v);
            n += 1;
        }
    }
    n
}

/// Where a resolve's destination surface lies in memory: the byte span
/// [start, end) (tiled: whole 32-row tile rows, which are contiguous), and
/// the parts of it the rectangle (x0, y0, w, h) doesn't fully overwrite (to
/// keep their contents when the span is written back whole).
pub fn dest_span(base: u32, pitch: u32, height: u32, tiled: bool, bpp: u32, rect: (u32, u32, u32, u32)) -> (u32, u32, Vec<(u32, u32)>) {
    let (x0, y0, w, h) = rect;
    if tiled && bpp < 4 {
        // 8/16 bpp tiles of 32 rows interleave with the next tile row unless
        // the pitch is a multiple of 128 (8 bpp) / 64 (16 bpp) texels: the
        // span is the whole surface, kept entirely.
        let aligned = (pitch + 31) & !31;
        let last = height.div_ceil(32).max(1) * 32 - 32;
        let mut extent = 0;
        for y in last..last + 32 {
            for x in 0..aligned {
                extent = extent.max((tiling::tiled_offset_2d(x, y, pitch, bpp.trailing_zeros()) + 1) * bpp);
            }
        }
        return (base, base + extent, vec![(base, base + extent)]);
    }
    let (row_bytes, rows, rows_per, width) = if tiled {
        let aligned = (pitch + 31) & !31;
        (aligned * 32 * bpp, height.div_ceil(32), 32, aligned)
    } else {
        (pitch * bpp, height, 1, pitch)
    };
    let end = base + rows * row_bytes;
    let full_width = x0 == 0 && w >= width;
    let first = y0.div_ceil(rows_per);
    let last = ((y0 + h) / rows_per).min(rows);
    let mut keep = Vec::new();
    if !full_width || first >= last {
        keep.push((base, end));
    } else {
        if first > 0 {
            keep.push((base, base + first * row_bytes));
        }
        if last < rows {
            keep.push((base + last * row_bytes, end));
        }
    }
    (base, end, keep)
}

#[cfg(test)]
mod tests {
    #[test]
    fn dest_span_keeps_partial_rows() {
        use super::dest_span;
        // 1280x720 tiled 32 bpp, whole surface: the last tile row (rows 704..735) is partial.
        let (s, e, keep) = dest_span(0x1000, 1280, 720, true, 4, (0, 0, 1280, 720));
        let row = 1280 * 32 * 4;
        assert_eq!((s, e), (0x1000, 0x1000 + 23 * row));
        assert_eq!(keep, vec![(0x1000 + 22 * row, 0x1000 + 23 * row)]);
        // Exactly tile-aligned: nothing to keep.
        assert!(dest_span(0, 512, 512, true, 4, (0, 0, 512, 512)).2.is_empty());
        // Part of the width: keep everything.
        assert_eq!(dest_span(0, 512, 64, true, 4, (0, 0, 256, 64)).2, vec![(0, 512 * 64 * 4)]);
        // 8 bpp tiled, 64 wide: tile rows interleave, the span covers 3 KiB for 32 rows.
        assert_eq!(dest_span(0, 64, 32, true, 1, (0, 0, 64, 32)), (0, 3072, vec![(0, 3072)]));
        // Linear rows 10..20 of 40.
        let (_, e, keep) = dest_span(0, 100, 40, false, 4, (0, 10, 100, 10));
        assert_eq!(e, 100 * 40 * 4);
        assert_eq!(keep, vec![(0, 10 * 400), (20 * 400, 40 * 400)]);
    }

    use super::*;

    #[test]
    fn packing() {
        let c = [1.0, 0.5, 0.0, 1.0];
        assert_eq!(pack(fmt::K_8_8_8_8, c, false, 0), 0xFF00_80FF);
        // swap: red and blue exchanged, giving the D3DCOLOR (ARGB) the front buffer holds.
        assert_eq!(pack(fmt::K_8_8_8_8, c, true, 0), 0xFFFF_8000);
        assert_eq!(pack(fmt::K_2_10_10_10, c, false, 0), 0xC000_0000 | 0x200 << 10 | 0x3FF);
        assert_eq!(pack(fmt::K_5_6_5, [1.0, 0.0, 0.0, 0.0], false, 0), 0x1F);
        assert_eq!(pack(fmt::K_16_16_FLOAT, [1.0, -2.0, 0.0, 0.0], false, 0), 0xC000_3C00);
        assert_eq!(pack(fmt::K_8_8_8_8, [0.25, 0.0, 0.0, 0.0], false, 1), 0x80);
        assert_eq!(f32_to_float10_7e3(1.0), 3 << 7);
        assert_eq!(f32_to_float10_7e3(0.2499), 1 << 7);
        assert_eq!(f32_to_float10_7e3(100.0), 0x3FF);
        assert_eq!(f32_to_float10_7e3(-1.0), 0);
        for v in 0..0x400 {
            assert_eq!(f32_to_float10_7e3(float10_7e3_to_f32(v)), v as u64);
        }
        assert_eq!(float10_7e3_to_f32(0x3FF), 31.875);
        // 16-bit fixed destinations are unorm (sampled back unsigned), clamped to 0..1.
        assert_eq!(pack(fmt::K_16_16, [0.5, 2.0, 0.0, 0.0], false, 0), 0xFFFF_8000);
        assert_eq!(pack(fmt::K_16_16_16_16, [4.0, -1.0, 1.0, 0.0], false, -3), 0x0000_2000_0000_8000);
        for h in [0x3C00u16, 0xC000, 0x3555, 0x0001, 0x7BFF] {
            assert_eq!(f32_to_f16(f16_to_f32(h)), h);
        }
    }

    #[test]
    fn rect_from_vertices_and_tiled_write() {
        crate::memory::init().unwrap();
        let mut regs = vec![0u32; 0x5003];
        let verts = crate::heap::physical().alloc(64, 64);
        // The game's resolve: (-0.5,-0.5) (63.5,-0.5) (63.5,31.5), 8-in-32.
        for (i, v) in [-0.5f32, -0.5, 63.5, -0.5, 63.5, 31.5].iter().enumerate() {
            tiling::gpu_store(verts + i as u32 * 4, 2, v.to_bits());
        }
        let dest = crate::heap::physical().alloc(64 * 32 * 4, 0x1000);
        regs[regs::SHADER_CONSTANT_FETCH_00_0 as usize] = physical(verts) | 3;
        regs[regs::SHADER_CONSTANT_FETCH_00_0 as usize + 1] = 6 << 2 | 2;
        regs[regs::PA_SU_VTX_CNTL as usize] = 4;
        regs[regs::RB_COPY_CONTROL as usize] = 0x0010_0000;
        regs[regs::RB_COPY_DEST_BASE as usize] = physical(dest);
        regs[regs::RB_COPY_DEST_PITCH as usize] = 32 << 16 | 64;
        regs[regs::RB_COPY_DEST_INFO as usize] = 0x0100_0302; // k_8_8_8_8, swap, 8-in-32
        let r = decode(&regs).unwrap();
        assert_eq!(r.rect, (0, 0, 64, 32));
        assert_eq!((r.dest.format, r.dest.swap, r.dest.endian), (6, true, 2));
        let n = write_rect(&r, |x, y| [x as f32 / 255.0, y as f32 / 255.0, 1.0, 1.0]);
        assert_eq!(n, 64 * 32);
        let img = tiling::untile_32bpp(dest, 64, 32, 64, true, 2);
        // ARGB: red = x, green = y, blue = 1.0
        assert_eq!(img[5 * 64 + 7], 0xFF07_05FF);
        crate::heap::physical().free(dest);
        crate::heap::physical().free(verts);
    }

    /// Predicated tiling (the car shop's 1280x720 2X 7e3 target in three
    /// bands): band 2 resolves screen rows 256..512 with window offset
    /// (0, -256) to a destination base D3D moved to row 256 (height 464). The
    /// band must land at rows 0..256 of that base, i.e. rows 256..512 of the
    /// whole surface; it went to rows 256..464 of the base (rows 512..720),
    /// and band 3 (rows 512..720, base at row 512, height 208) was clipped
    /// away, leaving screen rows 256..512 black.
    #[test]
    fn window_offset_moves_the_destination_too() {
        crate::memory::init().unwrap();
        let mut regs = vec![0u32; 0x5003];
        let verts = crate::heap::physical().alloc(64, 64);
        let (pitch, rows) = (1280u32, 720u32);
        let dest = crate::heap::physical().alloc(pitch * rows * 4, 0x1000);
        crate::memory::zero(dest, (pitch * rows * 4) as usize);
        regs[regs::SHADER_CONSTANT_FETCH_00_0 as usize] = physical(verts) | 3;
        regs[regs::SHADER_CONSTANT_FETCH_00_0 as usize + 1] = 6 << 2 | 2;
        regs[regs::PA_SU_VTX_CNTL as usize] = 4;
        regs[regs::PA_SU_SC_MODE_CNTL as usize] = 1 << 16;
        regs[regs::RB_COPY_CONTROL as usize] = 0x0010_0000;
        regs[regs::RB_COPY_DEST_INFO as usize] = 0x0100_0302; // k_8_8_8_8, swap, 8-in-32
        for (band, (top, bottom)) in [(0u32, 256u32), (256, 512), (512, 720)].into_iter().enumerate() {
            let corners = [-0.5f32, top as f32 - 0.5, 1279.5, top as f32 - 0.5, 1279.5, bottom as f32 - 0.5];
            for (i, v) in corners.iter().enumerate() {
                tiling::gpu_store(verts + i as u32 * 4, 2, v.to_bits());
            }
            regs[regs::PA_SC_WINDOW_OFFSET as usize] = (top.wrapping_neg() & 0x7FFF) << 16;
            regs[regs::RB_COPY_DEST_BASE as usize] = physical(dest) + top * pitch * 4;
            regs[regs::RB_COPY_DEST_PITCH as usize] = (rows - top) << 16 | pitch;
            let r = decode(&regs).unwrap();
            assert_eq!(r.window_offset, (0, -(top as i32)));
            assert_eq!(r.rect, (0, 0, 1280, (bottom - top) as i32));
            // Source pixel (x, y) of the band's EDRAM rows; tag the band in blue.
            let n = write_rect(&r, |x, y| [(x % 256) as f32 / 255.0, y as f32 / 255.0, band as f32 / 255.0, 1.0]);
            assert_eq!(n, 1280 * (bottom - top));
        }
        let img = tiling::untile_32bpp(dest, pitch, rows, pitch, true, 2);
        for y in [0u32, 255, 256, 300, 511, 512, 719] {
            let (band, row) = (y / 256, y % 256);
            assert_eq!(img[(y * pitch + 7) as usize], 0xFF07_0000 | row << 8 | band, "row {y}");
        }
        crate::heap::physical().free(dest);
        crate::heap::physical().free(verts);
    }

    #[test]
    fn sixteen_bit_texels_share_dwords() {
        crate::memory::init().unwrap();
        let p = crate::heap::physical().alloc(64, 64);
        crate::memory::zero(p, 64);
        store_texel(p, 0, 2, 1, 0x1234);
        store_texel(p, 2, 2, 1, 0x5678);
        // 8-in-16: the CPU reads each 16-bit texel big-endian.
        unsafe {
            assert_eq!(crate::memory::ld16(p), 0x1234);
            assert_eq!(crate::memory::ld16(p + 2), 0x5678);
        }
        crate::heap::physical().free(p);
    }
}
