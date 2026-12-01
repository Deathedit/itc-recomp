//! Texture fetch constants, Xenos texture formats, and the CPU untile /
//! convert that turns guest texture memory into linear data in a format
//! Vulkan samples.

use super::tiling;

/// Xenos texture formats (xenos.h TextureFormat); also resolve destinations.
pub mod fmt {
    pub const K_8: u32 = 2;
    pub const K_1_5_5_5: u32 = 3;
    pub const K_5_6_5: u32 = 4;
    pub const K_6_5_5: u32 = 5;
    pub const K_8_8_8_8: u32 = 6;
    pub const K_2_10_10_10: u32 = 7;
    pub const K_8_A: u32 = 8;
    pub const K_8_B: u32 = 9;
    pub const K_8_8: u32 = 10;
    pub const K_8_8_8_8_A: u32 = 14;
    pub const K_4_4_4_4: u32 = 15;
    pub const K_10_11_11: u32 = 16;
    pub const K_11_11_10: u32 = 17;
    pub const K_DXT1: u32 = 18;
    pub const K_DXT2_3: u32 = 19;
    pub const K_DXT4_5: u32 = 20;
    pub const K_24_8: u32 = 22;
    pub const K_24_8_FLOAT: u32 = 23;
    pub const K_16: u32 = 24;
    pub const K_16_16: u32 = 25;
    pub const K_16_16_16_16: u32 = 26;
    pub const K_16_EXPAND: u32 = 27;
    pub const K_16_16_EXPAND: u32 = 28;
    pub const K_16_16_16_16_EXPAND: u32 = 29;
    pub const K_16_FLOAT: u32 = 30;
    pub const K_16_16_FLOAT: u32 = 31;
    pub const K_16_16_16_16_FLOAT: u32 = 32;
    pub const K_32: u32 = 33;
    pub const K_32_FLOAT: u32 = 36;
    pub const K_32_32_FLOAT: u32 = 37;
    pub const K_32_32_32_32_FLOAT: u32 = 38;
    pub const K_DXN: u32 = 49;
    pub const K_8_8_8_8_AS_16_16_16_16: u32 = 50;
    pub const K_DXT1_AS_16_16_16_16: u32 = 51;
    pub const K_DXT2_3_AS_16_16_16_16: u32 = 52;
    pub const K_DXT4_5_AS_16_16_16_16: u32 = 53;
    pub const K_2_10_10_10_AS_16_16_16_16: u32 = 54;
    pub const K_DXT5A: u32 = 59;
    pub const K_8_8_8_8_GAMMA_EDRAM: u32 = 62;
    pub const K_2_10_10_10_FLOAT_EDRAM: u32 = 63;
}

/// What the renderer creates the Vulkan image as.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HostFormat {
    R8,
    Rg8,
    Rgba8,
    A2b10g10r10,
    R16,
    Rg16,
    Rgba16,
    R16f,
    Rg16f,
    Rgba16f,
    R32f,
    Rg32f,
    Rgba32f,
    Bc1,
    Bc2,
    Bc3,
    Bc4,
    Bc5,
}

impl HostFormat {
    /// Bytes per block (texel, or 4x4 block when compressed).
    pub fn block_bytes(self) -> usize {
        use HostFormat::*;
        match self {
            R8 => 1,
            Rg8 | R16 | R16f => 2,
            Rgba8 | A2b10g10r10 | Rg16 | Rg16f | R32f => 4,
            Rgba16 | Rgba16f | Rg32f | Bc1 | Bc4 => 8,
            Rgba32f | Bc2 | Bc3 | Bc5 => 16,
        }
    }
    pub fn compressed(self) -> bool {
        matches!(self, HostFormat::Bc1 | HostFormat::Bc2 | HostFormat::Bc3 | HostFormat::Bc4 | HostFormat::Bc5)
    }
}

