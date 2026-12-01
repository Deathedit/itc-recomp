//! Texture fetch constants, Xenos texture formats, the guest layout of a
//! texture (levels, packed mip tails, cube faces, volume slices), and the
//! CPU untile / convert that turns guest texture memory into linear data in
//! a format Vulkan samples. Layout rules from Xenia (texture_util.cc,
//! texture_address.h), as ported in the author's earlier recomps.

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
    pub const K_CR_Y1_CB_Y0_REP: u32 = 11;
    pub const K_Y1_CR_Y0_CB_REP: u32 = 12;
    pub const K_16_16_EDRAM: u32 = 13;
    pub const K_8_8_8_8_A: u32 = 14;
    pub const K_4_4_4_4: u32 = 15;
    pub const K_10_11_11: u32 = 16;
    pub const K_11_11_10: u32 = 17;
    pub const K_DXT1: u32 = 18;
    pub const K_DXT2_3: u32 = 19;
    pub const K_DXT4_5: u32 = 20;
    pub const K_16_16_16_16_EDRAM: u32 = 21;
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
    pub const K_32_32: u32 = 34;
    pub const K_32_32_32_32: u32 = 35;
    pub const K_32_FLOAT: u32 = 36;
    pub const K_32_32_FLOAT: u32 = 37;
    pub const K_32_32_32_32_FLOAT: u32 = 38;
    pub const K_DXN: u32 = 49;
    pub const K_8_8_8_8_AS_16_16_16_16: u32 = 50;
    pub const K_DXT1_AS_16_16_16_16: u32 = 51;
    pub const K_DXT2_3_AS_16_16_16_16: u32 = 52;
    pub const K_DXT4_5_AS_16_16_16_16: u32 = 53;
    pub const K_2_10_10_10_AS_16_16_16_16: u32 = 54;
    pub const K_10_11_11_AS_16_16_16_16: u32 = 55;
    pub const K_11_11_10_AS_16_16_16_16: u32 = 56;
    pub const K_DXT3A: u32 = 58;
    pub const K_DXT5A: u32 = 59;
    pub const K_CTX1: u32 = 60;
    pub const K_DXT3A_AS_1_1_1_1: u32 = 61;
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
    /// Signed variants (the fetch constant's X sign mode is "signed").
    R8s,
    Rg8s,
    Rgba8s,
    R16s,
    Rg16s,
    Rgba16s,
    Bc4s,
    Bc5s,
}

impl HostFormat {
    /// Bytes per block (texel, or 4x4 block when compressed).
    pub fn block_bytes(self) -> usize {
        use HostFormat::*;
        match self {
            R8 | R8s => 1,
            Rg8 | Rg8s | R16 | R16s | R16f => 2,
            Rgba8 | Rgba8s | A2b10g10r10 | Rg16 | Rg16s | Rg16f | R32f => 4,
            Rgba16 | Rgba16s | Rgba16f | Rg32f | Bc1 | Bc4 | Bc4s => 8,
            Rgba32f | Bc2 | Bc3 | Bc5 | Bc5s => 16,
        }
    }
    pub fn compressed(self) -> bool {
        use HostFormat::*;
        matches!(self, Bc1 | Bc2 | Bc3 | Bc4 | Bc5 | Bc4s | Bc5s)
    }
    /// The signed variant, if the format has one.
    pub fn signed(self) -> Option<HostFormat> {
        use HostFormat::*;
        Some(match self {
            R8 => R8s,
            Rg8 => Rg8s,
            Rgba8 => Rgba8s,
            R16 => R16s,
            Rg16 => Rg16s,
            Rgba16 => Rgba16s,
            Bc4 => Bc4s,
            Bc5 => Bc5s,
            _ => return None,
        })
    }
    /// Texels per block edge (4 for BC formats).
    pub fn block_size(self) -> u32 {
        if self.compressed() { 4 } else { 1 }
    }
}

/// How a guest format is stored and converted: bytes per block, block
/// size in texels, the host format, and the conversion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FormatInfo {
    pub bpb: u32,
    pub block_w: u32,
    pub block_h: u32,
    pub host: HostFormat,
    pub convert: Convert,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Convert {
    /// The (swapped) guest block is the host block.
    Copy,
    /// 16-bit packed to RGBA8: x 5 bits at 0, y 6 at 5, z 5 at 11.
    R5G6B5,
    R1G5B5A5, // x 5 bits at 0, y 5 at 5, z 5 at 10, w 1 at 15
    R6G5B5,
    R4G4B4A4,
    /// 32-bit packed to RGBA16 unorm: x 11, y 11, z 10 bits from the low end.
    R11G11B10,
    /// x 10, y 11, z 11.
    R10G11B11,
    Depth24Unorm,
    Depth24Float,
    /// 4-bit alpha blocks to R8.
    Dxt3a,
    /// Two RG8 endpoints + 2-bit indices to RG8.
    Ctx1,
    /// 4:2:2 Y'CbCr pairs to RGBA8 with R = Cr, G = Y, B = Cb (as Vulkan's
    /// 422 formats sample, without colour conversion): Y1 Cr Y0 Cb from the
    /// high byte, or (`Cr_Y1_Cb_Y0`) the other order.
    Y1CrY0Cb,
    CrY1CbY0,
}

