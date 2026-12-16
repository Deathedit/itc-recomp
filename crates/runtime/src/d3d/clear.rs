//! D3D's clears (D3DDevice_ClearF) and resolves (D3DDevice_Resolve) straight
//! to the renderer, like the draws (`direct`): a rectangle drawn with D3D's
//! own small shaders, the registers it sets for it, and for a resolve the
//! copy registers, in one record.

use super::direct::{self, Mode, Writer, call, dev, gpu_address, in_tile};
use super::state::Orig;
use crate::memory::{ld8, ld16, ld32, ld64, st8, st32, st64};
use abi::PpcContext;
use std::sync::atomic::Ordering::Relaxed;

/// D3D's shaders in the game's data: (address, dwords).
const CLEAR_VS: (u32, u32) = (0x8201_3580, 0x1B);
const CLEAR_PS: (u32, u32) = (0x8201_3558, 9);
const RESOLVE_VS: (u32, u32) = (0x8201_4278, 0xF);
/// Per texture format a halfword: bits 3-7 bytes a texel.
const FORMATS: u32 = 0x8201_3468;

/// FindSurfaceWithinTexture: a texture's level or slice.
const FIND_SURFACE: u32 = 0x822A_4FF0;
/// Whether a format is floating point.
const IS_FLOAT: u32 = 0x822A_F2D8;
/// What a resolve clears its source to, into the device's shadow.
const SET_DEPTH_CLEAR: u32 = 0x822A_F438;
const SET_COLOR_CLEAR: u32 = 0x822A_F8A0;

/// The rectangle's draw: a rectangle list of three vertices.
const RECTANGLE: [u32; direct::DRAW] = [0, 3 << 16 | 2 << 6 | 8, 0, 0];

mod reg {
    pub const PA_SC_WINDOW_OFFSET: u32 = 0x2080;
    pub const RB_COLOR_INFO: u32 = 0x2001;
    pub const RB_DEPTH_WRITE: u32 = 0x200D;
    pub const REG_2007: u32 = 0x2007;
    pub const VGT_MAX_INDX: u32 = 0x2100;
    pub const RB_COLOR_MASK: u32 = 0x2104;
    pub const RB_STENCILREFMASK: u32 = 0x210D;
    pub const SQ_PROGRAM_CNTL: u32 = 0x2180;
    pub const RB_DEPTHCONTROL: u32 = 0x2200;
    pub const RB_BLENDCONTROL: u32 = 0x2201;
    pub const RB_COLORCONTROL: u32 = 0x2202;
    pub const RB_HICONTROL: u32 = 0x2203;
    pub const PA_CL_CLIP_CNTL: u32 = 0x2204;
    pub const RB_MODECONTROL: u32 = 0x2208;
    pub const PA_SC_AA_MASK: u32 = 0x2312;
    pub const RB_COPY_CONTROL: u32 = 0x2318;
    pub const RB_COPY_DEST_BASE: u32 = 0x2319;
    pub const RB_COPY_DEST_INFO: u32 = 0x231B;
    pub const CONSTANTS_VALID: u32 = 0x5C8;
    pub const FETCH_0: u32 = 0x4800;
}

/// Device fields only the rectangles need.
mod at {
    /// RB_COLOR_INFO 0 and, from 280C, 1-3.
    pub const COLOR_INFO: u32 = 0x2804;
    pub const REG_2007: u32 = 0x281C;
    /// The window scissor: corners, 15-bit signed halves.
    pub const SCISSOR: u32 = 0x2844;
    pub const GPR_ALLOCATION: u32 = 0x2A28;
    pub const PA_SU_VTX_CNTL: u32 = 0x2940;
    /// RB_COPY_CONTROL, _DEST_BASE, _DEST_PITCH, _DEST_INFO.
    pub const COPY: u32 = 0x2998;
    pub const COPY_SLICE: u32 = 0x29C4;
    pub const SCISSOR_ON: u32 = 0x2D50;
    pub const VIEWPORT: u32 = 0x3068;
    pub const SCISSOR_RECT: u32 = 0x3080;
    /// The tiled pass: its first tile's rectangle and origin, its size.
    pub const TILE_RECT: u32 = 0x30CC;
    pub const TILE_ORIGIN: u32 = 0x31BC;
    pub const TILED_SIZE: u32 = 0x3274;
}