/// How a guest format is stored and converted: bytes per block, block
/// size (1 or 4), the host format, and the conversion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormatInfo {
    pub bpb: u32,
    pub block: u32,
    pub host: HostFormat,
    pub convert: Convert,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Convert {
    Copy,
    R5G6B5,
    R1G5B5A5, // x 5 bits at 0, y 5 at 5, z 5 at 10, w 1 at 15
    R6G5B5,
    R4G4B4A4,
    Depth24Unorm,
    Depth24Float,
}

pub fn format_info(format: u32) -> Option<FormatInfo> {
    use HostFormat::*;
    let i = |bpb, host| Some(FormatInfo { bpb, block: 1, host, convert: Convert::Copy });
    let c = |bpb, convert| Some(FormatInfo { bpb, block: 1, host: Rgba8, convert });
    let bc = |bpb, host| Some(FormatInfo { bpb, block: 4, host, convert: Convert::Copy });
    match format {
        fmt::K_8 | fmt::K_8_A | fmt::K_8_B => i(1, R8),
        fmt::K_8_8 => i(2, Rg8),
        fmt::K_8_8_8_8 | fmt::K_8_8_8_8_A | fmt::K_8_8_8_8_AS_16_16_16_16 | fmt::K_8_8_8_8_GAMMA_EDRAM => i(4, Rgba8),
        fmt::K_2_10_10_10 | fmt::K_2_10_10_10_AS_16_16_16_16 => i(4, A2b10g10r10),
        fmt::K_5_6_5 => c(2, Convert::R5G6B5),
        fmt::K_1_5_5_5 => c(2, Convert::R1G5B5A5),
        fmt::K_6_5_5 => c(2, Convert::R6G5B5),
        fmt::K_4_4_4_4 => c(2, Convert::R4G4B4A4),
        fmt::K_DXT1 | fmt::K_DXT1_AS_16_16_16_16 => bc(8, Bc1),
        fmt::K_DXT2_3 | fmt::K_DXT2_3_AS_16_16_16_16 => bc(16, Bc2),
        fmt::K_DXT4_5 | fmt::K_DXT4_5_AS_16_16_16_16 => bc(16, Bc3),
        fmt::K_DXT5A => bc(8, Bc4),
        fmt::K_DXN => bc(16, Bc5),
        fmt::K_24_8 => Some(FormatInfo { bpb: 4, block: 1, host: R32f, convert: Convert::Depth24Unorm }),
        fmt::K_24_8_FLOAT => Some(FormatInfo { bpb: 4, block: 1, host: R32f, convert: Convert::Depth24Float }),
        fmt::K_16 | fmt::K_16_EXPAND => i(2, R16),
        fmt::K_16_16 | fmt::K_16_16_EXPAND => i(4, Rg16),
        fmt::K_16_16_16_16 | fmt::K_16_16_16_16_EXPAND => i(8, Rgba16),
        fmt::K_16_FLOAT => i(2, R16f),
        fmt::K_16_16_FLOAT => i(4, Rg16f),
        fmt::K_16_16_16_16_FLOAT => i(8, Rgba16f),
        fmt::K_32 | fmt::K_32_FLOAT => i(4, R32f),
        fmt::K_32_32_FLOAT => i(8, Rg32f),
        fmt::K_32_32_32_32_FLOAT => i(16, Rgba32f),
        _ => None,
    }
}

/// A texture fetch constant (6 dwords, xe_gpu_texture_fetch_t).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TextureFetch {
    pub kind: u32,
    pub clamp: [u32; 3],
    /// Texels (pitch field * 32).
    pub pitch: u32,
    pub tiled: bool,
    pub format: u32,
    pub endian: u32,
    pub base: u32,
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    /// 4 x 3 bits: X Y Z W, 0..3 = channel, 4 = 0, 5 = 1.
    pub swizzle: u32,
    pub mag_filter: u32,
    pub min_filter: u32,
    pub mip_filter: u32,
    pub aniso: u32,
    pub border_color: u32,
    /// 0 1D, 1 2D, 2 3D/stacked, 3 cube.
    pub dimension: u32,
    pub mip_min: u32,
    pub mip_max: u32,
    pub mip_address: u32,
    pub packed_mips: bool,
    pub signs: u32,
}

