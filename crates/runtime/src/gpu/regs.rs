//! Xenos register numbers (Xenia's `register_table.inc`) and decoders for
//! the state a draw or a resolve needs.

pub const RB_SURFACE_INFO: u32 = 0x2000;
pub const RB_COLOR_INFO: u32 = 0x2001;
pub const RB_DEPTH_INFO: u32 = 0x2002;
pub const RB_COLOR1_INFO: u32 = 0x2003;
pub const RB_COLOR2_INFO: u32 = 0x2004;
pub const RB_COLOR3_INFO: u32 = 0x2005;
pub const PA_SC_SCREEN_SCISSOR_TL: u32 = 0x200E;
pub const PA_SC_SCREEN_SCISSOR_BR: u32 = 0x200F;
pub const PA_SC_WINDOW_OFFSET: u32 = 0x2080;
pub const PA_SC_WINDOW_SCISSOR_TL: u32 = 0x2081;
pub const PA_SC_WINDOW_SCISSOR_BR: u32 = 0x2082;
pub const VGT_MAX_VTX_INDX: u32 = 0x2100;
pub const VGT_MIN_VTX_INDX: u32 = 0x2101;
pub const VGT_INDX_OFFSET: u32 = 0x2102;
pub const VGT_MULTI_PRIM_IB_RESET_INDX: u32 = 0x2103;
pub const RB_COLOR_MASK: u32 = 0x2104;
pub const RB_BLEND_RED: u32 = 0x2105;
pub const RB_STENCILREFMASK_BF: u32 = 0x210C;
pub const RB_STENCILREFMASK: u32 = 0x210D;
pub const RB_ALPHA_REF: u32 = 0x210E;
pub const PA_CL_VPORT_XSCALE: u32 = 0x210F;
pub const PA_CL_VPORT_XOFFSET: u32 = 0x2110;
pub const PA_CL_VPORT_YSCALE: u32 = 0x2111;
pub const PA_CL_VPORT_YOFFSET: u32 = 0x2112;
pub const PA_CL_VPORT_ZSCALE: u32 = 0x2113;
pub const PA_CL_VPORT_ZOFFSET: u32 = 0x2114;
pub const SQ_PROGRAM_CNTL: u32 = 0x2180;
pub const SQ_CONTEXT_MISC: u32 = 0x2181;
pub const VGT_DMA_BASE: u32 = 0x21FA;
pub const VGT_DMA_SIZE: u32 = 0x21FB;
pub const VGT_DRAW_INITIATOR: u32 = 0x21FC;
pub const RB_DEPTHCONTROL: u32 = 0x2200;
pub const RB_BLENDCONTROL0: u32 = 0x2201;
pub const RB_COLORCONTROL: u32 = 0x2202;
pub const PA_CL_CLIP_CNTL: u32 = 0x2204;
pub const PA_SU_SC_MODE_CNTL: u32 = 0x2205;
pub const PA_CL_VTE_CNTL: u32 = 0x2206;
pub const RB_MODECONTROL: u32 = 0x2208;
pub const RB_BLENDCONTROL1: u32 = 0x2209;
pub const RB_BLENDCONTROL2: u32 = 0x220A;
pub const RB_BLENDCONTROL3: u32 = 0x220B;
pub const PA_SU_POINT_SIZE: u32 = 0x2280;
pub const PA_SU_POINT_MINMAX: u32 = 0x2281;
pub const PA_SU_VTX_CNTL: u32 = 0x2302;
pub const RB_COPY_CONTROL: u32 = 0x2318;
pub const RB_COPY_DEST_BASE: u32 = 0x2319;
pub const RB_COPY_DEST_PITCH: u32 = 0x231A;
pub const RB_COPY_DEST_INFO: u32 = 0x231B;
pub const RB_DEPTH_CLEAR: u32 = 0x231E;
pub const RB_COLOR_CLEAR: u32 = 0x231F;
pub const RB_COLOR_CLEAR_LO: u32 = 0x2320;
pub const PA_SU_POLY_OFFSET_FRONT_SCALE: u32 = 0x2380;
pub const SHADER_CONSTANT_000_X: u32 = 0x4000;
pub const SHADER_CONSTANT_FETCH_00_0: u32 = 0x4800;
pub const SHADER_CONSTANT_BOOL_000_031: u32 = 0x4900;
pub const SHADER_CONSTANT_LOOP_00: u32 = 0x4908;