/// Sets bits of the `i`th dirty mask.
unsafe fn dirty(d: u32, i: usize, bits: u64) {
    unsafe { st64(d + dev::DIRTY[i], ld64(d + dev::DIRTY[i]) | bits) }
}

unsafe fn rect(p: u32) -> [i32; 4] {
    std::array::from_fn(|i| unsafe { ld32(p + 4 * i as u32) as i32 })
}

/// The changed registers a rectangle depends on (not shaders, constants,
/// textures and clip planes, which stay pending).
unsafe fn flush(d: u32, w: &mut Writer) {
    unsafe {
        for (i, reg, src, low, n) in [
            (2, 0x2200, dev::REGS_2200, 0, 12),
            (2, 0x2180, dev::REGS_2180, 44, 5),
            (3, 0x2100, dev::REGS_2100, 2, 21),
            (3, 0x2000, dev::REGS_2000, 23, 16),
            (3, 0x2280, dev::REGS_2280, 39, 21),
            (4, 0x2300, dev::REGS_2300, 0, 38),
        ] {
            let o = d + dev::DIRTY[i];
            let m = ld64(o);
            let bits = ((1u64 << n) - 1) << low;
            if m & bits != 0 {
                w.runs((m & bits) << (64 - n - low), reg, d + src, 1);
                st64(o, m & !bits);
            }
        }
    }
}

/// SetPending_HiControl (822ADC08) with a value of the caller's; `all` as its
/// last argument.
unsafe fn hi_control(d: u32, w: &mut Writer, hi: u32, all: bool) {
    unsafe {
        let v = if ld8(d + dev::FLAGS_3) & 0x40 != 0 && in_tile(d) {
            (ld32(d + dev::TILE_HI_CONTROL) << 17 | hi & 0x1_FFFF) & (!1 | all as u32)
        } else {
            hi
        };
        w.reg(reg::RB_HICONTROL, &[v]);
    }
}

/// SetCommonResolveAndClearState (822AF978).
unsafe fn common(d: u32, w: &mut Writer) {
    w.reg(reg::VGT_MAX_INDX, &[0xFFFF, 0, 0]);
    w.reg(reg::PA_CL_CLIP_CNTL, &[0x1_0000, 0x1_0000, 0x300]);
    w.reg(reg::PA_SC_AA_MASK, &[0xFFFF]);
    w.reg(reg::RB_DEPTH_WRITE, &[0]);
    unsafe {
        dirty(d, 3, 0x260_0000);
        dirty(d, 2, 0xE0);
        dirty(d, 4, 0x8_0000);
    }
}

/// SetSurfaceClip (822A0F80): the window offset and scissor.
unsafe fn surface_clip(d: u32, w: &mut Writer, r: [i32; 4]) {
    let pair = |x: i32, y: i32| (y as u32 & 0x3FFF) << 16 | x as u32 & 0x3FFF;
    unsafe {
        let v = if in_tile(d) {
            let t = rect(d + at::TILE_RECT);
            let (ox, oy) = (ld32(d + at::TILE_ORIGIN), ld32(d + at::TILE_ORIGIN + 4));
            let (x0, y0, x1, y1) = (r[0].max(t[0]), r[1].max(t[1]), r[2].min(t[2]), r[3].min(t[3]));
            let offset = (oy.wrapping_neg() & 0x7FFF) << 16 | ox.wrapping_neg() & 0x7FFF;
            if x0 < x1 && y0 < y1 { [offset, pair(x0, y0), pair(x1, y1)] } else { [offset, 0, 0] }
        } else {
            [0, pair(r[0], r[1]), pair(r[2], r[3])]
        };
        w.reg(reg::PA_SC_WINDOW_OFFSET, &v);
    }
}

/// Memory for `words` dwords of vertices, filled in: its address.
unsafe fn vertices(ctx: &mut PpcContext, d: u32, words: &[u32]) -> Option<u32> {
    unsafe {
        let m = call(ctx, direct::RING_ALLOC, &[d, words.len() as u32, 4]);
        if m == 0 {
            return None;
        }
        for (i, v) in words.iter().enumerate() {
            st32(m + 4 * i as u32, *v);
        }
        Some(gpu_address(m))
    }
}

/// Half a pixel, unless the game has pixel centres at corners.
unsafe fn half_pixel(d: u32) -> f32 {
    if unsafe { ld32(d + at::PA_SU_VTX_CNTL) } & 1 != 0 { 0.0 } else { 0.5 } // 82000A34, 82001BE4
}