impl TextureFetch {
    pub fn decode(d: &[u32]) -> TextureFetch {
        let dimension = (d[5] >> 9) & 3;
        let (width, height, depth) = match dimension {
            0 => ((d[2] & 0xFF_FFFF) + 1, 1, 1),
            2 => ((d[2] & 0x7FF) + 1, ((d[2] >> 11) & 0x7FF) + 1, (d[2] >> 22) + 1),
            _ => ((d[2] & 0x1FFF) + 1, ((d[2] >> 13) & 0x1FFF) + 1, ((d[2] >> 26) & 0x3F) + 1),
        };
        TextureFetch {
            kind: d[0] & 3,
            signs: (d[0] >> 2) & 0xFF,
            clamp: [(d[0] >> 10) & 7, (d[0] >> 13) & 7, (d[0] >> 16) & 7],
            pitch: ((d[0] >> 22) & 0x1FF) * 32,
            tiled: d[0] >> 31 != 0,
            format: d[1] & 0x3F,
            endian: (d[1] >> 6) & 3,
            base: d[1] & 0xFFFF_F000,
            width,
            height,
            depth,
            swizzle: (d[3] >> 1) & 0xFFF,
            mag_filter: (d[3] >> 19) & 3,
            min_filter: (d[3] >> 21) & 3,
            mip_filter: (d[3] >> 23) & 3,
            aniso: (d[3] >> 25) & 7,
            border_color: d[5] & 3,
            dimension,
            mip_min: (d[4] >> 2) & 0xF,
            mip_max: (d[4] >> 6) & 0xF,
            mip_address: d[5] & 0xFFFF_F000,
            packed_mips: (d[5] >> 11) & 1 != 0,
        }
    }

    /// Bytes of guest memory the base level spans (with tiling padding).
    pub fn base_size(&self, info: &FormatInfo) -> u32 {
        let (pw, ph) = self.padded_blocks(info);
        pw * ph * info.bpb * if self.dimension == 3 { 6 } else { self.depth.max(1) }
    }

    /// Blocks per row and rows of blocks as stored.
    pub fn padded_blocks(&self, info: &FormatInfo) -> (u32, u32) {
        let b = info.block;
        let pitch = if self.pitch != 0 { self.pitch } else { (self.width + 31) & !31 };
        let pw = pitch.div_ceil(b);
        let h = self.height.div_ceil(b);
        let ph = if self.tiled { (h + 31) & !31 } else { h };
        (pw.max(1), ph.max(1))
    }
}

/// Reads `len` bytes of guest memory at `guest` (dword aligned) with the GPU
/// endian swap applied per dword: the bytes as the texture unit sees them.
pub fn read_swapped(guest: u32, len: u32, endian: u32) -> Vec<u8> {
    let words = len.div_ceil(4);
    let mut out = Vec::with_capacity(words as usize * 4);
    for i in 0..words {
        out.extend_from_slice(&tiling::gpu_load(guest + i * 4, endian).to_le_bytes());
    }
    out
}

fn expand(v: u32, bits: u32) -> u8 {
    let max = (1u32 << bits) - 1;
    ((v & max) * 255 / max) as u8
}