pub const COLOR_INFO: [u32; 4] = [RB_COLOR_INFO, RB_COLOR1_INFO, RB_COLOR2_INFO, RB_COLOR3_INFO];
pub const BLENDCONTROL: [u32; 4] = [RB_BLENDCONTROL0, RB_BLENDCONTROL1, RB_BLENDCONTROL2, RB_BLENDCONTROL3];

/// RB_MODECONTROL edram_mode (bits 0-2).
pub mod edram_mode {
    pub const IGNORE: u32 = 0;
    pub const COLOR_DEPTH: u32 = 4;
    pub const DEPTH: u32 = 5;
    pub const COPY: u32 = 6;
}

#[inline]
pub fn f(regs: &[u32], r: u32) -> f32 {
    f32::from_bits(regs[r as usize])
}

/// Xenos primitive types (VGT_DRAW_INITIATOR prim_type).
pub mod prim {
    pub const NONE: u32 = 0x00;
    pub const POINT_LIST: u32 = 0x01;
    pub const LINE_LIST: u32 = 0x02;
    pub const LINE_STRIP: u32 = 0x03;
    pub const TRIANGLE_LIST: u32 = 0x04;
    pub const TRIANGLE_FAN: u32 = 0x05;
    pub const TRIANGLE_STRIP: u32 = 0x06;
    pub const TRIANGLE_WITH_W_FLAGS: u32 = 0x07;
    pub const RECTANGLE_LIST: u32 = 0x08;
    pub const LINE_LOOP: u32 = 0x0C;
    pub const QUAD_LIST: u32 = 0x0D;
    pub const QUAD_STRIP: u32 = 0x0E;
    pub const POLYGON: u32 = 0x0F;
}

/// VGT_DRAW_INITIATOR.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DrawInitiator {
    pub prim_type: u32,
    /// 0 DMA (index buffer), 1 immediate (indices in the packet), 2 auto-index.
    pub source_select: u32,
    pub index_32bit: bool,
    pub num_indices: u32,
}

pub mod source {
    pub const DMA: u32 = 0;
    pub const IMMEDIATE: u32 = 1;
    pub const AUTO: u32 = 2;
}

impl DrawInitiator {
    pub fn decode(v: u32) -> DrawInitiator {
        DrawInitiator {
            prim_type: v & 0x3F,
            source_select: (v >> 6) & 3,
            index_32bit: (v >> 11) & 1 != 0,
            num_indices: v >> 16,
        }
    }
}

/// Colour render target formats (RB_COLOR_INFO color_format).
pub mod color_format {
    pub const K_8_8_8_8: u32 = 0;
    pub const K_8_8_8_8_GAMMA: u32 = 1;
    pub const K_2_10_10_10: u32 = 2;
    pub const K_2_10_10_10_FLOAT: u32 = 3;
    pub const K_16_16: u32 = 4;
    pub const K_16_16_16_16: u32 = 5;
    pub const K_16_16_FLOAT: u32 = 6;
    pub const K_16_16_16_16_FLOAT: u32 = 7;
    pub const K_2_10_10_10_AS_10_10_10_10: u32 = 10;
    pub const K_2_10_10_10_FLOAT_AS_16_16_16_16: u32 = 12;
    pub const K_32_FLOAT: u32 = 14;
    pub const K_32_32_FLOAT: u32 = 15;

