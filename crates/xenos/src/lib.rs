//! Xenos shader microcode → SPIR-V. **The API and the binding layout in this
//! file are the contract** with the runtime's renderer (`docs/plans/gpu.md`);
//! change them only through the coordinator.
//!
//! Input is raw microcode as the GPU sees it (from PM4 IM_LOAD /
//! IM_LOAD_IMMEDIATE, big-endian dwords already converted to host u32), not
//! a D3D shader container: everything comes from the instructions (vfetch
//! carries format/stride/offset, tfetch carries dimension and slot) plus a
//! few register-derived `Options`.

use anyhow::Result;

pub mod container;
pub mod generic;
pub mod pack;

/// A hash of this crate's sources and the lockfile: translations made by
/// another version may differ (keys of on-disk shader caches).
pub const VERSION: u64 = match u64::from_str_radix(env!("XENOS_VERSION"), 16) {
    Ok(v) => v,
    Err(_) => 0,
};

mod spv;
mod translate;
pub mod ucode;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Stage {
    Vertex,
    Pixel,
}

/// Register-derived inputs that change the translation (part of the
/// runtime's shader cache key together with the microcode hash).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Default)]
pub struct Options {
    /// SQ_PROGRAM_CNTL: number of interpolators (VS exports / PS inputs).
    pub interpolator_count: u8,
    /// SQ_CONTEXT_MISC param_gen: PS register that receives the pixel
    /// position (and facing), if enabled.
    pub ps_param_gen: Option<u8>,
    /// PS: oC i with bit i set is not exported (the renderer binds no
    /// attachment for it: masked or depth-only passes). Alpha test on oC0
    /// still applies. 0 = export every colour the shader writes.
    pub ps_dropped_outputs: u8,
    /// VS: draw point sprites as quads without a geometry shader. The
    /// renderer draws a triangle list whose vertex index is
    /// `guest index << 2 | corner` (corner 0..3: x = bit 0, y = bit 1);
    /// the shader runs on the guest index and moves the position to the
    /// corner of a screen-aligned square (`SystemConstants::point_size_xy`,
    /// or oPts.x clamped to `point_minmax`), and exports the corner (0 or 1
    /// per axis) as the point coordinate at `POINT_COORD_LOCATION`.
    pub vs_point_sprite: bool,
    /// PS: read the point coordinate at `POINT_COORD_LOCATION` into
    /// param_gen's z/w (with `vs_point_sprite` VS only; 0 otherwise).
    pub ps_point_coord: bool,
}