/// ClearF's arguments.
#[derive(Clone, Copy)]
struct Clear {
    d: u32,
    flags: u32,
    rect: u32,
    color: u32,
    z: f32,
    stencil: u32,
}

/// D3DDevice_ClearF (8229FC40); false if there is nothing to clear.
unsafe fn clear_record(ctx: &mut PpcContext, a: Clear, w: &mut Writer) -> bool {
    let d = a.d;
    unsafe {
        let mut flags = a.flags;
        let depth = ld32(d + dev::SURFACES + 16);
        let r = if a.rect != 0 {
            rect(a.rect)
        } else if in_tile(d) {
            [0, 0, ld32(d + at::TILED_SIZE) as i32, ld32(d + at::TILED_SIZE + 4) as i32]
        } else {
            let s = ld32(d + dev::SURFACES);
            let size = ld32(if s != 0 { s } else { depth } + 0x24);
            [0, 0, (size >> 18) as i32 + 1, (size >> 3 & 0x7FFF) as i32 + 1]
        };
        let color: [u32; 4] = if a.color != 0 { std::array::from_fn(|i| ld32(a.color + 4 * i as u32)) } else { [0; 4] };
        if depth == 0 {
            flags &= !0x30;
            if flags == 0 {
                return false;
            }
        }
        let v = rect(d + at::VIEWPORT);
        let mut b = [r[0].max(v[0]), r[1].max(v[1]), r[2].min(v[2].wrapping_add(v[0])), r[3].min(v[3].wrapping_add(v[1]))];
        if ld32(d + at::SCISSOR_ON) != 0 {
            let s = rect(d + at::SCISSOR_RECT);
            b = [b[0].max(s[0]), b[1].max(s[1]), b[2].min(s[2]), b[3].min(s[3])];
        }
        if b[2] <= b[0] || b[3] <= b[1] {
            return false;
        }

        flush(d, w);
        w.shader(direct::LOAD_WORDS, CLEAR_VS);
        w.shader(direct::LOAD_WORDS_PS, CLEAR_PS);
        w.reg(reg::SQ_PROGRAM_CNTL, &[0x1001_0001, 0]);
        common(d, w);
        let mut control = 0;
        let mut hi = ld32(d + dev::HI_CONTROL) & !0xF;
        if flags & 0x10 != 0 {
            control = 0x76;
            hi |= 1;
        }
        if flags & 0x20 != 0 {
            control |= 0x8701;
            hi |= 4;
            w.reg(reg::RB_STENCILREFMASK, &[0xFF_0000 | a.stencil & 0xFF]);
            dirty(d, 3, 0x200);
        }
        w.reg(reg::RB_DEPTHCONTROL, &[control]);
        dirty(d, 2, 8 | 1 << 51 | 1 << 52 | 1 << 43 | 0x800 | 0x100);
        hi_control(d, w, hi, false);

        let f = half_pixel(d);
        let edge = |v: i32| (v as f32 - f).to_bits();
        let (x0, y0, x1, y1) = (edge(b[0]), edge(b[1]), edge(b[2]), edge(b[3]));
        let draw = |ctx: &mut PpcContext, w: &mut Writer, target: Option<u32>| {
            let z = a.z.to_bits();
            let [cr, cg, cb, ca] = color;
            let v = [x0, y0, z, cr, cg, cb, ca, x1, y0, z, cr, cg, cb, ca, x1, y1, z, cr, cg, cb, ca];
            let Some(m) = vertices(ctx, d, &v) else { return false };
            w.vertices = v.len() as u32;
            w.reg(reg::FETCH_0, &[m | 3, 0x1000_0056, 0, 0, 0, 0]);
            match target {
                None => w.reg(reg::RB_MODECONTROL, &[5]),
                Some(i) => {
                    w.reg(reg::RB_MODECONTROL, &[4]);
                    w.reg(reg::RB_COLOR_MASK, &[0xFFFF]);
                    w.reg(reg::RB_COLORCONTROL, &[0]);
                    w.reg(reg::RB_BLENDCONTROL, &[0x1_0001]);
                    dirty(d, 3, 0x4_0000 | 1 << 37);
                    dirty(d, 2, 0x600);
                    w.reg(reg::RB_COLOR_INFO, &[ld32(ld32(d + dev::SURFACES + 4 * i) + 0x1C)]);
                }
            }
            w.draw(RECTANGLE);
            true
        };
        if flags & 0xF == 0 {
            if !draw(ctx, w, None) {
                return true;
            }
        } else {
            for i in 0..4 {
                if flags >> i & 1 != 0 && ld32(d + dev::SURFACES + 4 * i) != 0 && !draw(ctx, w, Some(i)) {
                    return true;
                }
            }
        }
        st8(d + dev::FLAGS_1, ld8(d + dev::FLAGS_1) | 4);
        dirty(d, 2, 1 << 49);
        true
    }
}

