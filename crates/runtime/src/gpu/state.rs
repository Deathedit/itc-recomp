//! What a draw or a resolve depends on, as the renderer reads it: decoded
//! once, when D3D changes it (`State::set`), not at every draw.
//!
//! D3D keeps its render states in the encoding of the console's registers
//! (its device shadow), so a record names them by those numbers (`regs`).

use super::regs::{self, ColorControl, ColorInfo, CopyControl, CopyDestInfo, DepthControl, DepthInfo, ScModeCntl, SurfaceInfo, vte};

/// What a draw call does (RB_MODECONTROL).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Nothing is drawn.
    None,
    Color,
    DepthOnly,
    /// A resolve.
    Copy,
}

/// A counter per block of `Constants` (floats, fetch, bools and loops),
/// bumped when it's written: a block whose counter is unchanged since a draw
/// holds the same values. 0 = never written.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct ConstGens(pub [u64; 3]);

/// The shader constants, in host order as the shaders get them.
pub struct Constants {
    /// c0-c255 of the vertex shader, then of the pixel shader.
    floats: [u32; 0x800],
    /// 32 texture fetch constants of 6 dwords, or 96 vertex ones of 2.
    fetch: [u32; 0xC0],
    /// 8 dwords of bools, 32 loop constants.
    bools: [u32; 0x28],
    pub gens: ConstGens,
}

impl std::fmt::Debug for Constants {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self.gens)
    }
}

fn bytes(w: &[u32]) -> &[u8] {
    unsafe { std::slice::from_raw_parts(w.as_ptr() as *const u8, w.len() * 4) }
}

impl Constants {
    pub fn floats(&self) -> &[u8] {
        bytes(&self.floats)
    }
    pub fn fetches(&self) -> &[u8] {
        bytes(&self.fetch)
    }
    pub fn bools_and_loops(&self) -> &[u8] {
        bytes(&self.bools)
    }
    pub fn bools(&self) -> &[u32] {
        &self.bools[..8]
    }
    /// Vertex shader constant `i`, or pixel shader constant `i - 256`.
    pub fn float4(&self, i: usize) -> [f32; 4] {
        std::array::from_fn(|k| f32::from_bits(self.floats[i * 4 + k]))
    }
    /// Texture fetch constant `i` (0-31).
    pub fn texture(&self, i: usize) -> [u32; 6] {
        std::array::from_fn(|k| self.fetch[i * 6 + k])
    }
    /// Vertex fetch constant `i` (0-95): (byte address, endian, size in bytes).
    pub fn vertex(&self, i: usize) -> (u32, u32, u32) {
        let (d0, d1) = (self.fetch[i * 2], self.fetch[i * 2 + 1]);
        (d0 & !3, d1 & 3, ((d1 >> 2) & 0xFF_FFFF) * 4)
    }
}

/// A scissor rectangle, its right and bottom edges exclusive.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Scissor {
    pub x0: i32,
    pub y0: i32,
    pub x1: i32,
    pub y1: i32,
    /// The window offset doesn't move it.
    pub fixed: bool,
}

impl Scissor {
    fn top_left(&mut self, v: u32) {
        (self.x0, self.y0, self.fixed) = ((v & 0x7FFF) as i32, (v >> 16 & 0x7FFF) as i32, v >> 31 != 0);
    }
    fn bottom_right(&mut self, v: u32) {
        (self.x1, self.y1) = ((v & 0x7FFF) as i32, (v >> 16 & 0x7FFF) as i32);
    }
}

/// The stencil reference, read mask and write mask of one face.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StencilMasks {
    pub reference: u32,
    pub read: u32,
    pub write: u32,
}

impl StencilMasks {
    fn decode(v: u32) -> StencilMasks {
        StencilMasks { reference: v & 0xFF, read: v >> 8 & 0xFF, write: v >> 16 & 0xFF }
    }
}

/// Where a resolve goes.
#[derive(Clone, Copy, Debug)]
pub struct CopyState {
    pub control: CopyControl,
    pub dest: CopyDestInfo,
    /// GPU address.
    pub base: u32,
    pub pitch: u32,
    pub height: u32,
}