/// VS output / PS input location of the point sprite coordinate (vec2).
pub const POINT_COORD_LOCATION: u32 = 17;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TextureDim {
    D1,
    D2,
    D3,
    Cube,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TextureUse {
    /// Fetch constant slot 0..31.
    pub slot: u8,
    pub dim: TextureDim,
}

#[derive(Clone, Debug, Default)]
pub struct ShaderInfo {
    /// Vertex fetch constants read by vfetch, each 0..95 (`const_index * 3 +
    /// const_index_sel`); vertex fetch constant v = fetch dwords 2v..2v+1.
    pub vertex_fetch_constants: Vec<u8>,
    pub textures: Vec<TextureUse>,
    /// PS: colour targets written (bit i = oC i). VS: 0.
    pub color_targets: u8,
    pub writes_depth: bool,
    pub uses_kill: bool,
    /// VS: writes oPts (point size).
    pub writes_point_size: bool,
    /// Highest interpolator register exported (VS) or read (PS), plus one.
    pub interpolators: u8,
    /// The float constants read, as `fc` indices [lo, hi) (vertex 0-255,
    /// pixel 256-511; a relative read covers its stage's 256; (0, 0) none).
    /// None: unknown, treat every constant as read.
    pub float_constants: Option<(u16, u16)>,
    /// Approximations and unsupported features this shader hit (for logs):
    /// memexport, unknown opcodes, emulated filtering, ...
    pub notes: Vec<String>,
}

pub struct Translated {
    pub spirv: Vec<u32>,
    pub info: ShaderInfo,
    /// The generated WGSL, for dumps and debugging.
    pub wgsl: String,
}

/// Translate one shader. The entry point is named `main`.
pub fn translate(ucode: &[u32], stage: Stage, opts: &Options) -> Result<Translated> {
    let wgsl = translate_wgsl(ucode, stage, opts)?;
    let spirv = spv::compile(&wgsl.wgsl, stage)?;
    Ok(Translated {
        spirv,
        info: wgsl.info,
        wgsl: wgsl.wgsl,
    })
}

/// The WGSL and `ShaderInfo` of a shader, without compiling it.
pub struct Wgsl {
    pub wgsl: String,
    pub info: ShaderInfo,
    /// Opcodes the shader uses, as `cf:exec`, `v:mad`, `s:rcp`,
    /// `f:tfetch2D`, `vf:<vertex format>` (statistics, tests).
    pub opcodes: std::collections::BTreeSet<String>,
}

pub fn translate_wgsl(ucode: &[u32], stage: Stage, opts: &Options) -> Result<Wgsl> {
    wgsl(ucode, stage, opts, false)
}

/// A vertex shader translated with its vertex fetches' patched fields read
/// from push constants (`generic`): it draws any patched copy of `ucode`
/// given the copy's `generic::FetchLayout::push_constants`.
pub fn translate_generic_fetch(ucode: &[u32], opts: &Options) -> Result<Translated> {
    let wgsl = wgsl(ucode, Stage::Vertex, opts, true)?;
    let spirv = spv::compile(&wgsl.wgsl, Stage::Vertex)?;
    Ok(Translated {
        spirv,
        info: wgsl.info,
        wgsl: wgsl.wgsl,
    })
}

fn wgsl(ucode: &[u32], stage: Stage, opts: &Options, generic: bool) -> Result<Wgsl> {
    let (out, opcodes) = translate::generate(ucode, stage, opts, generic)?;
    Ok(Wgsl {
        wgsl: out.wgsl,
        info: out.info,
        opcodes,
    })
}

/// Descriptor set 0 (both stages), see docs/plans/gpu.md.
pub mod binding {
    /// Storage buffer, read-only: the 512 MiB guest physical memory as
    /// `array<u32>` (word i = guest physical bytes 4i..4i+3, raw, i.e. still
    /// big-endian/GPU-endian as stored; shaders swap per fetch constant).
    pub const PHYSICAL: u32 = 0;
    /// Uniform: `array<vec4<f32>, 512>`: float constants, VS c0..c255 at
    /// 0..255, PS c0..c255 at 256..511 (GPU register 0x4000 + 4*i order).
    pub const FLOAT_CONSTANTS: u32 = 1;
    /// Uniform: `struct { bools: array<vec4<u32>, 2>, loops: array<vec4<u32>, 8> }`
    /// (registers 0x4900.. 8 dwords, 0x4908.. 32 dwords).
    pub const BOOL_LOOP_CONSTANTS: u32 = 2;
    /// Uniform: `array<vec4<u32>, 48>`: the 192 fetch constant dwords
    /// (registers 0x4800..0x48BF; texture slot s = dwords 6s..6s+5; vertex
    /// fetch constant v = dwords 2v..2v+1).
    pub const FETCH_CONSTANTS: u32 = 3;
    /// Uniform: `SystemConstants` below.
    pub const SYSTEM: u32 = 4;
    /// Descriptor set 1: combined image samplers, one at binding `slot`
    /// (0..TEX_SLOTS) for each texture fetch slot sampled. In the WGSL 3D
    /// textures are at `TEX3D + slot` and cubes at `TEXCUBE + slot`; the
    /// SPIR-V pass moves them to `slot`.
    pub const TEX_SET: u32 = 1;
    /// Texture fetch slots, and bindings in the texture set.
    pub const TEX_SLOTS: u32 = 32;
    pub const TEX3D: u32 = 32;
    pub const TEXCUBE: u32 = 64;
}

/// `binding::SYSTEM` uniform, std140, written by the runtime per draw.
/// VS: `gl_Position = vec4(pos.xyz * ndc_scale.xyz + ndc_offset.xyz * pos.w, pos.w)`
/// (the runtime folds the Xenos viewport/VTE, y orientation and the D3D9
/// half-pixel offset into these; when `flags & FLAG_W_IS_RCP`, the shader
/// first sets pos.w = 1/pos.w... reserved, not used yet).
/// PS: alpha test on oC0.a against `alpha_ref` with `alpha_func` (D3D cmp
/// func 0..7, 7 = always = disabled) → discard.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct SystemConstants {
    pub ndc_scale: [f32; 4],
    pub ndc_offset: [f32; 4],
    pub flags: u32,
    pub alpha_func: u32,
    pub alpha_ref: f32,
    pub point_size: f32,
    /// Render target size in pixels (for param_gen / vpos).
    pub target_size: [f32; 2],
    pub _pad: [f32; 2],
    /// PS: oC i is multiplied by `color_exp_scale[i]` (2^RB_COLOR_INFO
    /// exp bias)...
    pub color_exp_scale: [f32; 4],
    /// ...then clamped to the range of target i's EDRAM format: (rgb min,
    /// rgb max, alpha min, alpha max), e.g. 7e3 = (0, 31.875, 0, 1), 16-bit
    /// fixed = ±32. Use ±f32::MAX for no clamp.
    pub color_clamp: [[f32; 4]; 4],
    /// Point sprites (`Options::vs_point_sprite`): the width and height in
    /// pixels (PA_SU_POINT_SIZE), used unless the VS writes oPts.x > 0...
    pub point_size_xy: [f32; 2],
    /// ...which is clamped to (min, max) diameter (PA_SU_POINT_MINMAX).
    pub point_minmax: [f32; 2],
    /// The renderer's scale per axis (render targets at this multiple of
    /// the game's size: the resolution scale, x also times the 21:9
    /// widening): pixel positions (vPos) are divided by it.
    pub res_scale: [f32; 2],
    /// Bit i: texture fetch slot i is bound at `res_scale` times its size
    /// (unnormalised coordinates, offsets and weights count game texels).
    pub scaled_textures: u32,
    /// With `ui_squeeze`: the frame's centre in game pixels. vPos x is
    /// narrowed about it too, so a pixel shader's position tests (a
    /// minimap's clip box) match the narrowed geometry.
    pub ui_centre: f32,
    /// 2D UI in a 21:9 frame, x = 0: off. Clip-space x is narrowed by x (the
    /// widening) about the centre of z and w, the frame's left and right
    /// edges in NDC; with FLAG_UI_EDGES, vertices within y of an edge keep
    /// their place.
    pub ui_squeeze: [f32; 4],
}