/// Resolve's arguments.
#[derive(Clone, Copy)]
struct Resolve {
    d: u32,
    flags: u32,
    rect: u32,
    texture: u32,
    point: u32,
    level: u32,
    slice: u32,
    color: u32,
    z: f64,
    stencil: u32,
    parameters: u32,
}

/// The texture's level or slice: (width, height, address, pitch in texels).
unsafe fn find_surface(ctx: &mut PpcContext, a: &Resolve, bytes: u32) -> (u32, u32, u32, u32) {
    unsafe {
        let sp = ctx.r[1] as u32;
        // A frame like D3D's: arguments from +50, results from +70.
        let s = sp - 0x170;
        st32(s, sp);
        let size = ld32(a.texture + 0x24);
        st32(s + 0x70, (size >> 13 & 0x1FFF) + 1);
        st32(s + 0x74, (size & 0x1FFF) + 1);
        st32(s + 0x54, s + 0x70);
        st32(s + 0x5C, s + 0x88);
        st32(s + 0x64, s + 0x78);
        st32(s + 0x78, ld32(a.texture + 0x20) & !0xFFF);
        ctx.r[1] = s as u64;
        call(ctx, FIND_SURFACE, &[a.texture, a.slice, a.level, s + 0x80, s + 0xA0, s + 0x98, s + 0x90, s + 0x74]);
        ctx.r[1] = sp as u64;
        (ld32(s + 0x74), ld32(s + 0x70), ld32(s + 0x78), ld32(s + 0x80) / bytes)
    }
}

/// The colour format a resolve writes for a texture format.
fn copy_format(f: u32) -> u32 {
    match f {
        0x36 => 7,
        0x37 => 0x10,
        0x38 => 0x11,
        0x1B => 0x1E,
        0x1C => 0x1F,
        0x1D => 0x20,
        0x16 | 0x17 => 6,
        f => f,
    }
}