impl FormatInfo {
    /// Bytes per host texel/block of the converted data.
    pub fn host_bytes(&self) -> usize {
        self.host.block_bytes()
    }
    /// Host texels written per guest block (horizontally, vertically).
    pub fn host_texels_per_block(&self) -> (u32, u32) {
        if self.host.compressed() { (1, 1) } else { (self.block_w, self.block_h) }
    }
}

pub fn format_info(format: u32) -> Option<FormatInfo> {
    use HostFormat::*;
    let i = |bpb, host| Some(FormatInfo { bpb, block_w: 1, block_h: 1, host, convert: Convert::Copy });
    let c = |bpb, host, convert| Some(FormatInfo { bpb, block_w: 1, block_h: 1, host, convert });
    let bc = |bpb, host, convert| Some(FormatInfo { bpb, block_w: 4, block_h: 4, host, convert });
    match format {
        fmt::K_8 | fmt::K_8_A | fmt::K_8_B => i(1, R8),
        fmt::K_8_8 => i(2, Rg8),
        fmt::K_8_8_8_8 | fmt::K_8_8_8_8_A | fmt::K_8_8_8_8_AS_16_16_16_16 | fmt::K_8_8_8_8_GAMMA_EDRAM => i(4, Rgba8),
        fmt::K_2_10_10_10 | fmt::K_2_10_10_10_AS_16_16_16_16 => i(4, A2b10g10r10),
        fmt::K_5_6_5 => c(2, Rgba8, Convert::R5G6B5),
        fmt::K_1_5_5_5 => c(2, Rgba8, Convert::R1G5B5A5),
        fmt::K_6_5_5 => c(2, Rgba8, Convert::R6G5B5),
        fmt::K_4_4_4_4 => c(2, Rgba8, Convert::R4G4B4A4),
        fmt::K_10_11_11 | fmt::K_10_11_11_AS_16_16_16_16 => c(4, Rgba16, Convert::R11G11B10),
        fmt::K_11_11_10 | fmt::K_11_11_10_AS_16_16_16_16 => c(4, Rgba16, Convert::R10G11B11),
        fmt::K_Y1_CR_Y0_CB_REP => Some(FormatInfo { bpb: 4, block_w: 2, block_h: 1, host: Rgba8, convert: Convert::Y1CrY0Cb }),
        fmt::K_CR_Y1_CB_Y0_REP => Some(FormatInfo { bpb: 4, block_w: 2, block_h: 1, host: Rgba8, convert: Convert::CrY1CbY0 }),
        fmt::K_DXT1 | fmt::K_DXT1_AS_16_16_16_16 => bc(8, Bc1, Convert::Copy),
        fmt::K_DXT2_3 | fmt::K_DXT2_3_AS_16_16_16_16 => bc(16, Bc2, Convert::Copy),
        fmt::K_DXT4_5 | fmt::K_DXT4_5_AS_16_16_16_16 => bc(16, Bc3, Convert::Copy),
        fmt::K_DXT5A => bc(8, Bc4, Convert::Copy),
        fmt::K_DXN => bc(16, Bc5, Convert::Copy),
        fmt::K_DXT3A | fmt::K_DXT3A_AS_1_1_1_1 => bc(8, R8, Convert::Dxt3a),
        fmt::K_CTX1 => bc(8, Rg8, Convert::Ctx1),
        fmt::K_24_8 => c(4, R32f, Convert::Depth24Unorm),
        fmt::K_24_8_FLOAT => c(4, R32f, Convert::Depth24Float),
        fmt::K_16 => i(2, R16),
        fmt::K_16_16 | fmt::K_16_16_EDRAM => i(4, Rg16),
        fmt::K_16_16_16_16 | fmt::K_16_16_16_16_EDRAM => i(8, Rgba16),
        // _EXPAND formats hold half floats in practice (Xenia does the same).
        fmt::K_16_FLOAT | fmt::K_16_EXPAND => i(2, R16f),
        fmt::K_16_16_FLOAT | fmt::K_16_16_EXPAND => i(4, Rg16f),
        fmt::K_16_16_16_16_FLOAT | fmt::K_16_16_16_16_EXPAND => i(8, Rgba16f),
        fmt::K_32 | fmt::K_32_FLOAT => i(4, R32f),
        fmt::K_32_32 | fmt::K_32_32_FLOAT => i(8, Rg32f),
        fmt::K_32_32_32_32 | fmt::K_32_32_32_32_FLOAT => i(16, Rgba32f),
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
    /// Volume slices, stacked layers, or 6 for cubes.
    pub depth: u32,
    pub stacked: bool,
    /// 4 x 3 bits: X Y Z W, 0..3 = channel, 4 = 0, 5 = 1.
    pub swizzle: u32,
    pub mag_filter: u32,
    pub min_filter: u32,
    /// 0 point, 1 linear, 2 base map (no mips), 3 from the fetch constant.
    pub mip_filter: u32,
    pub aniso: u32,
    pub border_color: u32,
    /// 0 1D, 1 2D, 2 3D, 3 cube.
    pub dimension: u32,
    pub mip_min: u32,
    pub mip_max: u32,
    /// LOD bias in 1/32 (signed 10 bits).
    pub lod_bias: i32,
    pub mip_address: u32,
    pub packed_mips: bool,
    pub signs: u32,
}

impl TextureFetch {
    pub fn decode(d: &[u32]) -> TextureFetch {
        let dimension = (d[5] >> 9) & 3;
        let stacked = (d[1] >> 10) & 1 != 0;
        let (width, height, depth) = match dimension {
            0 => ((d[2] & 0xFF_FFFF) + 1, 1, 1),
            2 => ((d[2] & 0x7FF) + 1, ((d[2] >> 11) & 0x7FF) + 1, ((d[2] >> 22) & 0x3FF) + 1),
            3 => ((d[2] & 0x1FFF) + 1, ((d[2] >> 13) & 0x1FFF) + 1, 6),
            _ => ((d[2] & 0x1FFF) + 1, ((d[2] >> 13) & 0x1FFF) + 1, if stacked { (d[2] >> 26) + 1 } else { 1 }),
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
            stacked,
            swizzle: (d[3] >> 1) & 0xFFF,
            mag_filter: (d[3] >> 19) & 3,
            min_filter: (d[3] >> 21) & 3,
            mip_filter: (d[3] >> 23) & 3,
            aniso: (d[3] >> 25) & 7,
            border_color: d[5] & 3,
            dimension,
            mip_min: (d[4] >> 2) & 0xF,
            mip_max: (d[4] >> 6) & 0xF,
            lod_bias: ((d[4] >> 12) as i32) << 22 >> 22,
            mip_address: d[5] & 0xFFFF_F000,
            packed_mips: (d[5] >> 11) & 1 != 0,
        }
    }

    /// Levels the fetch asks for (down to 1x1 at most).
    pub fn level_count(&self) -> u32 {
        let mut largest = self.width.max(self.height);
        if self.dimension == 2 {
            largest = largest.max(self.depth);
        }
        (self.mip_max + 1).min(32 - largest.leading_zeros()).max(1)
    }

    /// Whether the X component is signed (sign mode 1), so the host format's
    /// signed variant applies.
    pub fn signed(&self) -> bool {
        self.signs & 3 == 1
    }
}

/// One level's place in guest memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Level {
    /// Texels as stored (levels above 0: from the power-of-two base size).
    pub width: u32,
    pub height: u32,
    pub width_blocks: u32,
    pub height_blocks: u32,
    /// Physical address of slice 0 of its storage.
    pub address: u32,
    pub pitch_blocks: u32,
    /// Bytes between slices (faces, layers).
    pub slice_size: u32,
    /// Bytes of storage this level owns (0 inside a packed tail).
    pub storage_size: u32,
    /// Blocks, inside a packed mip tail's tile.
    pub offset_x: u32,
    pub offset_y: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    pub info: FormatInfo,
    /// Faces (6), layers, or volume slices.
    pub slices: u32,
    pub volume: bool,
    pub cube: bool,
    pub levels: Vec<Level>,
}