/// Zero everywhere except the output transform: no exponent bias, no clamp.
impl Default for SystemConstants {
    fn default() -> Self {
        SystemConstants {
            ndc_scale: [0.0; 4],
            ndc_offset: [0.0; 4],
            flags: 0,
            alpha_func: 0,
            alpha_ref: 0.0,
            point_size: 0.0,
            target_size: [0.0; 2],
            _pad: [0.0; 2],
            color_exp_scale: [1.0; 4],
            color_clamp: [[-f32::MAX, f32::MAX, -f32::MAX, f32::MAX]; 4],
            point_size_xy: [1.0; 2],
            point_minmax: [0.0, f32::MAX],
            res_scale: [1.0; 2],
            scaled_textures: 0,
            ui_centre: 0.0,
            ui_squeeze: [0.0; 4],
        }
    }
}

pub const FLAG_W_IS_RCP: u32 = 1;
/// The shader applies the texture fetch constants' sign modes 2 (biased:
/// 2x - 1) and 3 (gamma: the Xenos piecewise-linear degamma) itself, per
/// component after the constant's swizzle (so the renderer applies the
/// swizzle in the image view and leaves those modes to the shader). Off:
/// the renderer handles them (or ignores them).
pub const FLAG_TEXTURE_SIGNS: u32 = translate::FLAG_TEXTURE_SIGNS;
/// VS, with `SystemConstants::ui_squeeze`: vertices on (within a few pixels
/// of) the frame's left or right edge stay there, so full-width layers such
/// as fades cover a 21:9 frame. Vertices further out are narrowed like the
/// rest (a minimap's track runs far off-screen).
pub const FLAG_UI_EDGES: u32 = 4;
/// PS: write opaque black to oC0 and kill nothing (the pillarbox under an
/// opaque 2D draw in a 21:9 frame).
pub const FLAG_UI_FILL: u32 = 8;