    /// EDRAM bytes per sample: the _AS_16_16_16_16 variant is stored as its
    /// 32 bpp 7e3 base and only resolves as 16_16_16_16.
    pub fn is_64bpp(f: u32) -> bool {
        matches!(f, K_16_16_16_16 | K_16_16_16_16_FLOAT | K_32_32_FLOAT)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SurfaceInfo {
    /// Pixels per row of the EDRAM surface.
    pub pitch: u32,
    /// 0 = 1x, 1 = 2x, 2 = 4x.
    pub msaa: u32,
}

impl SurfaceInfo {
    pub fn decode(v: u32) -> SurfaceInfo {
        SurfaceInfo { pitch: v & 0x3FFF, msaa: (v >> 16) & 3 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ColorInfo {
    /// EDRAM base in tiles (80x16 samples, 5120 bytes).
    pub base: u32,
    pub format: u32,
    pub exp_bias: i32,
}

impl ColorInfo {
    pub fn decode(v: u32) -> ColorInfo {
        ColorInfo { base: v & 0xFFF, format: (v >> 16) & 0xF, exp_bias: (((v >> 20) & 0x3F) as i32) << 26 >> 26 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DepthInfo {
    pub base: u32,
    /// 0 = D24S8, 1 = D24FS8.
    pub format: u32,
}

impl DepthInfo {
    pub fn decode(v: u32) -> DepthInfo {
        DepthInfo { base: v & 0xFFF, format: (v >> 16) & 1 }
    }
}

/// A 15-bit signed field.
fn s15(v: u32) -> i32 {
    ((v & 0x7FFF) as i32) << 17 >> 17
}

/// PA_SC_WINDOW_OFFSET.
pub fn window_offset(v: u32) -> (i32, i32) {
    (s15(v), s15(v >> 16))
}

/// A scissor TL/BR pair: (x0, y0, x1, y1), BR exclusive, and TL's
/// window_offset_disable bit.
pub fn scissor(tl: u32, br: u32) -> (i32, i32, i32, i32, bool) {
    ((tl & 0x7FFF) as i32, ((tl >> 16) & 0x7FFF) as i32, (br & 0x7FFF) as i32, ((br >> 16) & 0x7FFF) as i32, tl >> 31 != 0)
}

/// PA_CL_VTE_CNTL bits.
pub mod vte {
    pub const X_SCALE: u32 = 1 << 0;
    pub const X_OFFSET: u32 = 1 << 1;
    pub const Y_SCALE: u32 = 1 << 2;
    pub const Y_OFFSET: u32 = 1 << 3;
    pub const Z_SCALE: u32 = 1 << 4;
    pub const Z_OFFSET: u32 = 1 << 5;
    pub const XY_FMT: u32 = 1 << 8;
    pub const Z_FMT: u32 = 1 << 9;
    pub const W0_FMT: u32 = 1 << 10;
}

/// PA_SU_SC_MODE_CNTL.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ScModeCntl {
    pub cull_front: bool,
    pub cull_back: bool,
    /// Front face is clockwise.
    pub face_cw: bool,
    pub poly_mode: u32,
    pub poly_offset_front: bool,
    pub poly_offset_back: bool,
    pub window_offset_enable: bool,
    pub multi_prim_ib: bool,
}

impl ScModeCntl {
    pub fn decode(v: u32) -> ScModeCntl {
        ScModeCntl {
            cull_front: v & 1 != 0,
            cull_back: v & 2 != 0,
            face_cw: v & 4 != 0,
            poly_mode: (v >> 3) & 3,
            poly_offset_front: (v >> 11) & 1 != 0,
            poly_offset_back: (v >> 12) & 1 != 0,
            window_offset_enable: (v >> 16) & 1 != 0,
            multi_prim_ib: (v >> 21) & 1 != 0,
        }
    }
}

/// RB_DEPTHCONTROL.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct DepthControl {
    pub stencil_enable: bool,
    pub z_enable: bool,
    pub z_write: bool,
    pub z_func: u32,
    pub backface_enable: bool,
    pub stencil_func: u32,
    pub stencil_fail: u32,
    pub stencil_zpass: u32,
    pub stencil_zfail: u32,
    pub stencil_func_bf: u32,
    pub stencil_fail_bf: u32,
    pub stencil_zpass_bf: u32,
    pub stencil_zfail_bf: u32,
}

impl DepthControl {
    pub fn decode(v: u32) -> DepthControl {
        DepthControl {
            stencil_enable: v & 1 != 0,
            z_enable: v & 2 != 0,
            z_write: v & 4 != 0,
            z_func: (v >> 4) & 7,
            backface_enable: (v >> 7) & 1 != 0,
            stencil_func: (v >> 8) & 7,
            stencil_fail: (v >> 11) & 7,
            stencil_zpass: (v >> 14) & 7,
            stencil_zfail: (v >> 17) & 7,
            stencil_func_bf: (v >> 20) & 7,
            stencil_fail_bf: (v >> 23) & 7,
            stencil_zpass_bf: (v >> 26) & 7,
            stencil_zfail_bf: (v >> 29) & 7,
        }
    }
}

/// RB_STENCILREFMASK: (ref, mask, write mask).
pub fn stencil_ref_mask(v: u32) -> (u32, u32, u32) {
    (v & 0xFF, (v >> 8) & 0xFF, (v >> 16) & 0xFF)
}

/// RB_BLENDCONTROL.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct BlendControl {
    pub color_src: u32,
    pub color_op: u32,
    pub color_dst: u32,
    pub alpha_src: u32,
    pub alpha_op: u32,
    pub alpha_dst: u32,
}

impl BlendControl {
    pub fn decode(v: u32) -> BlendControl {
        BlendControl {
            color_src: v & 0x1F,
            color_op: (v >> 5) & 7,
            color_dst: (v >> 8) & 0x1F,
            alpha_src: (v >> 16) & 0x1F,
            alpha_op: (v >> 21) & 7,
            alpha_dst: (v >> 24) & 0x1F,
        }
    }
    /// ONE, ADD, ZERO for both: no blending.
    pub fn is_disabled(&self) -> bool {
        self.color_src == 1 && self.color_dst == 0 && self.color_op == 0 && self.alpha_src == 1 && self.alpha_dst == 0 && self.alpha_op == 0
    }
}

/// RB_COLORCONTROL: alpha test function (D3D cmp 0..7) and enable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct ColorControl {
    pub alpha_func: u32,
    pub alpha_test: bool,
    pub alpha_to_mask: bool,
}

impl ColorControl {
    pub fn decode(v: u32) -> ColorControl {
        ColorControl { alpha_func: v & 7, alpha_test: (v >> 3) & 1 != 0, alpha_to_mask: (v >> 4) & 1 != 0 }
    }
}

/// RB_COPY_CONTROL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CopyControl {
    /// 0..3 colour target, 4 depth.
    pub src_select: u32,
    pub sample_select: u32,
    pub color_clear: bool,
    pub depth_clear: bool,
    /// 0 raw, 1 convert, 2 constant, 3 null (no copy).
    pub command: u32,
}

impl CopyControl {
    pub fn decode(v: u32) -> CopyControl {
        CopyControl {
            src_select: v & 7,
            sample_select: (v >> 4) & 7,
            color_clear: (v >> 8) & 1 != 0,
            depth_clear: (v >> 9) & 1 != 0,
            command: (v >> 20) & 3,
        }
    }
}

/// RB_COPY_DEST_INFO.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CopyDestInfo {
    pub endian: u32,
    /// Linear (array) destination rather than 2D tiled.
    pub linear: bool,
    pub slice: u32,
    /// A texture format (`texture::fmt`).
    pub format: u32,
    pub number: u32,
    pub exp_bias: i32,
    /// Swap red and blue.
    pub swap: bool,
}

impl CopyDestInfo {
    pub fn decode(v: u32) -> CopyDestInfo {
        CopyDestInfo {
            endian: v & 7,
            linear: (v >> 3) & 1 != 0,
            slice: (v >> 4) & 7,
            format: (v >> 7) & 0x3F,
            number: (v >> 13) & 7,
            exp_bias: (((v >> 16) & 0x3F) as i32) << 26 >> 26,
            swap: (v >> 24) & 1 != 0,
        }
    }
}

/// SQ_PROGRAM_CNTL / SQ_CONTEXT_MISC → the translator's options.
pub fn shader_options(regs: &[u32]) -> (xenos::Options, xenos::Options) {
    let cntl = regs[SQ_PROGRAM_CNTL as usize];
    let misc = regs[SQ_CONTEXT_MISC as usize];
    let interpolator_count = (((cntl >> 20) & 0xF) + 1) as u8;
    let param_gen = (cntl >> 18) & 1 != 0;
    let vs = xenos::Options { interpolator_count, ps_param_gen: None, ps_dropped_outputs: 0 };
    let ps = xenos::Options { interpolator_count, ps_param_gen: param_gen.then_some(((misc >> 8) & 0xFF) as u8), ps_dropped_outputs: 0 };
    (vs, ps)
}

/// A vertex fetch constant v (0..95): (byte address, endian, size in bytes).
pub fn vertex_fetch(regs: &[u32], v: u32) -> (u32, u32, u32) {
    let base = (SHADER_CONSTANT_FETCH_00_0 + v * 2) as usize;
    let (d0, d1) = (regs[base], regs[base + 1]);
    (d0 & !3, d1 & 3, ((d1 >> 2) & 0xFF_FFFF) * 4)
}

/// `SystemConstants.ndc_scale/ndc_offset` for a render target of
/// `width` x `height` pixels: the Xenos viewport (VTE enables), the window
/// offset, D3D9's half-pixel offset (PA_SU_VTX_CNTL pix_center = 0), then
/// screen pixels to Vulkan NDC (Xenos screen y and Vulkan framebuffer y both
/// point down, so there's no flip). The Vulkan viewport covers the target.
pub fn ndc_transform(regs: &[u32], width: u32, height: u32) -> ([f32; 4], [f32; 4]) {
    let vte = regs[PA_CL_VTE_CNTL as usize];
    let pick = |bit: u32, r: u32, default: f32| if vte & bit != 0 { f(regs, r) } else { default };
    let (sx, ox) = (pick(vte::X_SCALE, PA_CL_VPORT_XSCALE, 1.0), pick(vte::X_OFFSET, PA_CL_VPORT_XOFFSET, 0.0));
    let (sy, oy) = (pick(vte::Y_SCALE, PA_CL_VPORT_YSCALE, 1.0), pick(vte::Y_OFFSET, PA_CL_VPORT_YOFFSET, 0.0));
    let (sz, oz) = (pick(vte::Z_SCALE, PA_CL_VPORT_ZSCALE, 1.0), pick(vte::Z_OFFSET, PA_CL_VPORT_ZOFFSET, 0.0));
    let (mut wx, mut wy) = (0.0, 0.0);
    if ScModeCntl::decode(regs[PA_SU_SC_MODE_CNTL as usize]).window_offset_enable {
        let (x, y) = window_offset(regs[PA_SC_WINDOW_OFFSET as usize]);
        (wx, wy) = (x as f32, y as f32);
    }
    let half = if regs[PA_SU_VTX_CNTL as usize] & 1 == 0 { 0.5 } else { 0.0 };
    let (w, h) = (width.max(1) as f32, height.max(1) as f32);
    (
        [sx * 2.0 / w, sy * 2.0 / h, sz, 1.0],
        [(ox + wx + half) * 2.0 / w - 1.0, (oy + wy + half) * 2.0 / h - 1.0, oz, 0.0],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn regs() -> Vec<u32> {
        vec![0; 0x5003]
    }

    #[test]
    fn fields() {
        let s = SurfaceInfo::decode(0x1001_0410);
        assert_eq!((s.pitch, s.msaa), (1040, 1));
        let c = ColorInfo::decode(0x03FC_0123);
        assert_eq!((c.base, c.format, c.exp_bias), (0x123, 0xC, -1));
        assert_eq!(DepthInfo::decode(0x0001_02D0), DepthInfo { base: 0x2D0, format: 1 });
        let i = CopyDestInfo::decode(0x0100_0382);
        assert_eq!((i.endian, i.linear, i.format, i.swap), (2, false, 7, true));
        let cc = CopyControl::decode(0x0010_0340);
        assert_eq!((cc.src_select, cc.sample_select, cc.color_clear, cc.depth_clear, cc.command), (0, 4, true, true, 1));
        assert_eq!(window_offset(0x7FFF_0010), (16, -1));
        assert_eq!(scissor(0x8000_0000, 0x02D0_0500), (0, 0, 1280, 720, true));
        let d = DepthControl::decode(0x0000_8777);
        assert!(d.stencil_enable && d.z_enable && d.z_write);
        assert_eq!((d.z_func, d.stencil_func, d.stencil_zpass), (7, 7, 2));
        let b = BlendControl::decode(0x0706_0706);
        assert_eq!((b.color_src, b.color_dst, b.alpha_src, b.alpha_dst), (6, 7, 6, 7));
        assert!(BlendControl::decode(0x0001_0001).is_disabled());
        let m = ScModeCntl::decode(0x0021_8006);
        assert!(m.cull_back && !m.cull_front && m.face_cw && m.window_offset_enable && m.multi_prim_ib);
        assert_eq!(ColorControl::decode(0x8700_000E), ColorControl { alpha_func: 6, alpha_test: true, alpha_to_mask: false });
    }

    /// Applies the transform to a clip-space position: Vulkan framebuffer pixels.
    fn to_pixels(regs: &[u32], w: u32, h: u32, p: [f32; 4]) -> (f32, f32) {
        let (s, o) = ndc_transform(regs, w, h);
        let x = (p[0] * s[0] + o[0] * p[3]) / p[3];
        let y = (p[1] * s[1] + o[1] * p[3]) / p[3];
        ((x + 1.0) * w as f32 / 2.0, (y + 1.0) * h as f32 / 2.0)
    }

    #[test]
    fn screen_space_and_viewport() {
        let mut r = regs();
        r[PA_SU_VTX_CNTL as usize] = 4; // pix_center 0: D3D
        r[PA_CL_VTE_CNTL as usize] = 0x300; // no viewport: screen-space positions
        // The game's clear quad corner (-0.5, -0.5) lands on pixel 0's edge.
        assert_eq!(to_pixels(&r, 1280, 720, [-0.5, -0.5, 0.0, 1.0]), (0.0, 0.0));
        assert_eq!(to_pixels(&r, 1280, 720, [1279.5, 719.5, 0.0, 1.0]), (1280.0, 720.0));
        // D3D viewport: NDC (-1, 1) is the top left.
        r[PA_CL_VTE_CNTL as usize] = 0x3F;
        for (reg, v) in [(PA_CL_VPORT_XSCALE, 640.0f32), (PA_CL_VPORT_XOFFSET, 640.0), (PA_CL_VPORT_YSCALE, -360.0), (PA_CL_VPORT_YOFFSET, 360.0)] {
            r[reg as usize] = v.to_bits();
        }
        r[PA_SU_VTX_CNTL as usize] = 1;
        assert_eq!(to_pixels(&r, 1280, 720, [-2.0, 2.0, 0.0, 2.0]), (0.0, 0.0));
        assert_eq!(to_pixels(&r, 1280, 720, [1.0, -1.0, 0.0, 1.0]), (1280.0, 720.0));
        // A target bigger than the viewport keeps pixel coordinates.
        assert_eq!(to_pixels(&r, 1280, 2048, [1.0, -1.0, 0.0, 1.0]), (1280.0, 720.0));
    }
}