fn log2_ceil(v: u32) -> u32 {
    if v <= 1 { 0 } else { 32 - (v - 1).leading_zeros() }
}

/// Where level `level` of a packed mip tail starts inside the tail's tile,
/// in texels; `width`/`height` are level 0's (Xenia GetPackedMipOffset).
pub fn packed_mip_offset(width: u32, height: u32, level: u32) -> (u32, u32) {
    let (lw, lh) = (log2_ceil(width), log2_ceil(height));
    let size = lw.min(lh);
    let base = size.saturating_sub(4);
    let packed = level - base;
    if packed < 3 {
        if lw > lh { (0, 16 >> packed) } else { (16 >> packed, 0) }
    } else if lw > lh {
        ((1u32 << (lw - base)) >> (packed - 2), 0)
    } else {
        (0, (1u32 << (lh - base)) >> (packed - 2))
    }
}

/// Byte offset of block (x, y, z) in a tiled volume `pitch` blocks wide and
/// `height` high (Xenia texture_address.h Tiled3D).
pub fn tiled_offset_3d(x: u32, y: u32, z: u32, pitch: u32, height: u32, log_bpb: u32) -> u32 {
    let (x, y, z) = (x as u64, y as u64, z as u64);
    let pitch = ((pitch + 31) & !31) as u64;
    let height = ((height + 31) & !31) as u64;
    let outer = (((z >> 2) * (height >> 4) + (y >> 4)) * (pitch >> 5) + (x >> 5)) << 7;
    let inner = ((z & 3) << 5) | (((y >> 1) & 3) << 3) | (x & 7);
    let bytes = (outer | inner) << log_bpb;
    let bank = ((y >> 3) ^ (z >> 2)) & 1;
    let pipe = ((x >> 3) & 3) ^ (bank << 1);
    (((y & 1) << 4) | (pipe << 6) | (bank << 11) | (bytes & 0xF) | ((bytes & 0x10) << 1) | ((bytes & 0xE0) << 3) | ((bytes >> 8) << 12)) as u32
}