#[derive(Debug)]
pub struct State {
    pub constants: Constants,
    pub mode: Mode,

    pub surface: SurfaceInfo,
    pub colors: [ColorInfo; 4],
    pub depth: DepthInfo,
    /// Four bits a target.
    pub color_mask: u32,
    /// As D3D encodes them (`regs::BlendControl`): pipelines are keyed by them.
    pub blend: [u32; 4],
    pub blend_color: [f32; 4],
    pub color_control: ColorControl,
    pub alpha_ref: f32,
    pub depth_control: DepthControl,
    /// Front and back faces.
    pub stencil: [StencilMasks; 2],

    /// x, y, z, used where `viewport_on` (`vte`) says so.
    pub viewport_scale: [f32; 3],
    pub viewport_offset: [f32; 3],
    pub viewport_on: u32,
    /// What vertices move by: pixel centres are at whole numbers in D3D9.
    pub half_pixel: f32,
    pub window_offset: (i32, i32),
    pub window_scissor: Scissor,
    pub screen_scissor: Scissor,

    pub raster: ScModeCntl,
    /// (scale, offset) of front and back faces.
    pub poly_offset: [(f32, f32); 2],
    /// Width and height, in pixels.
    pub point_size: [f32; 2],
    /// The least and most a vertex shader's point size may be.
    pub point_minmax: [f32; 2],
    /// Added to every index.
    pub index_offset: u32,
    /// The index that restarts a strip, where `raster` has that on.
    pub restart_index: u32,

    /// What the shaders are translated for.
    program_control: u32,
    context_misc: u32,
    /// Only for `ITC_GAPS`.
    pub interpolator_control: u32,
    pub clip_control: u32,

    pub copy: CopyState,
    /// What a resolve clears its source to, in the target's format.
    pub clear_color: [u32; 2],
    pub clear_depth: u32,
}

impl Default for State {
    fn default() -> Self {
        State::new()
    }
}

impl State {
    /// Everything as if its register were 0.
    pub fn new() -> State {
        State {
            constants: Constants { floats: [0; 0x800], fetch: [0; 0xC0], bools: [0; 0x28], gens: ConstGens::default() },
            mode: Mode::None,
            surface: SurfaceInfo::decode(0),
            colors: [ColorInfo::decode(0); 4],
            depth: DepthInfo::decode(0),
            color_mask: 0,
            blend: [0; 4],
            blend_color: [0.0; 4],
            color_control: ColorControl::decode(0),
            alpha_ref: 0.0,
            depth_control: DepthControl::decode(0),
            stencil: [StencilMasks::default(); 2],
            viewport_scale: [0.0; 3],
            viewport_offset: [0.0; 3],
            viewport_on: 0,
            half_pixel: 0.5,
            window_offset: (0, 0),
            window_scissor: Scissor::default(),
            screen_scissor: Scissor::default(),
            raster: ScModeCntl::decode(0),
            poly_offset: [(0.0, 0.0); 2],
            point_size: [0.0; 2],
            point_minmax: [0.0; 2],
            index_offset: 0,
            restart_index: 0,
            program_control: 0,
            context_misc: 0,
            interpolator_control: 0,
            clip_control: 0,
            copy: CopyState { control: CopyControl::decode(0), dest: CopyDestInfo::decode(0), base: 0, pitch: 0, height: 0 },
            clear_color: [0; 2],
            clear_depth: 0,
        }
    }

    /// Registers from `first` in D3D's shadow changed.
    pub fn set(&mut self, first: u32, values: &[u32]) {
        let c = &mut self.constants;
        let (block, at, generation): (&mut [u32], u32, usize) = match first {
            0x4000..0x4800 => (&mut c.floats, 0x4000, 0),
            0x4800..0x48C0 => (&mut c.fetch, 0x4800, 1),
            0x4900..0x4928 => (&mut c.bools, 0x4900, 2),
            _ => {
                for (i, &v) in values.iter().enumerate() {
                    self.set_one(first + i as u32, v);
                }
                return;
            }
        };
        block[(first - at) as usize..][..values.len()].copy_from_slice(values);
        c.gens.0[generation] += 1;
    }