/// Untiles and converts one 2D image (slice) from `src` (swapped bytes, as
/// from `read_swapped`) into tightly packed host rows.
pub fn untile_convert(src: &[u8], t: &TextureFetch, info: &FormatInfo, width: u32, height: u32) -> Vec<u8> {
    let b = info.block;
    let (bw, bh) = (width.div_ceil(b), height.div_ceil(b));
    let (pitch_blocks, _) = t.padded_blocks(info);
    let bpb = info.bpb as usize;
    let log_bpb = info.bpb.trailing_zeros();
    let out_bpb = if info.convert == Convert::Copy || matches!(info.convert, Convert::Depth24Unorm | Convert::Depth24Float) {
        info.host.block_bytes()
    } else {
        4
    };
    let mut out = vec![0u8; (bw * bh) as usize * out_bpb];
    for y in 0..bh {
        for x in 0..bw {
            let block = if t.tiled { tiling::tiled_offset_2d(x, y, pitch_blocks, log_bpb) } else { y * pitch_blocks + x };
            let s = block as usize * bpb;
            let d = (y * bw + x) as usize * out_bpb;
            if s + bpb > src.len() {
                continue;
            }
            let texel = &src[s..s + bpb];
            match info.convert {
                Convert::Copy => out[d..d + bpb].copy_from_slice(texel),
                Convert::Depth24Unorm | Convert::Depth24Float => {
                    let v = u32::from_le_bytes(texel.try_into().unwrap()) >> 8;
                    let f = if info.convert == Convert::Depth24Unorm { v as f32 / 16_777_215.0 } else { float24_to_f32(v) };
                    out[d..d + 4].copy_from_slice(&f.to_le_bytes());
                }
                c => {
                    let v = u16::from_le_bytes([texel[0], texel[1]]) as u32;
                    let rgba = match c {
                        Convert::R5G6B5 => [expand(v, 5), expand(v >> 5, 6), expand(v >> 11, 5), 255],
                        Convert::R6G5B5 => [expand(v, 6), expand(v >> 6, 5), expand(v >> 11, 5), 255],
                        Convert::R1G5B5A5 => [expand(v, 5), expand(v >> 5, 5), expand(v >> 10, 5), expand(v >> 15, 1)],
                        _ => [expand(v, 4), expand(v >> 4, 4), expand(v >> 8, 4), expand(v >> 12, 4)],
                    };
                    out[d..d + 4].copy_from_slice(&rgba);
                }
            }
        }
    }
    out
}

/// The 20e4 float of D24FS8 (no sign, 4-bit exponent with bias 15, 20-bit
/// mantissa) as f32.
pub fn float24_to_f32(v: u32) -> f32 {
    let e = (v >> 20) & 0xF;
    let m = v & 0xF_FFFF;
    if e == 0 {
        m as f32 / (1u32 << 20) as f32 * 2f32.powi(-14)
    } else {
        (1.0 + m as f32 / (1u32 << 20) as f32) * 2f32.powi(e as i32 - 15)
    }
}

pub fn f32_to_float24(f: f32) -> u32 {
    let f = f.clamp(0.0, 1.999_999);
    if f < 2f32.powi(-14) {
        return (f / 2f32.powi(-14) * (1u32 << 20) as f32) as u32;
    }
    let bits = f.to_bits();
    let e = ((bits >> 23) & 0xFF) as i32 - 127 + 15;
    let m = (bits >> 3) & 0xF_FFFF;
    ((e as u32) << 20) | m
}