/// The guest layout of a texture: every level's storage (mips at
/// `mip_address`, the tail packed into one tile when `packed_mips`).
pub fn layout(t: &TextureFetch) -> Result<Layout, String> {
    let info = format_info(t.format).ok_or_else(|| format!("format {}", t.format))?;
    let volume = t.dimension == 2;
    let cube = t.dimension == 3;
    if t.tiled && !info.bpb.is_power_of_two() {
        return Err("tiled with a non-power-of-two block".into());
    }
    if volume && t.tiled && (info.block_w != 1 || info.block_h != 1) {
        return Err("tiled 3D texture of a block format".into());
    }
    let slices = t.depth.max(1);
    let (lw, lh) = (log2_ceil(t.width), log2_ceil(t.height));
    let packed_base = if t.packed_mips { lw.min(lh).saturating_sub(4) } else { u32::MAX };
    let level_w = |l: u32| if l == 0 { t.width } else { ((1u32 << lw) >> l).max(1) };
    let level_h = |l: u32| if l == 0 { t.height } else { ((1u32 << lh) >> l).max(1) };
    let count = if volume { 1 } else { t.level_count() };
    let mut levels = Vec::new();
    let mut cursor = t.mip_address & 0x1FFF_FFFF;
    let mut tail = Level::default();
    for l in 0..count {
        let mut out = Level { width: level_w(l), height: level_h(l), ..Default::default() };
        out.width_blocks = out.width.div_ceil(info.block_w);
        out.height_blocks = out.height.div_ceil(info.block_h);
        if l > packed_base {
            out.address = tail.address;
            out.pitch_blocks = tail.pitch_blocks;
            out.slice_size = tail.slice_size;
        } else {
            let mut pitch = if l == 0 { (t.pitch / info.block_w).max(out.width_blocks) } else { out.width_blocks };
            pitch = if t.tiled { (pitch + 31) & !31 } else { (pitch * info.bpb).next_multiple_of(256) / info.bpb };
            let rows = pitch as u64 * info.bpb as u64 * out.height_blocks.next_multiple_of(32) as u64;
            let (slice, storage) = if volume {
                (rows, (rows * if t.tiled { slices.next_multiple_of(4) } else { slices } as u64).next_multiple_of(4096))
            } else {
                let s = rows.next_multiple_of(4096);
                (s, s * slices as u64)
            };
            if storage > 1 << 29 {
                return Err(format!("too large: {}x{}, {} slices", t.width, t.height, slices));
            }
            out.pitch_blocks = pitch;
            out.slice_size = slice as u32;
            out.storage_size = storage as u32;
            if l == 0 {
                out.address = t.base & 0x1FFF_FFFF;
            } else {
                if t.mip_address == 0 {
                    break; // no mip storage: only the base
                }
                out.address = cursor;
                cursor += out.storage_size;
            }
            if l == packed_base {
                tail = out;
            }
        }
        if l >= packed_base {
            let (x, y) = packed_mip_offset(t.width, t.height, l);
            out.offset_x = x / info.block_w;
            out.offset_y = y / info.block_h;
        }
        if out.address as u64 + out.storage_size as u64 > 1 << 29 {
            return Err("past the end of physical memory".into());
        }
        levels.push(out);
    }
    Ok(Layout { info, slices, volume, cube, levels })
}