    fn set_one(&mut self, r: u32, v: u32) {
        let f = f32::from_bits(v);
        // Radii in 12.4 fixed point, as diameters.
        let px = |v: u32| (v & 0xFFFF) as f32 / 8.0;
        match r {
            regs::RB_SURFACE_INFO => self.surface = SurfaceInfo::decode(v),
            regs::RB_COLOR_INFO => self.colors[0] = ColorInfo::decode(v),
            regs::RB_DEPTH_INFO => self.depth = DepthInfo::decode(v),
            regs::RB_COLOR1_INFO..=regs::RB_COLOR3_INFO => self.colors[(r - regs::RB_COLOR1_INFO) as usize + 1] = ColorInfo::decode(v),
            regs::PA_SC_SCREEN_SCISSOR_TL => self.screen_scissor.top_left(v),
            regs::PA_SC_SCREEN_SCISSOR_BR => self.screen_scissor.bottom_right(v),
            regs::PA_SC_WINDOW_OFFSET => self.window_offset = regs::window_offset(v),
            regs::PA_SC_WINDOW_SCISSOR_TL => self.window_scissor.top_left(v),
            regs::PA_SC_WINDOW_SCISSOR_BR => self.window_scissor.bottom_right(v),
            regs::VGT_INDX_OFFSET => self.index_offset = v,
            regs::VGT_MULTI_PRIM_IB_RESET_INDX => self.restart_index = v,
            regs::RB_COLOR_MASK => self.color_mask = v,
            regs::RB_BLEND_RED..=regs::RB_BLEND_ALPHA => self.blend_color[(r - regs::RB_BLEND_RED) as usize] = f,
            regs::RB_STENCILREFMASK => self.stencil[0] = StencilMasks::decode(v),
            regs::RB_STENCILREFMASK_BF => self.stencil[1] = StencilMasks::decode(v),
            regs::RB_ALPHA_REF => self.alpha_ref = f,
            regs::PA_CL_VPORT_XSCALE..=regs::PA_CL_VPORT_ZOFFSET => {
                // Scale and offset of x, then of y and z.
                let i = (r - regs::PA_CL_VPORT_XSCALE) as usize;
                if i % 2 == 0 { self.viewport_scale[i / 2] = f } else { self.viewport_offset[i / 2] = f }
            }
            regs::SQ_PROGRAM_CNTL => self.program_control = v,
            regs::SQ_CONTEXT_MISC => self.context_misc = v,
            regs::SQ_INTERPOLATOR_CNTL => self.interpolator_control = v,
            regs::RB_DEPTHCONTROL => self.depth_control = DepthControl::decode(v),
            regs::RB_BLENDCONTROL0 => self.blend[0] = v,
            regs::RB_BLENDCONTROL1..=regs::RB_BLENDCONTROL3 => self.blend[(r - regs::RB_BLENDCONTROL1) as usize + 1] = v,
            regs::RB_COLORCONTROL => self.color_control = ColorControl::decode(v),
            regs::PA_CL_CLIP_CNTL => self.clip_control = v,
            regs::PA_SU_SC_MODE_CNTL => self.raster = ScModeCntl::decode(v),
            regs::PA_CL_VTE_CNTL => self.viewport_on = v,
            regs::RB_MODECONTROL => {
                self.mode = match v & 7 {
                    4 => Mode::Color,
                    5 => Mode::DepthOnly,
                    6 => Mode::Copy,
                    _ => Mode::None,
                }
            }
            regs::PA_SU_POINT_SIZE => self.point_size = [px(v >> 16), px(v)],
            regs::PA_SU_POINT_MINMAX => self.point_minmax = [px(v), px(v >> 16)],
            regs::PA_SU_VTX_CNTL => self.half_pixel = if v & 1 == 0 { 0.5 } else { 0.0 },
            regs::RB_COPY_CONTROL => self.copy.control = CopyControl::decode(v),
            regs::RB_COPY_DEST_BASE => self.copy.base = v,
            regs::RB_COPY_DEST_PITCH => (self.copy.pitch, self.copy.height) = (v & 0x3FFF, v >> 16 & 0x3FFF),
            regs::RB_COPY_DEST_INFO => self.copy.dest = CopyDestInfo::decode(v),
            regs::RB_DEPTH_CLEAR => self.clear_depth = v,
            regs::RB_COLOR_CLEAR => self.clear_color[0] = v,
            regs::RB_COLOR_CLEAR_LO => self.clear_color[1] = v,
            regs::PA_SU_POLY_OFFSET_FRONT_SCALE..=regs::PA_SU_POLY_OFFSET_BACK_OFFSET => {
                let i = (r - regs::PA_SU_POLY_OFFSET_FRONT_SCALE) as usize;
                let o = &mut self.poly_offset[i / 2];
                if i % 2 == 0 { o.0 = f } else { o.1 = f }
            }
            // What the renderer has no use for: how the console splits its
            // memory and work, hierarchical Z, caches.
            _ => {}
        }
    }