/// D3DDevice_Resolve (822AFA58).
unsafe fn resolve_record(ctx: &mut PpcContext, a: Resolve, w: &mut Writer) {
    let (d, t) = (a.d, a.texture);
    unsafe {
        let mut flags = a.flags;
        let source = flags & 7;
        if flags & 0x70 == 0 {
            // All the source's samples.
            let s = ld32(d + dev::SURFACES + 4 * source.min(4));
            flags |= match ld16(s + 0x18) & 3 {
                0 => 0x10,
                1 => 0x50,
                _ => 0x70,
            };
        }
        let word = |o: u32| ld32(t + o);
        let volume = word(0x30) & 0x600 == 0x400;
        let border = (word(0x28) >> 31) * 2 + 1;
        let size = word(0x24);
        let bytes = ld16(FORMATS + (word(0x20) & 0x3F) * 2) as u32 >> 3 & 0x1F;
        let (mut width, mut height) = if volume { ((size & 0x7FF) + border, (size >> 11 & 0x7FF) + border) } else { ((size & 0x1FFF) + border, (size >> 13 & 0x1FFF) + border) };
        let (mut base, mut pitch) = (word(0x20) & !0xFFF, word(0x1C) >> 17 & 0x3FE0);
        if a.level != 0 || a.slice != 0 {
            (width, height, base, pitch) = find_surface(ctx, &a, bytes);
        }
        let r = if a.rect != 0 { rect(a.rect) } else { [0, 0, width as i32, height as i32] };
        let point = if a.point != 0 { [ld32(a.point), ld32(a.point + 4)] } else { [0; 2] };
        let offset = |x: u32, y: u32| y.wrapping_mul(pitch).wrapping_add(x << 5).wrapping_mul(bytes);
        let dest = gpu_address(base).wrapping_add(offset(point[0].wrapping_sub(r[0] as u32), point[1].wrapping_sub(r[1] as u32)));
        let rows = height.wrapping_sub(point[1]);

        let format = copy_format(word(0x20) & 0x3F);
        let endian = flags >> 26 & 0x3F; // a colour exponent bias
        let fraction = word(0x28) & 1 != 0;
        let mut number = (word(0x1C) >> 2 & 3 == 1) as u32;
        if fraction {
            number |= 2;
        }
        if call(ctx, IS_FLOAT, &[format]) != 0 {
            number = 7;
        }
        let swap = (word(0x28) & 0xE != 0) as u32;
        let bias = (endian & !0x100 | swap << 8) & 0x13F;
        let mut info = (format & 0x3F | (number & 7 | bias << 3) << 6) << 7 | word(0x20) >> 6 & 3;
        if volume {
            st32(d + at::COPY_SLICE, pitch.wrapping_mul(height));
            info |= a.slice << 4 & 0x70 | 8;
            dirty(d, 4, 4);
        }
        let command = if flags & 0x2000 != 0 { 3 } else { (source != 4) as u32 };
        let control = command << 20 | (flags & 0x377).wrapping_sub(0x10);
        for (i, v) in [control, dest, (rows & 0x3FFF) << 16 | pitch & 0x3FFF, info].into_iter().enumerate() {
            st32(d + at::COPY + 4 * i as u32, v);
        }
        dirty(d, 4, 0x3C00);
        if flags & 0x200 != 0 {
            ctx.f[1] = a.z;
            call(ctx, SET_DEPTH_CLEAR, &[d, a.parameters, 0, a.stencil]);
        }
        if flags & 0x100 != 0 {
            // The colour goes by value.
            let c: [u32; 4] = if a.color != 0 { std::array::from_fn(|i| ld32((a.color & !15) + 4 * (3 - i as u32))) } else { [0; 4] };
            ctx.v[1] = abi::V128::from_u32x4(c);
            call(ctx, SET_COLOR_CLEAR, &[d, a.parameters, control & 7]);
        }

        let (x0, y0) = (r[0], r[1]);
        let (x1, y1) = (r[2].wrapping_add(7) & !7, r[3].wrapping_add(7) & !7);
        let half = |v: u32| [(v << 17) as i32 >> 17, (v << 1) as i32 >> 17];
        let [sx0, sy0] = half(ld32(d + at::SCISSOR));
        let [sx1, sy1] = half(ld32(d + at::SCISSOR + 4));
        let outside = x0 < sx0 || y0 < sy0 || x1 > sx1 || y1 > sy1;
        if outside {
            surface_clip(d, w, [x0, y0, x1, y1]);
        }
        flush(d, w);
        if in_tile(d) {
            let o = offset(ld32(d + at::TILE_ORIGIN), ld32(d + at::TILE_ORIGIN + 4));
            w.reg(reg::RB_COPY_DEST_BASE, &[dest.wrapping_add(o)]);
        }
        // D3D has the GPU flush here after some shaders; nothing to flush.
        st8(d + dev::FLAGS_2, ld8(d + dev::FLAGS_2) & !0x10);
        w.shader(direct::LOAD_WORDS, RESOLVE_VS);
        w.reg(reg::SQ_PROGRAM_CNTL, &[0x1_0002, 0]);
        w.reg(reg::RB_MODECONTROL, &[6]);
        w.reg(reg::RB_DEPTHCONTROL, &[0]);
        let mut hi = 0;
        if flags & 0x200 != 0 {
            hi = ld32(d + dev::HI_CONTROL) & !0xF | (ld8(d + dev::FLAGS_2) as u32 >> 6 & 1) * 5;
            st8(d + dev::FLAGS_1, ld8(d + dev::FLAGS_1) | 4);
            dirty(d, 2, 1 << 49);
        }
        w.reg(reg::CONSTANTS_VALID, &[0x2_0000]);
        hi_control(d, w, hi, true);
        common(d, w);
        if word(0x1C) >> 2 & 3 == 3 && source != 4 {
            let i = if source == 0 { 0 } else { source + 1 };
            let info = ld32(d + at::COLOR_INFO + 4 * i);
            if info & 0xF_0000 == 0x1_0000 {
                w.reg(reg::RB_COLOR_INFO + i, &[info & 0x03F0_0FFF]);
                dirty(d, 3, 1 << 63 >> (0x1A + i));
            }
        }
        let f = half_pixel(d);
        let (fx, fy) = (x0 as f32 - f, y0 as f32 - f);
        let (gx, gy) = (x1.wrapping_sub(x0) as f32 + fx, y1.wrapping_sub(y0) as f32 + fy);
        let v = [fx, fy, gx, fy, gx, gy].map(f32::to_bits);
        let Some(m) = vertices(ctx, d, &v) else { return };
        w.vertices = v.len() as u32;
        w.reg(reg::FETCH_0, &[m | 3, 0x1000_001A, 0, 0, 0, 0]);
        w.draw(RECTANGLE);
        w.reg(reg::REG_2007, &[ld32(d + at::REG_2007)]);
        if outside {
            surface_clip(d, w, [sx0, sy0, sx1, sy1]);
        }
        dirty(d, 2, 1 << 51 | 8 | 1 << 43 | 3 << 47 | 0x800 | 0x100);
        // D3D makes the CPU's and the GPU's caches agree on the texture
        // here; the renderer tells its users itself.
        w.reg(reg::RB_COPY_CONTROL, &[0]);
        w.reg(reg::RB_COPY_DEST_INFO, &[0]);
        st32(d + at::COPY, 0);
        st32(d + at::COPY + 12, 0);
        let fence = ld32(d + dev::FENCE);
        st32(t + 8, fence);
        st32(t + 0xC, fence);
    }
}