impl Layout {
    /// The physical byte ranges the texture reads: the base level's storage
    /// and the mips' (contiguous from the first mip).
    pub fn ranges(&self) -> Vec<(u32, u32)> {
        let mut out = Vec::new();
        let (mut ms, mut me) = (u32::MAX, 0);
        for (i, l) in self.levels.iter().enumerate() {
            if l.storage_size == 0 {
                continue;
            }
            if i == 0 {
                out.push((l.address, l.address + l.storage_size));
            } else {
                ms = ms.min(l.address);
                me = me.max(l.address + l.storage_size);
            }
        }
        if ms < me {
            out.push((ms, me));
        }
        out
    }

    /// The Vulkan image's level count (levels whose storage exists).
    pub fn level_count(&self) -> u32 {
        self.levels.len() as u32
    }
}

/// One converted subresource: level, slice (face/layer, or every volume
/// slice at once), where its rows start in the data, and the row length in
/// host texels (for `bufferRowLength`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Subresource {
    pub level: u32,
    pub slice: u32,
    pub offset: usize,
    pub row_texels: u32,
    /// Host rows (of blocks, for compressed formats) per slice.
    pub rows: u32,
    pub row_bytes: usize,
}

/// Reads `len` bytes of guest memory at `guest` (dword aligned) with the GPU
/// endian swap applied per dword: the bytes as the texture unit sees them.
pub fn read_swapped(guest: u32, len: u32, endian: u32) -> Vec<u8> {
    let words = len.div_ceil(4) as usize;
    let mut out = vec![0u8; words * 4];
    let src = unsafe { crate::memory::slice(guest, words * 4) };
    for (o, s) in out.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
        let v = u32::from_le_bytes(s.try_into().unwrap());
        o.copy_from_slice(&tiling::gpu_swap(v, endian).to_le_bytes());
    }
    out
}

fn expand(v: u32, bits: u32) -> u8 {
    let max = (1u32 << bits) - 1;
    (((v & max) * 255 + max / 2) / max) as u8
}

fn expand16(v: u32, bits: u32) -> u16 {
    let max = (1u64 << bits) - 1;
    (((v as u64 & max) * 65535 + max / 2) / max) as u16
}

/// Converts one guest block (swapped bytes) into host texels at `out`
/// (row `row_bytes` apart, for blocks that expand to several texels).
fn convert_block(info: &FormatInfo, texel: &[u8], out: &mut [u8], at: usize, row_bytes: usize) {
    let hb = info.host_bytes();
    match info.convert {
        Convert::Copy => out[at..at + texel.len()].copy_from_slice(texel),
        Convert::Depth24Unorm | Convert::Depth24Float => {
            let v = u32::from_le_bytes(texel.try_into().unwrap()) >> 8;
            let f = if info.convert == Convert::Depth24Unorm { v as f32 / 16_777_215.0 } else { float24_to_f32(v) };
            out[at..at + 4].copy_from_slice(&f.to_le_bytes());
        }
        Convert::R11G11B10 | Convert::R10G11B11 => {
            let v = u32::from_le_bytes(texel.try_into().unwrap());
            let (a, b) = if info.convert == Convert::R11G11B10 { (11, 11) } else { (10, 11) };
            let c = [expand16(v, a), expand16(v >> a, b), expand16(v >> (a + b), 32 - a - b), 65535];
            for (i, x) in c.iter().enumerate() {
                out[at + i * 2..at + i * 2 + 2].copy_from_slice(&x.to_le_bytes());
            }
        }
        Convert::Y1CrY0Cb | Convert::CrY1CbY0 => {
            let (y0, cb, y1, cr) = if info.convert == Convert::Y1CrY0Cb {
                (texel[1], texel[0], texel[3], texel[2])
            } else {
                (texel[0], texel[1], texel[2], texel[3])
            };
            out[at..at + 4].copy_from_slice(&[cr, y0, cb, 255]);
            out[at + 4..at + 8].copy_from_slice(&[cr, y1, cb, 255]);
        }
        Convert::Dxt3a => {
            let bits = u64::from_le_bytes(texel.try_into().unwrap());
            for i in 0..16 {
                out[at + (i / 4) * row_bytes + i % 4] = (((bits >> (i * 4)) & 0xF) * 17) as u8;
            }
        }
        Convert::Ctx1 => {
            let (r0, g0, r1, g1) = (texel[0] as u32, texel[1] as u32, texel[2] as u32, texel[3] as u32);
            let idx = u32::from_le_bytes(texel[4..8].try_into().unwrap());
            let pal = [[r0, g0], [r1, g1], [(2 * r0 + r1) / 3, (2 * g0 + g1) / 3], [(r0 + 2 * r1) / 3, (g0 + 2 * g1) / 3]];
            for i in 0..16 {
                let c = pal[((idx >> (i * 2)) & 3) as usize];
                let o = at + (i / 4) * row_bytes + (i % 4) * 2;
                out[o] = c[0] as u8;
                out[o + 1] = c[1] as u8;
            }
        }
        c => {
            let v = u16::from_le_bytes([texel[0], texel[1]]) as u32;
            let rgba = match c {
                Convert::R5G6B5 => [expand(v, 5), expand(v >> 5, 6), expand(v >> 11, 5), 255],
                Convert::R6G5B5 => [expand(v, 6), expand(v >> 6, 5), expand(v >> 11, 5), 255],
                Convert::R1G5B5A5 => [expand(v, 5), expand(v >> 5, 5), expand(v >> 10, 5), expand(v >> 15, 1)],
                _ => [expand(v, 4), expand(v >> 4, 4), expand(v >> 8, 4), expand(v >> 12, 4)],
            };
            out[at..at + hb].copy_from_slice(&rgba);
        }
    }
}