    /// The translator's options for the vertex and the pixel shader.
    pub fn shader_options(&self) -> (xenos::Options, xenos::Options) {
        let interpolator_count = ((self.program_control >> 20 & 0xF) + 1) as u8;
        let param_gen = self.program_control >> 18 & 1 != 0;
        let vs = xenos::Options { interpolator_count, ..Default::default() };
        let ps = xenos::Options { interpolator_count, ps_param_gen: param_gen.then_some((self.context_misc >> 8 & 0xFF) as u8), ..Default::default() };
        (vs, ps)
    }

    /// The restart index if it's on.
    pub fn restart(&self) -> Option<u32> {
        self.raster.multi_prim_ib.then_some(self.restart_index)
    }

    /// `SystemConstants.ndc_scale/ndc_offset` for a render target of
    /// `width` x `height` pixels: D3D's viewport (where on), the window
    /// offset, D3D9's half-pixel offset, then screen pixels to Vulkan NDC
    /// (screen y and Vulkan framebuffer y both point down, so there's no
    /// flip). The Vulkan viewport covers the target.
    pub fn ndc_transform(&self, width: u32, height: u32) -> ([f32; 4], [f32; 4]) {
        let pick = |bit: u32, v: f32, default: f32| if self.viewport_on & bit != 0 { v } else { default };
        let (s, o) = (self.viewport_scale, self.viewport_offset);
        let (sx, ox) = (pick(vte::X_SCALE, s[0], 1.0), pick(vte::X_OFFSET, o[0], 0.0));
        let (sy, oy) = (pick(vte::Y_SCALE, s[1], 1.0), pick(vte::Y_OFFSET, o[1], 0.0));
        let (sz, oz) = (pick(vte::Z_SCALE, s[2], 1.0), pick(vte::Z_OFFSET, o[2], 0.0));
        let (wx, wy) = if self.raster.window_offset_enable { (self.window_offset.0 as f32, self.window_offset.1 as f32) } else { (0.0, 0.0) };
        let half = self.half_pixel;
        let (w, h) = (width.max(1) as f32, height.max(1) as f32);
        (
            [sx * 2.0 / w, sy * 2.0 / h, sz, 1.0],
            [(ox + wx + half) * 2.0 / w - 1.0, (oy + wy + half) * 2.0 / h - 1.0, oz, 0.0],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::regs::*;
    use super::*;

    /// Applies the transform to a clip-space position: Vulkan framebuffer pixels.
    fn to_pixels(s: &State, w: u32, h: u32, p: [f32; 4]) -> (f32, f32) {
        let (s, o) = s.ndc_transform(w, h);
        let x = (p[0] * s[0] + o[0] * p[3]) / p[3];
        let y = (p[1] * s[1] + o[1] * p[3]) / p[3];
        ((x + 1.0) * w as f32 / 2.0, (y + 1.0) * h as f32 / 2.0)
    }

    #[test]
    fn screen_space_and_viewport() {
        let mut s = State::new();
        s.set(PA_SU_VTX_CNTL, &[4]); // pix_center 0: D3D
        s.set(PA_CL_VTE_CNTL, &[0x300]); // no viewport: screen-space positions
        // The game's clear quad corner (-0.5, -0.5) lands on pixel 0's edge.
        assert_eq!(to_pixels(&s, 1280, 720, [-0.5, -0.5, 0.0, 1.0]), (0.0, 0.0));
        assert_eq!(to_pixels(&s, 1280, 720, [1279.5, 719.5, 0.0, 1.0]), (1280.0, 720.0));
        // D3D viewport: NDC (-1, 1) is the top left.
        s.set(PA_CL_VTE_CNTL, &[0x3F]);
        s.set(PA_CL_VPORT_XSCALE, &[640.0f32, 640.0, -360.0, 360.0].map(f32::to_bits));
        s.set(PA_SU_VTX_CNTL, &[1]);
        assert_eq!(to_pixels(&s, 1280, 720, [-2.0, 2.0, 0.0, 2.0]), (0.0, 0.0));
        assert_eq!(to_pixels(&s, 1280, 720, [1.0, -1.0, 0.0, 1.0]), (1280.0, 720.0));
        // A target bigger than the viewport keeps pixel coordinates.
        assert_eq!(to_pixels(&s, 1280, 2048, [1.0, -1.0, 0.0, 1.0]), (1280.0, 720.0));
    }

    /// A new state is what registers of 0 give.
    #[test]
    fn starts_as_zeroes() {
        let mut s = State::new();
        let before = format!("{s:?}");
        s.set(0x2000, &[0; 0x400]);
        assert_eq!(before, format!("{s:?}"));
    }

    #[test]
    fn runs_reach_their_fields() {
        let mut s = State::new();
        s.set(RB_SURFACE_INFO, &[0x1_0500, 0x10, 0x1_0020, 0x3_0030, 0x40, 0x50]);
        assert_eq!((s.surface.pitch, s.surface.msaa), (1280, 1));
        assert_eq!(s.colors.map(|c| c.base), [0x10, 0x30, 0x40, 0x50]);
        assert_eq!((s.depth.base, s.depth.format, s.colors[1].format), (0x20, 1, 3));
        s.set(PA_SC_WINDOW_OFFSET, &[0x7FFF_0010, 0x8000_0000, 0x02D0_0500]);
        assert_eq!(s.window_offset, (16, -1));
        assert_eq!(s.window_scissor, Scissor { x0: 0, y0: 0, x1: 1280, y1: 720, fixed: true });
        s.set(RB_STENCILREFMASK_BF, &[0x03_0201, 0x06_0504]);
        assert_eq!(s.stencil[0], StencilMasks { reference: 4, read: 5, write: 6 });
        assert_eq!(s.stencil[1], StencilMasks { reference: 1, read: 2, write: 3 });
        s.set(RB_BLENDCONTROL0, &[7]);
        s.set(RB_MODECONTROL, &[6, 8, 9, 10]);
        assert_eq!((s.mode, s.blend), (Mode::Copy, [7, 8, 9, 10]));
        s.set(PA_SU_POLY_OFFSET_FRONT_SCALE, &[1.0f32, 2.0, 3.0, 4.0].map(f32::to_bits));
        assert_eq!(s.poly_offset, [(1.0, 2.0), (3.0, 4.0)]);
        // Radius 1.0 (16 in 12.4) wide = 2 px, 1 px high; diameters 0.5..8.
        s.set(PA_SU_POINT_SIZE, &[16 << 16 | 8, 64 << 16 | 4]);
        assert_eq!((s.point_size, s.point_minmax), ([2.0, 1.0], [0.5, 8.0]));
    }

    #[test]
    fn constants_bump_their_block_once() {
        let mut s = State::new();
        s.set(0x4010, &[1, 2, 3, 4]);
        s.set(0x4806, &[0x1000 | 3, 6 << 2 | 2]);
        assert_eq!(s.constants.float4(4), [1, 2, 3, 4].map(f32::from_bits));
        assert_eq!(s.constants.texture(1)[..2], [0x1003, 26]);
        assert_eq!(s.constants.vertex(3), (0x1000, 2, 24));
        assert_eq!(s.constants.gens.0, [1, 1, 0]);
    }
}