/// A content hash of guest bytes (64-bit FNV-1a over u64 words).
pub fn hash_bytes(b: &[u8]) -> u64 {
    // Four independent FNV-style lanes over 32-byte blocks (the multiply
    // latency, not memory, bounds a single lane), folded at the end.
    let mut lanes = [0xcbf2_9ce4_8422_2325u64, 0x8422_2325_cbf2_9ce4, 0x9e37_79b9_7f4a_7c15, 0xc2b2_ae3d_27d4_eb4f];
    let mut blocks = b.chunks_exact(32);
    for c in &mut blocks {
        for (i, l) in lanes.iter_mut().enumerate() {
            *l ^= u64::from_le_bytes(c[i * 8..i * 8 + 8].try_into().unwrap());
            *l = l.wrapping_mul(0x100_0000_01b3);
        }
    }
    let mut h = lanes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &l| (h ^ l).wrapping_mul(0x100_0000_01b3));
    let rest = blocks.remainder();
    let mut chunks = rest.chunks_exact(8);
    for c in &mut chunks {
        h ^= u64::from_le_bytes(c.try_into().unwrap());
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    for &x in chunks.remainder() {
        h ^= x as u64;
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetch_constant_fields() {
        // The game's front-buffer-ish fetch: tiled, pitch 1280, k_8_8_8_8, 8-in-32, 1280x720.
        let d = [1 << 31 | 40 << 22 | 2 << 10 | 2 << 13 | 2, 0x00C5_6000 | 2 << 6 | 6, 719 << 13 | 1279, 0x688 << 1 | 1 << 19 | 1 << 21, 0, 1 << 9];
        let t = TextureFetch::decode(&d);
        assert_eq!((t.kind, t.tiled, t.pitch, t.format, t.endian, t.base), (2, true, 1280, 6, 2, 0xC5_6000));
        assert_eq!((t.width, t.height, t.dimension), (1280, 720, 1));
        assert_eq!(t.clamp, [2, 2, 0]);
        assert_eq!((t.mag_filter, t.min_filter, t.mip_filter, t.swizzle), (1, 1, 0, 0x688));
        let info = format_info(t.format).unwrap();
        assert_eq!(t.padded_blocks(&info), (1280, 736));
        assert_eq!(t.base_size(&info), 1280 * 736 * 4);
        let dxt = format_info(fmt::K_DXT1).unwrap();
        assert_eq!((dxt.bpb, dxt.block, dxt.host), (8, 4, HostFormat::Bc1));
    }

    #[test]
    fn untile_matches_the_tiler() {
        crate::memory::init().unwrap();
        let (w, h) = (64u32, 40u32);
        let p = crate::heap::physical().alloc(64 * 64 * 4, 0x1000);
        for y in 0..h {
            for x in 0..w {
                tiling::gpu_store(p + tiling::tiled_offset_2d(x, y, 64, 2) * 4, 2, x | y << 8 | 0xAB << 24);
            }
        }
        let d = [1 << 31 | 2 << 22 | 2, p | 2 << 6 | 6, (h - 1) << 13 | (w - 1), 0, 0, 1 << 9];
        let t = TextureFetch::decode(&d);
        let info = format_info(t.format).unwrap();
        let src = read_swapped(p, t.base_size(&info), t.endian);
        let out = untile_convert(&src, &t, &info, w, h);
        for (x, y) in [(0, 0), (5, 1), (33, 17), (63, 39)] {
            let i = ((y * w + x) * 4) as usize;
            assert_eq!(&out[i..i + 4], &[x as u8, y as u8, 0, 0xAB], "{x},{y}");
        }
        crate::heap::physical().free(p);
    }

    #[test]
    fn small_formats_convert() {
        crate::memory::init().unwrap();
        let p = crate::heap::physical().alloc(4096, 0x1000);
        // Linear 2x1 k_5_6_5, 8-in-16: x = 31 (full), y = 0, z = 0; then pure blue.
        unsafe {
            crate::memory::st16(p, 0x001F);
            crate::memory::st16(p + 2, 0xF800);
        }
        let d = [1 << 22 | 2, p | 1 << 6 | fmt::K_5_6_5, 1, 0, 0, 1 << 9];
        let t = TextureFetch::decode(&d);
        let info = format_info(t.format).unwrap();
        let out = untile_convert(&read_swapped(p, 64, t.endian), &t, &info, 2, 1);
        assert_eq!(&out[..8], &[255, 0, 0, 255, 0, 0, 255, 255]);
        crate::heap::physical().free(p);
    }

    #[test]
    fn float24_round_trips() {
        for f in [0.0f32, 0.5, 1.0, 0.123_456, 1e-5] {
            let back = float24_to_f32(f32_to_float24(f));
            assert!((back - f).abs() <= f * 1e-5 + 1e-9, "{f} -> {back}");
        }
        assert_eq!(f32_to_float24(1.0), 15 << 20);
    }
}