/// Untiles and converts one 2D slice of a level: `src` holds the swapped
/// bytes of that slice's storage (from its start); rows of host texels go to
/// `out` at `row_bytes` apart.
pub fn untile_level(src: &[u8], info: &FormatInfo, tiled: bool, level: &Level, out: &mut [u8], row_bytes: usize) {
    let bpb = info.bpb as usize;
    let log_bpb = info.bpb.trailing_zeros();
    let (tx, ty) = info.host_texels_per_block();
    let hb = info.host_bytes();
    for y in 0..level.height_blocks {
        let gy = y + level.offset_y;
        for x in 0..level.width_blocks {
            let gx = x + level.offset_x;
            let block = if tiled { tiling::tiled_offset_2d(gx, gy, level.pitch_blocks, log_bpb) } else { gy * level.pitch_blocks + gx };
            let s = block as usize * bpb;
            if s + bpb > src.len() {
                continue;
            }
            let at = (y * ty) as usize * row_bytes + (x * tx) as usize * hb;
            convert_block(info, &src[s..s + bpb], out, at, row_bytes);
        }
    }
}

/// The CPU conversion of a whole texture: tightly ordered subresources
/// (256-byte aligned) for `vkCmdCopyBufferToImage`.
pub fn convert(t: &TextureFetch, layout: &Layout) -> (Vec<u8>, Vec<Subresource>) {
    let info = &layout.info;
    let (tx, ty) = info.host_texels_per_block();
    let hb = info.host_bytes();
    let mut data = Vec::new();
    let mut subs = Vec::new();
    for (li, level) in layout.levels.iter().enumerate() {
        let row_texels = level.width_blocks * tx * if info.host.compressed() { 4 } else { 1 };
        let row_bytes = (level.width_blocks * tx) as usize * hb;
        let rows = level.height_blocks * ty;
        let slice_bytes = row_bytes * rows as usize;
        if layout.volume {
            // All slices in one region (row by row, slice by slice).
            let offset = data.len().next_multiple_of(256);
            data.resize(offset + slice_bytes * layout.slices as usize, 0);
            let storage = read_swapped(crate::memory::physical_to_guest(level.address), level.storage_size, t.endian);
            let log_bpb = info.bpb.trailing_zeros();
            let bpb = info.bpb as usize;
            for z in 0..layout.slices {
                let out = &mut data[offset + slice_bytes * z as usize..offset + slice_bytes * (z as usize + 1)];
                if t.tiled {
                    for y in 0..level.height_blocks {
                        for x in 0..level.width_blocks {
                            let s = tiled_offset_3d(x, y, z, level.pitch_blocks, level.height_blocks, log_bpb) as usize;
                            if s + bpb <= storage.len() {
                                let at = y as usize * row_bytes + x as usize * hb;
                                convert_block(info, &storage[s..s + bpb], out, at, row_bytes);
                            }
                        }
                    }
                } else {
                    let start = (z * level.slice_size) as usize;
                    if start < storage.len() {
                        untile_level(&storage[start..], info, false, level, out, row_bytes);
                    }
                }
            }
            subs.push(Subresource { level: li as u32, slice: 0, offset, row_texels, rows, row_bytes });
            continue;
        }
        for slice in 0..layout.slices {
            let offset = data.len().next_multiple_of(256);
            data.resize(offset + slice_bytes, 0);
            let addr = level.address + slice * level.slice_size;
            let src = read_swapped(crate::memory::physical_to_guest(addr), level.slice_size, t.endian);
            untile_level(&src, info, t.tiled, level, &mut data[offset..offset + slice_bytes], row_bytes);
            subs.push(Subresource { level: li as u32, slice, offset, row_texels, rows, row_bytes });
        }
    }
    (data, subs)
}