/// Whether clears and resolves go this way, for `device` as it is; `count`:
/// the counter for that, followed by the one for PM4.
unsafe fn covered(d: u32, count: usize) -> bool {
    if matches!(direct::mode(), Mode::Off | Mode::Count) {
        return false;
    }
    let yes = !direct::checking() && unsafe { direct::covered(d) }.is_ok();
    direct::RECTANGLES[count + !yes as usize].fetch_add(1, Relaxed);
    if !yes {
        direct::lost("a clear, resolve or clip");
    }
    yes
}

/// D3DDevice_ClearF(device, flags, rect, color, z, stencil).
pub unsafe fn clear(ctx: &mut PpcContext, orig: Orig) {
    let r = |i: usize| ctx.r[i] as u32;
    let a = Clear { d: r(3), flags: r(4), rect: r(5), color: r(6), z: ctx.f[1] as f32, stencil: r(8) };
    unsafe {
        if !covered(a.d, 0) {
            return orig(ctx);
        }
        direct::rectangle(ctx, a.d, 0, orig, |ctx, w| clear_record(ctx, a, w));
    }
}

/// D3DDevice_Resolve(device, flags, rect, texture, point, level, slice, color, z, stencil, parameters).
pub unsafe fn resolve(ctx: &mut PpcContext, orig: Orig) {
    let r = |i: usize| ctx.r[i] as u32;
    let sp = r(1);
    let a = unsafe {
        Resolve {
            d: r(3),
            flags: r(4),
            rect: r(5),
            texture: r(6),
            point: r(7),
            level: r(8),
            slice: r(9),
            color: r(10),
            z: ctx.f[1],
            stencil: ld32(sp + 0x5C),
            parameters: ld32(sp + 0x64),
        }
    };
    unsafe {
        if !covered(a.d, 2) {
            return orig(ctx);
        }
        direct::rectangle(ctx, a.d, a.texture, orig, |ctx, w| {
            resolve_record(ctx, a, w);
            true
        });
    }
}

/// SetSurfaceClip(device, left, top, right, bottom).
pub unsafe fn clip(ctx: &mut PpcContext, orig: Orig) {
    let d = ctx.r[3] as u32;
    let r: [i32; 4] = std::array::from_fn(|i| ctx.r[4 + i] as i32);
    unsafe {
        if !covered(d, 4) {
            return orig(ctx);
        }
        direct::rectangle(ctx, d, 0, orig, |_, w| {
            surface_clip(d, w, r);
            true
        });
    }
}

/// D3DDevice_SetShaderGPRAllocation(device, flags, vertex, pixel): how the
/// Xenos splits its registers between shaders, which the renderer has no use
/// for. D3D also draws 24 rectangles that cover nothing before each change (the
/// game changes it twice a frame); only its note of the setting is kept.
pub unsafe fn gpr_allocation(ctx: &mut PpcContext, orig: Orig) {
    if direct::mode() != Mode::On {
        return unsafe { orig(ctx) };
    }
    let [d, _, vertex, pixel] = std::array::from_fn(|i| ctx.r[3 + i] as u32);
    let split = ((vertex << 8 & 0x7F00) | (pixel & !0x7F00)) << 4 & 0x7_FFF0 & !0x800;
    unsafe { st32(d + at::GPR_ALLOCATION, if split != 0 { split } else { 0x4_0400 }) };
}
