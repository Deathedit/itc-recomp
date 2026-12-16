//! The encoding of D3D's render states: the console's register numbers
//! (Xenia's `register_table.inc`) and what their fields mean. `state` decodes
//! them.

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
pub const VGT_INDX_OFFSET: u32 = 0x2102;
pub const VGT_MULTI_PRIM_IB_RESET_INDX: u32 = 0x2103;
pub const RB_COLOR_MASK: u32 = 0x2104;
pub const RB_BLEND_RED: u32 = 0x2105;
pub const RB_BLEND_ALPHA: u32 = 0x2108;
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
/// param_shade (bits 0-15, per interpolator: set interpolated, clear flat)
/// and sampling_pattern (16-31).
pub const SQ_INTERPOLATOR_CNTL: u32 = 0x2182;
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
pub const PA_SU_POLY_OFFSET_BACK_OFFSET: u32 = 0x2383;
pub const SHADER_CONSTANT_FETCH_00_0: u32 = 0x4800;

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
    /// `source`.
    pub source_select: u32,
    pub index_32bit: bool,
    pub num_indices: u32,
}

pub mod source {
    /// An index buffer.
    pub const DMA: u32 = 0;
    /// No indices: vertices in order.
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
    /// For points and lines.
    pub poly_offset_para: bool,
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
            poly_offset_para: (v >> 13) & 1 != 0,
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