/// Untiles and converts level 0, slice 0 (tests, the test shaders).
pub fn untile_convert(src: &[u8], t: &TextureFetch, info: &FormatInfo, width: u32, height: u32) -> Vec<u8> {
    let mut t = *t;
    t.width = width;
    t.height = height;
    t.packed_mips = false;
    t.mip_max = 0;
    let Ok(l) = layout(&t) else { return Vec::new() };
    let level = l.levels[0];
    let (tx, ty) = info.host_texels_per_block();
    let row_bytes = (level.width_blocks * tx) as usize * info.host_bytes();
    let mut out = vec![0u8; row_bytes * (level.height_blocks * ty) as usize];
    untile_level(src, info, t.tiled, &level, &mut out, row_bytes);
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
        assert_eq!((t.width, t.height, t.depth, t.dimension), (1280, 720, 1, 1));
        assert_eq!(t.clamp, [2, 2, 0]);
        assert_eq!((t.mag_filter, t.min_filter, t.mip_filter, t.swizzle), (1, 1, 0, 0x688));
        let l = layout(&t).unwrap();
        assert_eq!(l.levels.len(), 1);
        assert_eq!((l.levels[0].pitch_blocks, l.levels[0].storage_size), (1280, 1280 * 736 * 4));
        let dxt = format_info(fmt::K_DXT1).unwrap();
        assert_eq!((dxt.bpb, dxt.block_w, dxt.host), (8, 4, HostFormat::Bc1));
        // LOD bias is signed: -1.0 = -32.
        let mut d4 = d;
        d4[4] = ((-32i32 as u32) & 0x3FF) << 12 | 5 << 6;
        let t = TextureFetch::decode(&d4);
        assert_eq!((t.lod_bias, t.mip_max), (-32, 5));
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
        let l = layout(&t).unwrap();
        let (data, subs) = convert(&t, &l);
        assert_eq!(subs.len(), 1);
        for (x, y) in [(0, 0), (5, 1), (33, 17), (63, 39)] {
            let i = ((y * w + x) * 4) as usize;
            assert_eq!(&data[i..i + 4], &[x as u8, y as u8, 0, 0xAB], "{x},{y}");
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
    fn packed_formats_convert() {
        let mut out = [0u8; 8];
        // 10_11_11: x = 11 bits all set, y = 0, z = 10 bits all set.
        let v: u32 = 0x7FF | 0x3FF << 22;
        convert_block(&format_info(fmt::K_10_11_11).unwrap(), &v.to_le_bytes(), &mut out, 0, 8);
        assert_eq!(out, [255, 255, 0, 0, 255, 255, 255, 255]);
        // 11_11_10: x = 10 bits half (0x200 -> ~0.5), y = 0, z = 0.
        convert_block(&format_info(fmt::K_11_11_10).unwrap(), &0x200u32.to_le_bytes(), &mut out, 0, 8);
        assert_eq!(u16::from_le_bytes([out[0], out[1]]), 32800);
        // Y1 Cr Y0 Cb from the high byte: Cb = 0x10, Y0 = 0x20, Cr = 0x30, Y1 = 0x40.
        let mut rgba = [0u8; 8];
        convert_block(&format_info(fmt::K_Y1_CR_Y0_CB_REP).unwrap(), &[0x10, 0x20, 0x30, 0x40], &mut rgba, 0, 8);
        assert_eq!(rgba, [0x30, 0x20, 0x10, 255, 0x30, 0x40, 0x10, 255]);
    }

    #[test]
    fn block_formats_decode() {
        // DXT3A: texel i has alpha nibble i (row by row).
        let mut bits = 0u64;
        for i in 0..16u64 {
            bits |= i << (i * 4);
        }
        let mut out = [0u8; 16];
        convert_block(&format_info(fmt::K_DXT3A).unwrap(), &bits.to_le_bytes(), &mut out, 0, 4);
        assert_eq!(out[5], 5 * 17);
        assert_eq!(out[15], 255);
        // CTX1: endpoints (0,0) and (255,90), index 1 for texel 0, 2 for texel 1.
        let mut block = [0u8, 0, 255, 90, 0, 0, 0, 0];
        block[4] = 0b1001;
        let mut rg = [0u8; 32];
        convert_block(&format_info(fmt::K_CTX1).unwrap(), &block, &mut rg, 0, 8);
        assert_eq!(&rg[0..4], &[255, 90, 85, 30]);
    }

    #[test]
    fn mip_layout() {
        // 256x256 DXT1 tiled, 9 levels, packed tail, mips at 0x200000.
        let d = [1 << 31 | 8 << 22 | 2, 0x10_0000 | 2 << 6 | fmt::K_DXT1, 255 << 13 | 255, 0, 8 << 6, 0x20_0000 | 1 << 11 | 1 << 9];
        let t = TextureFetch::decode(&d);
        assert_eq!(t.level_count(), 9);
        let l = layout(&t).unwrap();
        assert_eq!(l.levels.len(), 9);
        // Level 0: 64x64 blocks of 8 bytes, 4 KiB aligned.
        assert_eq!((l.levels[0].address, l.levels[0].storage_size), (0x10_0000, 64 * 64 * 8));
        // Level 1 (128x128 = 32x32 blocks) at the mip address.
        assert_eq!((l.levels[1].address, l.levels[1].pitch_blocks), (0x20_0000, 32));
        // The tail starts at level 4 (16x16) and holds everything after it.
        assert_eq!(l.levels[4].storage_size, 32 * 32 * 8);
        assert_eq!(l.levels[5].address, l.levels[4].address);
        assert_eq!(l.levels[5].storage_size, 0);
        // Square: 16x16 at x 16, 8x8 at x 8 (texels; blocks are 4 wide).
        assert_eq!((l.levels[4].offset_x, l.levels[4].offset_y), (4, 0));
        assert_eq!((l.levels[5].offset_x, l.levels[5].offset_y), (2, 0));
        assert_eq!(packed_mip_offset(256, 256, 7), (0, 8));
        let r = l.ranges();
        assert_eq!(r[0], (0x10_0000, 0x10_0000 + 64 * 64 * 8));
        assert_eq!(r[1].0, 0x20_0000);
        assert_eq!(r[1].1, l.levels[4].address + l.levels[4].storage_size);
        // No mip address: the base only.
        let mut d2 = d;
        d2[5] = 1 << 11 | 1 << 9;
        assert_eq!(layout(&TextureFetch::decode(&d2)).unwrap().levels.len(), 1);
    }

    #[test]
    fn cube_and_volume_layout() {
        // A 64x64 k_8_8_8_8 cube: 6 faces, each a 4 KiB-aligned slice.
        let d = [1 << 31 | 2 << 22 | 2, 0x30_0000 | 2 << 6 | fmt::K_8_8_8_8, 63 << 13 | 63, 0, 0, 3 << 9];
        let t = TextureFetch::decode(&d);
        assert_eq!((t.dimension, t.depth), (3, 6));
        let l = layout(&t).unwrap();
        assert!(l.cube);
        assert_eq!((l.slices, l.levels[0].slice_size), (6, 64 * 64 * 4));
        assert_eq!(l.ranges(), vec![(0x30_0000, 0x30_0000 + 6 * 64 * 64 * 4)]);
        // Each face converts from its own slice.
        crate::memory::init().unwrap();
        let p = crate::heap::physical().alloc(6 * 64 * 64 * 4, 0x1000);
        for face in 0..6u32 {
            tiling::gpu_store(p + face * 64 * 64 * 4, 2, 0x1100_0000 * (face + 1));
        }
        let mut d = d;
        d[1] = p | 2 << 6 | fmt::K_8_8_8_8;
        let t = TextureFetch::decode(&d);
        let l = layout(&t).unwrap();
        let (data, subs) = convert(&t, &l);
        assert_eq!(subs.len(), 6);
        for (face, s) in subs.iter().enumerate() {
            assert_eq!(s.slice, face as u32);
            assert_eq!(data[s.offset + 3], 0x11 * (face as u8 + 1));
        }
        crate::heap::physical().free(p);

        // A 32x32x8 tiled volume: slices in groups of four; every (x, y, z)
        // has its own place.
        let d = [1 << 31 | 1 << 22 | 2, 0x40_0000 | fmt::K_8_8_8_8, 7 << 22 | 31 << 11 | 31, 0, 0, 2 << 9];
        let t = TextureFetch::decode(&d);
        assert_eq!((t.dimension, t.depth), (2, 8));
        let l = layout(&t).unwrap();
        assert!(l.volume);
        let size = l.levels[0].storage_size;
        let mut seen = std::collections::HashSet::new();
        for z in 0..8 {
            for y in 0..32 {
                for x in 0..32 {
                    let o = tiled_offset_3d(x, y, z, 32, 32, 2);
                    assert!(o + 4 <= size, "{x},{y},{z} -> {o}");
                    assert!(seen.insert(o), "{x},{y},{z} collides");
                }
            }
        }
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
