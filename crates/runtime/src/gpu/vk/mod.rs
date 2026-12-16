//! The Vulkan renderer: the command processor's `Backend`. It owns its own
//! device (the window keeps its own for presentation, so the window thread
//! never waits for rendering). EDRAM render targets are images keyed by
//! (EDRAM base, pitch, format, MSAA), drawn with dynamic rendering at 1x;
//! resolves read the image back and the CPU converts, tiles and stores it in
//! guest memory, where XE_SWAP's untile and the texture cache find it.
//!
//! Work is recorded into a command buffer per batch and submitted without
//! waiting (`kick`, after each stretch of the ring); each batch signals a
//! timeline semaphore value, and its command buffer, descriptor pools and
//! upload ring space are recycled once the GPU has passed it. D3D fences are
//! written by the GPU itself (`vkCmdUpdateBuffer` into the imported guest
//! memory). The CPU waits only for what it reads back: XE_SWAP's front
//! buffer, a texture over a resolve still in flight, CPU-converted resolves.

mod debug;
pub mod passes;
mod device;
mod edram;
mod prebuild;
mod library;
mod pack;
pub mod hazards;
pub mod index_cache;
pub mod lazy;
mod scaled;
pub mod present;
pub mod host_shaders;
pub mod spirv;

use super::cp::{Backend, Frame, FrontBuffer};
use super::draw::{self, Topology};
use super::regs::{self, BlendControl, ColorControl, ColorInfo, DepthControl, DepthInfo, ScModeCntl, SurfaceInfo};
use super::resolve;
use super::shader::{ShaderKey, ShaderState, TranslationCache};
use super::texture::{self, HostFormat, TextureFetch};
use super::watch;
use anyhow::{Context, Result, anyhow};
use ash::vk;
use device::Gpu;
use super::fx::{HashMap, HashSet};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// The overlay's Settings > MSAA: true = the game's sample counts (2X/4X),
/// false = every target 1x. The renderer applies a change at the next frame
/// boundary (`Renderer::switch_msaa`).
static MSAA_SETTING: AtomicBool = AtomicBool::new(true);

pub fn set_msaa_setting(game: bool) {
    MSAA_SETTING.store(game, Ordering::Relaxed);
}

/// `ITC_MSAA` in the environment: "0" forces 1x, anything else the game's
/// sample counts; either way the setting is ignored.
fn msaa_env() -> Option<bool> {
    static ENV: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
    *ENV.get_or_init(|| std::env::var("ITC_MSAA").ok().map(|v| v.trim() != "0"))
}

/// Whether targets should have their EDRAM sample counts now.
fn msaa_wanted() -> bool {
    msaa_env().unwrap_or_else(|| MSAA_SETTING.load(Ordering::Relaxed))
}

/// `ITC_MSAA_SWITCH=frame:0|1,...`: sets the MSAA setting at those presented
/// frames, as the overlay would (a test hook for the live switch).
fn msaa_switch_schedule(frame: u64) {
    static PLAN: std::sync::OnceLock<Vec<(u64, bool)>> = std::sync::OnceLock::new();
    let plan = PLAN.get_or_init(|| {
        let v = std::env::var("ITC_MSAA_SWITCH").unwrap_or_default();
        v.split(',')
            .filter_map(|e| {
                let (f, m) = e.trim().split_once(':')?;
                Some((f.parse().ok()?, !matches!(m.trim(), "0" | "off")))
            })
            .collect()
    });
    for &(f, on) in plan {
        if f == frame {
            tracing::info!("[vk] ITC_MSAA_SWITCH: frame {frame}: setting MSAA {}", if on { "game" } else { "off" });
            set_msaa_setting(on);
        }
    }
}

/// The overlay's Settings > Resolution: render targets (and resolved
/// textures, and the presented frame) at this multiple of the game's size.
/// Applied at the next frame boundary (`Renderer::switch_scale`).
static RES_SETTING: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
pub const MAX_SCALE: u32 = 4;

/// Host pixels per game pixel. `y` is the resolution scale; `x` is that
/// times the 21:9 widening of gameplay frames, in 32nds so keys compare
/// exactly. Positions map to `floor(x * scale)`, sizes round up.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub(super) struct Scale {
    x32: u32,
    pub(super) y: u32,
}

impl Scale {
    pub(super) const ONE: Scale = Scale { x32: 32, y: 1 };

    /// Resolution scale `res`, x widened by `wide32` / 32.
    fn new(res: u32, wide32: u32) -> Scale {
        Scale { x32: res * wide32, y: res }
    }

    pub(super) fn is_one(self) -> bool {
        self == Self::ONE
    }

    pub(super) fn x(self) -> f32 {
        self.x32 as f32 / 32.0
    }

    /// Host columns for `w` game columns.
    pub(super) fn w(self, w: u32) -> u32 {
        (w as u64 * self.x32 as u64).div_ceil(32) as u32
    }

    /// The host column game column `x` starts at.
    pub(super) fn col(self, x: i32) -> i32 {
        (x as i64 * self.x32 as i64).div_euclid(32) as i32
    }

    /// The host column range for game columns `x0..x1` (start down, end up).
    pub(super) fn cols(self, x0: i32, x1: i32) -> (i32, i32) {
        (self.col(x0), (x1 as i64 * self.x32 as i64 + 31).div_euclid(32) as i32)
    }

    pub(super) fn h(self, h: u32) -> u32 {
        h * self.y
    }
}

impl std::fmt::Display for Scale {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        if self.x32 == 32 * self.y { write!(f, "{}x", self.y) } else { write!(f, "{}x{}", self.x(), self.y) }
    }
}

pub fn set_resolution_setting(scale: u32) {
    RES_SETTING.store(scale.clamp(1, MAX_SCALE), Ordering::Relaxed);
}

/// `ITC_RES_SCALE=1..4` in the environment wins over the setting.
fn res_env() -> Option<u32> {
    static ENV: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *ENV.get_or_init(|| std::env::var("ITC_RES_SCALE").ok().and_then(|v| v.trim().parse().ok()).map(|v: u32| v.clamp(1, MAX_SCALE)))
}

/// The scale wanted now. Above 1 only with the D3D mirror: surfaces are
/// then independent images, with no EDRAM overlaps to emulate.
fn res_wanted() -> u32 {
    let s = res_env().unwrap_or_else(|| RES_SETTING.load(Ordering::Relaxed));
    if s > 1 && !crate::d3d::mirror() {
        static LOGGED: std::sync::Once = std::sync::Once::new();
        LOGGED.call_once(|| tracing::warn!("[vk] resolution {s}x needs the D3D mirror (ITC_D3D_MIRROR=0): staying at 1x"));
        return 1;
    }
    s
}

/// The overlay's Settings > Aspect ratio: 21:9 widens gameplay frames
/// (races and free roam; menus, movies and the 2D UI stay 16:9) to the
/// window's ultrawide shape. Applied at the next frame boundary.
static WIDE_SETTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The widening for the window, in 32nds of 16:9's width: 42 (21:9) to
/// 43 (2.39:1, which also serves 2.37 and 2.4 within a few pixels).
static WINDOW_WIDE32: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(42);

pub fn set_aspect_setting(wide: bool) {
    WIDE_SETTING.store(wide, Ordering::Relaxed);
}

/// The window's size (the presenter calls this when it changes).
pub fn set_window_size(width: u32, height: u32) {
    if width == 0 || height == 0 {
        return;
    }
    let w32 = (width as f64 / height as f64 / (16.0 / 9.0) * 32.0).round() as u32;
    WINDOW_WIDE32.store(w32.clamp(42, 43), Ordering::Relaxed);
}

/// `ITC_ASPECT=16:9|21:9|<ratio>` wins over the setting and the window
/// (a ratio such as 2.39 widens to it, 1.78 to 2.67, for tests).
fn aspect_env() -> Option<u32> {
    static ENV: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *ENV.get_or_init(|| {
        let v = std::env::var("ITC_ASPECT").ok()?;
        let r = match v.trim() {
            "16:9" => 16.0 / 9.0,
            "21:9" => 21.0 / 9.0,
            t => t.parse::<f64>().ok()?,
        };
        Some(((r / (16.0 / 9.0) * 32.0).round() as u32).clamp(32, 64))
    })
}

/// The x widening (32nds) the next frame wants: above 32 only in gameplay,
/// with the D3D mirror.
fn wide_wanted() -> u32 {
    let w = aspect_env().unwrap_or_else(|| if WIDE_SETTING.load(Ordering::Relaxed) { WINDOW_WIDE32.load(Ordering::Relaxed) } else { 32 });
    if w == 32 || !crate::game::framerate::in_gameplay() {
        return 32;
    }
    if !crate::d3d::mirror() {
        static LOGGED: std::sync::Once = std::sync::Once::new();
        LOGGED.call_once(|| tracing::warn!("[vk] 21:9 needs the D3D mirror (ITC_D3D_MIRROR=0): staying at 16:9"));
        return 32;
    }
    w
}

/// The widening gameplay frames get now (1: none); the camera follows it
/// (`game::widescreen`).
pub fn gameplay_widening() -> f32 {
    wide_wanted() as f32 / 32.0
}

/// `ITC_RES_SWITCH=frame:scale,...`: sets the Resolution setting at those
/// presented frames, as the overlay would (a test hook for the live switch).
fn res_switch_schedule(frame: u64) {
    static PLAN: std::sync::OnceLock<Vec<(u64, u32)>> = std::sync::OnceLock::new();
    let plan = PLAN.get_or_init(|| {
        let v = std::env::var("ITC_RES_SWITCH").unwrap_or_default();
        v.split(',')
            .filter_map(|e| {
                let (f, m) = e.trim().split_once(':')?;
                Some((f.parse().ok()?, m.trim().parse().ok()?))
            })
            .collect()
    });
    for &(f, scale) in plan {
        if f == frame {
            tracing::info!("[vk] ITC_RES_SWITCH: frame {frame}: resolution {scale}x");
            set_resolution_setting(scale);
        }
    }
}

const RING_SIZE: u64 = 256 << 20;
const READBACK_SIZE: u64 = 64 << 20;
/// Sets per descriptor pool (pools are recycled per batch).
const POOL_SETS: u32 = 256;
/// Texture sets kept across batches before they're all retired.
const SET1_CACHE_MAX: usize = 4096;
const TEX_BINDINGS: u32 = xenos::binding::TEX_SLOTS;

/// A render target key: EDRAM base, pitch, format (colour format, or
/// 0x100 | depth format), MSAA.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct RtKey {
    base: u32,
    pitch: u32,
    format: u32,
    msaa: u32,
}

impl RtKey {
    fn is_depth(&self) -> bool {
        self.format & 0x100 != 0
    }
}

struct RenderTarget {
    image: vk::Image,
    memory: vk::DeviceMemory,
    view: vk::ImageView,
    format: vk::Format,
    width: u32,
    height: u32,
    /// k_8_8_8_8 targets: an sRGB view for k_8_8_8_8_GAMMA draws (the
    /// image holds the gamma-encoded bits, as EDRAM does).
    srgb_view: vk::ImageView,
    /// Depth targets: depth-only and stencil-only views (depth resolves).
    depth_view: vk::ImageView,
    stencil_view: vk::ImageView,
    /// Host samples per pixel (1, 2, 4: the EDRAM MSAA mode, or 1 with
    /// MSAA off).
    samples: u32,
    /// The image is `scale` times `width` x `height` (the resolution
    /// scale, x wider in 21:9 frames); everything else counts in the game's
    /// pixels.
    scale: Scale,
    edram: edram::Use,
}

/// EDRAM storage format of a colour target: the _AS_ variants and gamma
/// share their base format's bits (Xenia's render target cache does the
/// same), so one image serves them all.
fn rt_storage_format(f: u32) -> u32 {
    use regs::color_format::*;
    match f {
        K_8_8_8_8_GAMMA => K_8_8_8_8,
        K_2_10_10_10_AS_10_10_10_10 => K_2_10_10_10,
        K_2_10_10_10_FLOAT_AS_16_16_16_16 => K_2_10_10_10_FLOAT,
        f => f,
    }
}

struct Texture {
    image: vk::Image,
    memory: vk::DeviceMemory,
    views: HashMap<u32, vk::ImageView>,
    host: HostFormat,
    view_type: vk::ImageViewType,
    levels: u32,
    layers: u32,
    /// Content hash of the guest ranges at the last upload; None after a
    /// GPU untile (adopted at the next CPU check).
    hash: Option<u64>,
    checked_frame: u64,
    checked_gen: u64,
    /// `watch` generation of the last check with its pages closed (0: not
    /// watched, checked every frame): clean while nothing wrote them since.
    watch_gen: u32,
    /// Checks in a row that found CPU writes; at 3 the texture is hashed
    /// every frame (no page protection) until frame `hash_until`.
    cpu_streak: u8,
    hash_until: u64,
    /// Loaded from a scaled surface: the surface's version then.
    scaled_version: u64,
    /// Written by the store shader through an unsigned-integer view
    /// (`views[STORAGE_VIEW]`): a scaled texture (`scaled.rs`).
    storage: bool,
}

/// `Texture::views` key of the storage view (guest swizzles are 12 bits).
const STORAGE_VIEW: u32 = u32::MAX;

/// `Renderer::shader_memo`: the shaders of the last draw, by (VS hash,
/// options, PS hash, options).
struct ShaderMemo {
    key: (u64, xenos::Options, u64, xenos::Options),
    vs_id: ShaderId,
    ps_id: ShaderId,
    vs_mod: vk::ShaderModule,
    ps_mod: vk::ShaderModule,
    vs_c: Arc<super::shader::Compiled>,
    ps_c: Arc<super::shader::Compiled>,
    /// The vertex shader's fetch layout, with generic vertex parts on.
    vs_layout: Option<Arc<xenos::generic::FetchLayout>>,
}

/// A memoised `texture` result (see `Renderer::tex_memo`): the view and
/// sampler, the fetch's size if it was loaded from a scaled surface, and
/// the guest ranges it was loaded from (a resolve over them drops it).
struct TexMemo {
    view: (vk::ImageView, vk::Sampler),
    scaled: Option<(u32, u32)>,
    ranges: Arc<(texture::Layout, Vec<(u32, u32)>)>,
}

/// A generic vertex part's push constants (`xenos::generic`).
type GenericPush = Arc<[[u32; 4]; xenos::generic::MAX_FETCHES]>;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct TexKey {
    base: u32,
    mip_address: u32,
    format: u32,
    width: u32,
    height: u32,
    depth: u32,
    dimension: u32,
    pitch: u32,
    tiled: bool,
    endian: u32,
    packed: bool,
    levels: u32,
    signed: bool,
    /// One, or the scale of a texture loaded from a scaled surface.
    scale: Scale,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct SamplerKey {
    clamp: [u32; 3],
    mag: u32,
    min: u32,
    mip: u32,
    aniso: u32,
    border: u32,
    lod_bias: i32,
    mip_min: u32,
    mip_max: u32,
}

/// `host_shaders` UNTILE_CS `Params` (std140).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct UntileParams {
    src_word: u32,
    pitch: u32,
    width: u32,
    height: u32,
    off_x: u32,
    off_y: u32,
    tiled: u32,
    endian: u32,
    log_bpb: u32,
    dst_word: u32,
    row_blocks: u32,
    convert: u32,
}

/// Device-local rows the untile shader writes before the image copy.
const UNTILE_SCRATCH: u64 = 64 << 20;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum ShaderId {
    Test,
    TestTextured,
    Xenos(u64, xenos::Options),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct PipelineKey {
    vs: ShaderId,
    ps: ShaderId,
    topology: Topology,
    colors: [vk::Format; 4],
    masks: [u32; 4],
    blend: [u32; 4],
    depth: vk::Format,
    /// Rasterization samples (the targets' host sample count).
    samples: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct PassKey {
    colors: [Option<RtKey>; 4],
    /// Colour targets drawn through their sRGB view (k_8_8_8_8_GAMMA).
    gamma: [bool; 4],
    depth: Option<RtKey>,
}

/// A resolve waiting for the GPU: the source region in the readback buffer.
struct Readback {
    resolve: resolve::Resolve,
    offset: u64,
    width: u32,
    height: u32,
    format: vk::Format,
    /// Copied from a scaled target: `scale` x the size; each texel takes
    /// its block's first pixel.
    scale: Scale,
}

#[derive(Default, Clone, Copy)]
struct Stats {
    drawn: u64,
    skipped_shader: u64,
    skipped_other: u64,
    noop: u64,
    pipelines: u64,
    /// Fast-linked pipelines replaced by their optimised link.
    optimised: u64,
    /// Pipelines drawn with a generic vertex part until their own was built.
    generic: u64,
    textures_uploaded: u64,
    resolves: u64,
    submits: u64,
    /// CPU waits for the GPU (and the microseconds they took).
    waits: u64,
    us_wait: u64,
    /// GPU-written fences.
    fences: u64,
    /// Microseconds in draws, texture checks/uploads, submits, resolves.
    us_draw: u64,
    us_texture: u64,
    us_submit: u64,
    us_resolve: u64,
    /// Of us_texture: hashing guest memory, untiling/converting.
    us_hash: u64,
    us_untile: u64,
    /// Submits forced by a texture read of a pending resolve's output.
    texture_waits: u64,
    /// Textures hashed (checked against guest memory).
    textures_hashed: u64,
    /// Textures untiled on the GPU from resolve output.
    textures_gpu: u64,
    /// Loaded from scaled surfaces (resolution scale).
    textures_scaled: u64,
    /// Scaled resolves written straight into their texture (`scaled.rs`).
    resolves_to_image: u64,
    /// Textures found unwritten since their last check (`watch`).
    textures_clean: u64,
    /// Set 1 descriptor sets written.
    set1_writes: u64,
    /// Texture uses answered by `tex_memo`, and looked up in full.
    tex_memo_hits: u64,
    tex_lookups: u64,
    /// Uniform blocks written to the ring (floats, bools, fetch, system).
    block_uploads: [u64; 4],
    ns_protect: u64,
    /// Nanoseconds of us_draw in: EDRAM overlap syncs, index conversion,
    /// constant blocks, set 1, command recording.
    ns_sync: u64,
    ns_index: u64,
    ns_consts: u64,
    ns_set1: u64,
    ns_record: u64,
}

/// A circular allocator in a persistently mapped host-visible buffer: the
/// bytes in use run from `tail` (the oldest batch still on the GPU) to
/// `head`, wrapping; `head == tail` is empty.
struct Ring {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    ptr: *mut u8,
    size: u64,
    head: u64,
    tail: u64,
}

impl Ring {
    fn place(&self, size: u64, align: u64) -> Option<u64> {
        let start = self.head.next_multiple_of(align);
        if self.head >= self.tail {
            if start + size <= self.size {
                return Some(start);
            }
            // Wrap: strictly below the tail, so head never meets it.
            (size < self.tail).then_some(0)
        } else {
            (start + size < self.tail).then_some(start)
        }
    }
    fn alloc(&mut self, size: u64, align: u64) -> Option<u64> {
        let start = self.place(size, align)?;
        self.head = start + size;
        Some(start)
    }
    fn fits(&self, size: u64) -> bool {
        self.place(size, 256).is_some()
    }
    fn write(&mut self, offset: u64, data: &[u8]) {
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), self.ptr.add(offset as usize), data.len()) };
    }
}

/// `ITC_TEX_MEMO=0`: every texture use is looked up in full (no per-frame
/// memo of fetch constant to view).
fn tex_memo_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ITC_TEX_MEMO").map_or(true, |v| v != "0"))
}

/// `ITC_CONST_RANGES=0`: every float constant block uploaded whole, not
/// only the constants the draw's shaders read.
fn const_ranges_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ITC_CONST_RANGES").map_or(true, |v| v != "0"))
}

/// `ITC_CONST_POISON=1` (a test): the float constants the upload skips are
/// NaN instead of stale, so a shader reading one shows.
fn const_poison() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ITC_CONST_POISON").is_ok_and(|v| v == "1"))
}

/// Whether constants [have) hold every constant in [need) (`fc` indices).
fn covers(have: (u32, u32), need: (u32, u32)) -> bool {
    need.0 >= need.1 || (have.0 <= need.0 && need.1 <= have.1)
}

/// `ITC_SET1_KEEP=0`: texture sets are written again in every batch (the
/// cache is cleared at each submit), not kept across batches.
fn set1_keep() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ITC_SET1_KEEP").map_or(true, |v| v != "0"))
}

/// `ITC_STATE_SKIP=0`: every draw binds and sets all its state again.
fn state_skip() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !std::env::var("ITC_STATE_SKIP").is_ok_and(|v| v == "0"))
}

/// A draw's bound and dynamic state, to skip what the previous draw set.
#[derive(Clone, Copy, PartialEq)]
struct DrawState {
    pipeline: vk::Pipeline,
    sets: [vk::DescriptorSet; 2],
    offsets: [u32; 4],
    index_buffer: vk::Buffer,
    viewport: [u32; 2],
    scissor: [i32; 4],
    blend: [u32; 4],
    cull: vk::CullModeFlags,
    face: vk::FrontFace,
    depth: (bool, bool, vk::CompareOp),
    stencil: bool,
    ops: [(vk::StencilOp, vk::StencilOp, vk::StencilOp, vk::CompareOp); 2],
    masks: [(u32, u32, u32); 2],
    bias: [u32; 2],
}

/// The resolve compute pipeline (imported physical memory only).
struct ResolveCompute {
    set_layout: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    module: vk::ShaderModule,
    /// A device-local copy of guest physical memory (same offsets) that
    /// resolves write; the span is then copied to the imported memory in
    /// bulk (shader writes straight to host memory over PCIe were ~170 ms
    /// per race frame).
    shadow: vk::Buffer,
    shadow_memory: vk::DeviceMemory,
    /// The texture untile pipeline (reads the shadow) and its output rows.
    untile_set_layout: vk::DescriptorSetLayout,
    untile_layout: vk::PipelineLayout,
    /// The depth resolve (depth + stencil views).
    depth_set_layout: vk::DescriptorSetLayout,
    depth_layout: vk::PipelineLayout,
    depth_pipeline: vk::Pipeline,
    depth_module: vk::ShaderModule,
    untile_pipeline: vk::Pipeline,
    untile_module: vk::ShaderModule,
    /// The colour and depth resolves of multisampled targets.
    ms_pipeline: vk::Pipeline,
    ms_module: vk::ShaderModule,
    depth_ms_pipeline: vk::Pipeline,
    depth_ms_module: vk::ShaderModule,
    scratch: vk::Buffer,
    scratch_memory: vk::DeviceMemory,
    /// Scaled surface rows straight into a texture's storage view, for 1, 2
    /// and 4 words a texel (`scaled.rs`).
    store_set_layout: vk::DescriptorSetLayout,
    store_layout: vk::PipelineLayout,
    store_pipelines: [vk::Pipeline; 3],
    store_modules: [vk::ShaderModule; 3],
    /// Scaled resolves straight into a texture's storage view (binding 4):
    /// colour [single-sampled 1 word, 2 words, multisampled 1, 2], depth
    /// [single-sampled, multisampled] (`scaled.rs`).
    image_set_layout: vk::DescriptorSetLayout,
    image_layout: vk::PipelineLayout,
    image_pipelines: [vk::Pipeline; 4],
    image_modules: [vk::ShaderModule; 4],
    depth_image_set_layout: vk::DescriptorSetLayout,
    depth_image_layout: vk::PipelineLayout,
    depth_image_pipelines: [vk::Pipeline; 2],
    depth_image_modules: [vk::ShaderModule; 2],
}

/// A submitted batch: what it holds until the GPU passes `value`.
struct Batch {
    value: u64,
    cmd: vk::CommandBuffer,
    pools: Vec<vk::DescriptorPool>,
    ring_end: u64,
}

/// `host_shaders` RESOLVE_CS `Params` (std140).
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ResolveParams {
    src: [i32; 2],
    dst: [u32; 2],
    size: [u32; 2],
    dest_word: u32,
    pitch: u32,
    tiled: u32,
    endian: u32,
    format: u32,
    swap: u32,
    scale: f32,
    log_bpp: u32,
    /// Multisampled sources: host samples averaged (bit i = sample i).
    samples: u32,
    /// Source pixels per destination texel: rows and columns (the scale).
    res: u32,
    res_x: f32,
    /// The depth resolve writing a texture too: 24-bit depth to float (1
    /// unorm, 2 20e4) or not (0).
    convert: u32,
    /// A scaled target's 1x copy when a scaled surface gets the resolve
    /// too: one pixel per texel, not the block's average (the scaled
    /// surface is what textures sample; the copy serves CPU reads and 1x
    /// fallbacks). `ITC_RESOLVE_AVERAGE=1` averages as before.
    point: u32,
    pad: u32,
}

pub struct Renderer {
    gpu: Gpu,
    resolve_cs: Option<ResolveCompute>,
    /// Guest ranges compute resolves write, with the batch (timeline value)
    /// that writes them; dropped once the GPU has passed it.
    pending: Vec<(u32, u32, u64)>,
    /// Guest physical memory as a buffer (imported, or a host-visible mirror).
    physical: vk::Buffer,
    physical_memory: vk::DeviceMemory,
    imported: bool,
    mirror: *mut u8,
    cmd_pool: vk::CommandPool,
    /// The batch being recorded (valid while `recording`).
    cmd: vk::CommandBuffer,
    free_cmds: Vec<vk::CommandBuffer>,
    /// Batch n signals n; `submitted` is the newest submitted value.
    timeline: vk::Semaphore,
    submitted: u64,
    in_flight: VecDeque<Batch>,
    recording: bool,
    /// Draws since the last `feed_gpu` check could submit.
    batch_draws: u32,
    /// Draws (or a new batch) since the last full barrier or fence write:
    /// a fence needs its own leading barrier. Everything else recorded
    /// outside passes is followed by a barrier anyway.
    dirty: bool,
    ring: Ring,
    readback: Ring,
    ubo_align: u64,
    static_pool: vk::DescriptorPool,
    /// Descriptor pools of the current batch (the last one is allocated
    /// from) and pools free for reuse.
    batch_pools: Vec<vk::DescriptorPool>,
    free_pools: Vec<vk::DescriptorPool>,
    /// Set 1 contents already written in this batch.
    set1_cache: HashMap<Vec<(u32, vk::ImageView, vk::Sampler)>, vk::DescriptorSet>,
    /// The pools of `set1_cache`'s sets: kept across batches (texture views
    /// live until a scale change, which retires them all).
    set1_pools: Vec<vk::DescriptorPool>,
    last_set1: Option<(Vec<(u32, vk::ImageView, vk::Sampler)>, vk::DescriptorSet)>,
    /// What the last draw in this command buffer bound and set (None: unknown).
    last_draw_state: Option<DrawState>,
    /// Texture layouts and their guest ranges by fetch constant.
    layouts: HashMap<[u32; 6], Arc<(texture::Layout, Vec<(u32, u32)>)>>,
    /// `texture`'s results by fetch constant and dimension, while
    /// `tex_memo_stamp` holds; a resolve drops the entries it overlaps.
    tex_memo: HashMap<[u32; 7], TexMemo>,
    tex_memo_stamp: [u64; 3],
    /// Bumped when textures or their views are destroyed.
    tex_epoch: u64,
    /// The texture bindings list, reused by every draw.
    scratch_bindings: Vec<(u32, vk::ImageView, vk::Sampler)>,
    /// The textures last pushed in this command buffer (push descriptors;
    /// pushed again whenever `last_draw_state` is gone).
    pushed: Vec<(u32, vk::ImageView, vk::Sampler)>,
    /// The last uniform blocks uploaded in this batch (bytes, ring offset).
    last_blocks: [(Vec<u8>, Option<u32>); 4],
    /// The float constants written into `last_blocks[0]`'s block: the
    /// vertex and pixel ranges (`fc` indices; the rest of it is stale).
    last_floats: [(u32, u32); 2],
    /// The constant counters of the draw being recorded, and those of the
    /// blocks at `last_blocks`' offsets (`cp::ConstGens`).
    draw_gens: crate::gpu::cp::ConstGens,
    last_gens: [u64; 3],
    set0_layout: vk::DescriptorSetLayout,
    set1_layout: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    set0: vk::DescriptorSet,
    gs: vk::ShaderModule,
    /// ITC_TEST_SHADERS: clear VS/PS, textured VS/PS.
    test_modules: Option<[vk::ShaderModule; 4]>,
    translations: TranslationCache,
    /// `user/cache` (`gpu::cache`): None when off.
    cache_dir: Option<std::path::PathBuf>,
    /// Pipelines seen, recorded for the next run's prebuild.
    pipeline_file: Option<prebuild::PipelineFile>,
    prebuild: Option<prebuild::Prebuild>,
    /// Pipeline parts to link pipelines from (`library.rs`); None: whole
    /// pipelines.
    libraries: Option<std::sync::Arc<library::Libraries>>,
    /// The shader pack's workers (`pack.rs`), its keys, and how many
    /// shaders draws used that it had / didn't have (vertex, pixel).
    pack: Option<pack::PackBuild>,
    /// Optimised links of fast-linked pipelines (`library::Optimizer`),
    /// and the pipelines they replaced, destroyed once the batch at the
    /// swap is done.
    optimizer: Option<library::Optimizer>,
    replaced: Vec<(u64, vk::Pipeline)>,
    pack_keys: HashSet<ShaderKey>,
    pack_used: [[u32; 2]; 2],
    /// Generic vertex parts (`library::generic_fetch`): on, and whether
    /// pipelines drawn with them are kept (not replaced).
    generic_fetch: Option<bool>,
    /// Fetch layouts by vertex shader hash.
    fetch_layouts: HashMap<u64, Option<Arc<xenos::generic::FetchLayout>>>,
    /// Pipelines linked with a generic vertex part, and its push constants.
    generic: HashMap<PipelineKey, GenericPush>,
    /// New data in the Vulkan pipeline cache since it was saved, and when.
    pipeline_cache_dirty: bool,
    pipeline_cache_saved: std::time::Instant,
    /// A save in progress (off the CP thread).
    pipeline_cache_saving: Option<std::thread::JoinHandle<()>>,
    modules: HashMap<(ShaderId, bool), vk::ShaderModule>,
    infos: HashMap<ShaderId, xenos::ShaderInfo>,
    pipelines: HashMap<PipelineKey, vk::Pipeline>,
    /// The last draw's shaders and pipeline: consecutive draws mostly use
    /// the same ones, so they skip the cache lookups (never freed while
    /// the renderer runs).
    shader_memo: Option<ShaderMemo>,
    pipeline_memo: Option<(PipelineKey, vk::Pipeline, Option<GenericPush>)>,
    rts: HashMap<RtKey, RenderTarget>,
    pass: Option<PassKey>,
    textures: HashMap<TexKey, Texture>,
    /// `d3d::SURFACE_GEN` when the targets were last checked against the
    /// game's surfaces.
    surface_gen: u64,
    /// The most resolution scale of the shadow and reflection targets
    /// (Settings > Shadows / Reflections), as applied.
    detail: (u32, u32),
    /// Memory of the unscaled textures (they live until shutdown).
    tex_arena: device::Arena,
    samplers: HashMap<SamplerKey, vk::Sampler>,
    dummy: [(vk::Image, vk::DeviceMemory, vk::ImageView); 3],
    dummy_sampler: vk::Sampler,
    dummies_ready: bool,
    readbacks: Vec<Readback>,
    /// Resolve destinations by guest physical address: (end, frame).
    /// Resolve destinations this frame: (start, end, generation). Textures
    /// overlapping one newer than their last check are checked again.
    resolved: Vec<(u32, u32, u64)>,
    resolve_gen: u64,
    /// Guest ranges whose shadow copy matches guest memory (resolved this
    /// frame).
    shadow_valid: Vec<(u32, u32)>,
    /// Resolved ranges only the shadow holds (the D3D mirror).
    lazy: lazy::LazyRanges,
    present: present::PresentRing,
    /// Index lists kept on the GPU (None: ITC_INDEX_CACHE=0 or no memory).
    index_cache: Option<index_cache::IndexCache>,
    /// Resolve destinations at the resolution scale, by 1x base (`scaled.rs`).
    scaled: HashMap<u32, scaled::ScaledSurface>,
    /// Freed surfaces waiting for the GPU: (timeline value, buffer, memory).
    scaled_dead: Vec<(u64, vk::Buffer, vk::DeviceMemory)>,
    scaled_version: u64,
    /// Scaled textures written by the store shader, not a buffer-to-image
    /// copy (`ITC_SCALED_STORE=0`: the copy).
    scaled_store: bool,
    /// Scaled resolves straight into the texture reading their surface
    /// (`scaled.rs`; `ITC_RESOLVE_IMAGE=0`: off).
    resolve_image: bool,
    /// The current draw's texture fetch slots bound from scaled surfaces.
    scaled_slots: u32,
    /// The widest of those, in the game's texels (a scene image: at least
    /// half the frame; HUD parts drawn to textures, such as the minimap,
    /// are narrower).
    scaled_width: u32,
    /// The tallest of those.
    scaled_height: u32,
    /// The render target resolved into each resolve destination last (by
    /// destination base), and the one resolved into the presented front
    /// buffer, with that frame's width: the 2D UI is drawn there.
    resolve_src: HashMap<u32, RtKey>,
    present_rt: Option<(RtKey, u32)>,
    hazards: hazards::Hazards,
    frame: u64,
    stats: Stats,
    frame_stats: Stats,
    logged: std::collections::HashSet<String>,
    /// `ITC_GAPS=1`: how often each known gap (`gpu-renderer.md` "Left")
    /// was hit, by name; the first of each is logged (`gap`).
    gaps: std::collections::BTreeMap<&'static str, u64>,
    /// The drawing shaders' hashes, for gap details.
    gap_shaders: (u64, u64),
    test_color: Option<[f32; 4]>,
    /// ITC_DUMP_RESOLVES: the traced frame and where its dumps go.
    dump: Option<debug::DumpConfig>,
    trace_seq: u64,
    /// EDRAM overlap tracking (`edram.rs`): the last write's number, and
    /// overlaps copied / left unconverted.
    write_seq: u64,
    /// The pass whose draws haven't been recorded as writes yet, and the
    /// rows they reached.
    tracked_pass: Option<PassKey>,
    tracked_rows: u32,
    overlaps_copied: u64,
    overlaps_unconverted: u64,
    sync_ns: u64,
    sync_calls: u64,
    unconverted_pairs: HashSet<(RtKey, RtKey)>,
    /// Cross-format/MSAA overlaps by (user, writer): count (summary).
    overlap_pairs: HashMap<(RtKey, RtKey), u64>,
    /// Draws by primitive type (all, drawn).
    prims: [[u64; 2]; 32],
    /// Render targets with their EDRAM sample count (the MSAA setting or
    /// `ITC_MSAA`, on by default); off: every target is 1x.
    msaa: bool,
    /// The device and the compute resolve can do multisampled targets.
    msaa_capable: bool,
    /// The scale render targets have now (`scale_wanted`).
    scale: Scale,
    /// EDRAM transfers across formats and sample counts (None: overlaps
    /// of different formats are only counted).
    transfer: Option<edram::Transfer>,
    overlaps_converted: u64,
    /// Overlay hook: GPU busy time for the stats panel (timestamps per batch).
    overlay_timer: Option<crate::overlay::vk::GpuTimer>,
    /// `ITC_GPU_PASSES`: GPU time per kind of work.
    pass_timer: Option<passes::PassTimer>,
    /// Fence writes deferred to the end of the batch: the newest value per
    /// physical dword.
    fence_words: HashMap<u32, [u8; 4]>,
    /// `watch::FAULTS` and GPU busy time at the last frame line.
    faults_seen: u64,
    gpu_ns_seen: u64,
}

// The raw pointers are mappings owned by the renderer, used on its thread only.
unsafe impl Send for Renderer {}

fn color_vk_format(f: u32) -> vk::Format {
    use regs::color_format::*;
    match f {
        K_8_8_8_8 | K_8_8_8_8_GAMMA => vk::Format::R8G8B8A8_UNORM,
        K_2_10_10_10 | K_2_10_10_10_AS_10_10_10_10 => vk::Format::A2B10G10R10_UNORM_PACK32,
        K_2_10_10_10_FLOAT | K_2_10_10_10_FLOAT_AS_16_16_16_16 | K_16_16_16_16_FLOAT => vk::Format::R16G16B16A16_SFLOAT,
        // 16-bit fixed EDRAM formats hold -32..32: float targets keep the
        // range (the PS clamps to it) and more than the 16 bits of precision.
        K_16_16 => vk::Format::R32G32_SFLOAT,
        K_16_16_16_16 => vk::Format::R32G32B32A32_SFLOAT,
        K_16_16_FLOAT => vk::Format::R16G16_SFLOAT,
        K_32_FLOAT => vk::Format::R32_SFLOAT,
        K_32_32_FLOAT => vk::Format::R32G32_SFLOAT,
        _ => vk::Format::R8G8B8A8_UNORM,
    }
}

/// A graphics pipeline for `key` (the renderer's, and `prebuild`'s worker
/// thread at startup).
unsafe fn create_graphics_pipeline(
    device: &ash::Device,
    layout: vk::PipelineLayout,
    gs: vk::ShaderModule,
    cache: vk::PipelineCache,
    key: &PipelineKey,
    vs: vk::ShaderModule,
    ps: vk::ShaderModule,
) -> Result<vk::Pipeline> {
    let mut stages = vec![
        vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"main"),
        vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(ps).name(c"main"),
    ];
    if key.topology == Topology::RectList {
        stages.push(vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::GEOMETRY).module(gs).name(c"main"));
    }
    let (topology, restart) = library::topology(key.topology);
    let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
    let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(topology).primitive_restart_enable(restart);
    let vp = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
    let rs = library::rasterization();
    let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::from_raw(key.samples.max(1)));
    let ds = vk::PipelineDepthStencilStateCreateInfo::default();
    let attachments = library::blend_attachments(key);
    let cb = vk::PipelineColorBlendStateCreateInfo::default().attachments(&attachments);
    let dynamic: Vec<vk::DynamicState> = library::PRE_RASTER_DYNAMIC.into_iter().chain(library::FRAGMENT_DYNAMIC).chain(library::OUTPUT_DYNAMIC).collect();
    let dy = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic);
    let has_stencil = key.depth != vk::Format::UNDEFINED;
    let mut rendering = vk::PipelineRenderingCreateInfo::default()
        .color_attachment_formats(&key.colors)
        .depth_attachment_format(key.depth)
        .stencil_attachment_format(if has_stencil { key.depth } else { vk::Format::UNDEFINED });
    let info = vk::GraphicsPipelineCreateInfo::default()
        .stages(&stages)
        .vertex_input_state(&vertex_input)
        .input_assembly_state(&ia)
        .viewport_state(&vp)
        .rasterization_state(&rs)
        .multisample_state(&ms)
        .depth_stencil_state(&ds)
        .color_blend_state(&cb)
        .dynamic_state(&dy)
        .layout(layout)
        .push_next(&mut rendering);
    let p = unsafe { device.create_graphics_pipelines(cache, &[info], None) }.map_err(|(_, e)| anyhow!("vkCreateGraphicsPipelines: {e}"))?[0];
    Ok(p)
}

/// `ITC_GAPS=1`: count the known gaps the game hits (`Renderer::gap`).
fn gaps_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ITC_GAPS").is_ok_and(|v| v != "0"))
}

/// SQ_INTERPOLATOR_CNTL: param_shade (bits 0-15, per interpolator: set
/// interpolated, clear flat) and sampling_pattern (16-31).
const SQ_INTERPOLATOR_CNTL: u32 = 0x2182;

impl Renderer {
    /// The draw-level gaps (`gaps_on`).
    /// `info`: the shaders' notes and the interpolators both use.
    fn draw_gaps(&mut self, regs: &[u32], pass: &PassKey, msaa: u32, sprites: bool, info: Option<(Vec<String>, Vec<String>, u8)>, fixed16: Option<u32>) {
        if let Some(f) = fixed16 {
            self.gap("16-bit fixed render target", || format!("format {f}, targets {:?}", pass.colors));
        }
        if pass.gamma.iter().any(|&g| g) {
            self.gap("gamma render target (sRGB curve, not the Xenos ramp)", || format!("targets {:?}", pass.gamma));
        }
        if msaa != 0 {
            self.gap("multisampled render target", || format!("msaa {msaa}"));
        }
        if ColorControl::decode(regs[regs::RB_COLORCONTROL as usize]).alpha_to_mask {
            self.gap("alpha to mask (ignored)", || format!("RB_COLORCONTROL {:08x}", regs[regs::RB_COLORCONTROL as usize]));
        }
        let clip = regs[regs::PA_CL_CLIP_CNTL as usize];
        if clip & 0x3F != 0 {
            self.gap("user clip planes (ignored)", || format!("PA_CL_CLIP_CNTL {clip:08x}"));
        }
        // The game sets param_shade for exactly the interpolators it uses
        // (5 used: 0x1F): set is interpolated, clear flat. Judged by what
        // the pixel shader reads of what the vertex shader writes (clears
        // and a VS writing none leave it 0).
        let interp = regs[SQ_INTERPOLATOR_CNTL as usize];
        let used = info.as_ref().map_or(0, |i| (1u32 << i.2.min(16)) - 1);
        if interp & used != used {
            self.gap("flat interpolation (interpolated)", || format!("SQ_INTERPOLATOR_CNTL {interp:08x}, interpolators {used:#x}"));
        }
        if sprites {
            self.gap("point sprites", String::new);
        }
        if let Some((v, p, _)) = info
            && !(v.is_empty() && p.is_empty())
        {
            self.gap("shader approximations (memexport, unknown opcodes, ...)", || format!("VS {v:?}, PS {p:?}"));
        }
    }
}

/// Whether render targets can get their EDRAM sample counts: the compute
/// resolve (it reads multisampled images; the CPU readback path can't),
/// per-sample shading (EDRAM transfers) and 2/4 samples in every render
/// target format. Whether they do is the setting (`msaa_wanted`).
fn msaa_supported(gpu: &Gpu, compute_resolve: bool) -> bool {
    if !compute_resolve || !gpu.sample_rate_shading() {
        return false;
    }
    let attach = vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED;
    let mut formats: Vec<(vk::Format, vk::ImageUsageFlags)> =
        (0..16).map(|f| (color_vk_format(f), attach | vk::ImageUsageFlags::COLOR_ATTACHMENT)).collect();
    for f in [gpu.d24s8, vk::Format::D32_SFLOAT_S8_UINT] {
        formats.push((f, attach | vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT));
    }
    let ok = formats.iter().all(|&(f, u)| gpu.supports_samples(f, u, 2) && gpu.supports_samples(f, u, 4));
    if !ok {
        tracing::warn!("[vk] a render target format can't be multisampled: MSAA off");
    }
    ok
}

/// The host samples a resolve reads (bit i = host sample i) for
/// RB_COPY_CONTROL copy_sample_select (0-3 one sample, 4 samples 0+1,
/// 5 samples 2+3, 6 all four) from a target with `samples` host samples.
/// Xenos 2x stacks its samples vertically (0 above 1); Vulkan's standard 2x
/// positions put sample 1 at the top-left and 0 at the bottom-right, so the
/// pair is swapped. The standard 4x positions follow the guest's order (top
/// left, top right, bottom left, bottom right). Depth isn't averaged: the
/// lowest selected sample.
fn resolve_sample_mask(samples: u32, select: u32, depth: bool) -> u32 {
    let guest: u32 = match (samples, select) {
        (1, _) => return 1,
        (2, 0..=3) => 1 << (select & 1),
        (2, _) => 0b11,
        (_, 0..=3) => 1 << select,
        (_, 4) => 0b0011,
        (_, 5) => 0b1100,
        _ => 0b1111,
    };
    let guest = if depth { guest & guest.wrapping_neg() } else { guest };
    host_sample_bits(samples, guest)
}

/// Guest sample bits to host sample bits (2x: the pair swapped).
fn host_sample_bits(samples: u32, guest: u32) -> u32 {
    if samples == 2 { ((guest & 1) << 1) | ((guest >> 1) & 1) } else { guest }
}

/// The unsigned-integer format the store shader writes for `bpb` bytes a texel.
fn store_format(bpb: u32) -> Option<vk::Format> {
    match bpb {
        4 => Some(vk::Format::R32_UINT),
        8 => Some(vk::Format::R32G32_UINT),
        16 => Some(vk::Format::R32G32B32A32_UINT),
        _ => None,
    }
}

fn host_vk_format(f: HostFormat) -> vk::Format {
    use HostFormat::*;
    match f {
        R8 => vk::Format::R8_UNORM,
        Rg8 => vk::Format::R8G8_UNORM,
        Rgba8 => vk::Format::R8G8B8A8_UNORM,
        A2b10g10r10 => vk::Format::A2B10G10R10_UNORM_PACK32,
        R16 => vk::Format::R16_UNORM,
        Rg16 => vk::Format::R16G16_UNORM,
        Rgba16 => vk::Format::R16G16B16A16_UNORM,
        R16f => vk::Format::R16_SFLOAT,
        Rg16f => vk::Format::R16G16_SFLOAT,
        Rgba16f => vk::Format::R16G16B16A16_SFLOAT,
        R32f => vk::Format::R32_SFLOAT,
        Rg32f => vk::Format::R32G32_SFLOAT,
        Rgba32f => vk::Format::R32G32B32A32_SFLOAT,
        Bc1 => vk::Format::BC1_RGBA_UNORM_BLOCK,
        Bc2 => vk::Format::BC2_UNORM_BLOCK,
        Bc3 => vk::Format::BC3_UNORM_BLOCK,
        Bc4 => vk::Format::BC4_UNORM_BLOCK,
        Bc5 => vk::Format::BC5_UNORM_BLOCK,
        R8s => vk::Format::R8_SNORM,
        Rg8s => vk::Format::R8G8_SNORM,
        Rgba8s => vk::Format::R8G8B8A8_SNORM,
        R16s => vk::Format::R16_SNORM,
        Rg16s => vk::Format::R16G16_SNORM,
        Rgba16s => vk::Format::R16G16B16A16_SNORM,
        Bc4s => vk::Format::BC4_SNORM_BLOCK,
        Bc5s => vk::Format::BC5_SNORM_BLOCK,
    }
}

/// Bytes per texel of the formats render targets use.
fn format_bytes(f: vk::Format) -> u32 {
    match f {
        vk::Format::R16G16B16A16_SFLOAT | vk::Format::R16G16B16A16_SNORM | vk::Format::R32G32_SFLOAT => 8,
        vk::Format::R32G32B32A32_SFLOAT => 16,
        _ => 4,
    }
}

/// One texel of a read-back render target as RGBA floats.
fn decode_texel(f: vk::Format, b: &[u8]) -> [f32; 4] {
    let u16s = |i: usize| u16::from_le_bytes([b[i], b[i + 1]]);
    let sn = |v: u16| (v as i16 as f32 / 32767.0).max(-1.0);
    match f {
        vk::Format::R8G8B8A8_UNORM => [b[0] as f32 / 255.0, b[1] as f32 / 255.0, b[2] as f32 / 255.0, b[3] as f32 / 255.0],
        vk::Format::A2B10G10R10_UNORM_PACK32 => {
            let v = u32::from_le_bytes(b[..4].try_into().unwrap());
            [(v & 0x3FF) as f32 / 1023.0, ((v >> 10) & 0x3FF) as f32 / 1023.0, ((v >> 20) & 0x3FF) as f32 / 1023.0, (v >> 30) as f32 / 3.0]
        }
        vk::Format::R16G16B16A16_SFLOAT => [0, 2, 4, 6].map(|i| resolve::f16_to_f32(u16s(i))),
        vk::Format::R16G16_SFLOAT => [resolve::f16_to_f32(u16s(0)), resolve::f16_to_f32(u16s(2)), 0.0, 1.0],
        vk::Format::R16G16B16A16_SNORM => [0, 2, 4, 6].map(|i| sn(u16s(i))),
        vk::Format::R16G16_SNORM => [sn(u16s(0)), sn(u16s(2)), 0.0, 1.0],
        vk::Format::R32_SFLOAT => [f32::from_le_bytes(b[..4].try_into().unwrap()), 0.0, 0.0, 1.0],
        vk::Format::R32G32_SFLOAT => [f32::from_le_bytes(b[..4].try_into().unwrap()), f32::from_le_bytes(b[4..8].try_into().unwrap()), 0.0, 1.0],
        vk::Format::R32G32B32A32_SFLOAT => [0, 4, 8, 12].map(|i| f32::from_le_bytes(b[i..i + 4].try_into().unwrap())),
        _ => [0.0; 4],
    }
}

/// A signed 16-bit fixed EDRAM component (-32..32).
fn fixed16(v: u16) -> f32 {
    (v as i16 as f32 / 32767.0 * 32.0).max(-32.0)
}

/// PS output clamp of a colour target's EDRAM format (rgb min, rgb max,
/// alpha min, alpha max; `xenos::SystemConstants::color_clamp`). Unorm and
/// half-float formats are clamped by their host format already.
fn output_clamp(format: u32) -> [f32; 4] {
    use regs::color_format::*;
    match format {
        K_2_10_10_10_FLOAT | K_2_10_10_10_FLOAT_AS_16_16_16_16 => [0.0, 31.875, 0.0, 1.0],
        K_16_16 | K_16_16_16_16 => [-32.0, 32.0, -32.0, 32.0],
        _ => [-f32::MAX, f32::MAX, -f32::MAX, f32::MAX],
    }
}

/// RB_COLOR_CLEAR in the target's format (component i in bits 8i for 32 bpp).
fn clear_color(format: u32, hi: u32, lo: u32) -> vk::ClearColorValue {
    use regs::color_format::*;
    let f = match format {
        K_2_10_10_10 | K_2_10_10_10_AS_10_10_10_10 => {
            [(hi & 0x3FF) as f32 / 1023.0, ((hi >> 10) & 0x3FF) as f32 / 1023.0, ((hi >> 20) & 0x3FF) as f32 / 1023.0, (hi >> 30) as f32 / 3.0]
        }
        K_16_16_FLOAT => [resolve::f16_to_f32(hi as u16), resolve::f16_to_f32((hi >> 16) as u16), 0.0, 1.0],
        // 32 bpp 7e3: the EDRAM word, red in the low bits.
        K_2_10_10_10_FLOAT | K_2_10_10_10_FLOAT_AS_16_16_16_16 => [
            resolve::float10_7e3_to_f32(hi & 0x3FF),
            resolve::float10_7e3_to_f32((hi >> 10) & 0x3FF),
            resolve::float10_7e3_to_f32((hi >> 20) & 0x3FF),
            (hi >> 30) as f32 / 3.0,
        ],
        // Signed 16-bit fixed, -32..32.
        K_16_16 => [fixed16(hi as u16), fixed16((hi >> 16) as u16), 0.0, 1.0],
        K_16_16_16_16 => [fixed16((hi >> 16) as u16), fixed16(hi as u16), fixed16((lo >> 16) as u16), fixed16(lo as u16)],
        K_16_16_16_16_FLOAT => [
            resolve::f16_to_f32((hi >> 16) as u16),
            resolve::f16_to_f32(hi as u16),
            resolve::f16_to_f32((lo >> 16) as u16),
            resolve::f16_to_f32(lo as u16),
        ],
        K_32_FLOAT => [f32::from_bits(hi), 0.0, 0.0, 0.0],
        K_32_32_FLOAT => [f32::from_bits(hi), f32::from_bits(lo), 0.0, 0.0],
        _ => [0, 1, 2, 3].map(|i| ((hi >> (8 * i)) & 0xFF) as f32 / 255.0),
    };
    vk::ClearColorValue { float32: f }
}

fn blend_factor(f: u32) -> vk::BlendFactor {
    use vk::BlendFactor as B;
    match f {
        0 => B::ZERO,
        1 => B::ONE,
        4 => B::SRC_COLOR,
        5 => B::ONE_MINUS_SRC_COLOR,
        6 => B::SRC_ALPHA,
        7 => B::ONE_MINUS_SRC_ALPHA,
        8 => B::DST_COLOR,
        9 => B::ONE_MINUS_DST_COLOR,
        10 => B::DST_ALPHA,
        11 => B::ONE_MINUS_DST_ALPHA,
        12 => B::CONSTANT_COLOR,
        13 => B::ONE_MINUS_CONSTANT_COLOR,
        14 => B::CONSTANT_ALPHA,
        15 => B::ONE_MINUS_CONSTANT_ALPHA,
        16 => B::SRC_ALPHA_SATURATE,
        _ => B::ONE,
    }
}

fn blend_op(o: u32) -> vk::BlendOp {
    match o {
        1 => vk::BlendOp::SUBTRACT,
        2 => vk::BlendOp::MIN,
        3 => vk::BlendOp::MAX,
        4 => vk::BlendOp::REVERSE_SUBTRACT,
        _ => vk::BlendOp::ADD,
    }
}

fn address_mode(c: u32) -> vk::SamplerAddressMode {
    match c {
        0 => vk::SamplerAddressMode::REPEAT,
        1 | 3 | 5 => vk::SamplerAddressMode::MIRRORED_REPEAT,
        6 | 7 => vk::SamplerAddressMode::CLAMP_TO_BORDER,
        _ => vk::SamplerAddressMode::CLAMP_TO_EDGE,
    }
}

fn swizzle_component(s: u32) -> vk::ComponentSwizzle {
    match s & 7 {
        0 => vk::ComponentSwizzle::R,
        1 => vk::ComponentSwizzle::G,
        2 => vk::ComponentSwizzle::B,
        3 => vk::ComponentSwizzle::A,
        4 => vk::ComponentSwizzle::ZERO,
        _ => vk::ComponentSwizzle::ONE,
    }
}

impl Renderer {
    pub fn new() -> Result<Renderer> {
        let gpu = Gpu::new()?;
        unsafe { Self::with_gpu(gpu) }
    }

    unsafe fn with_gpu(mut gpu: Gpu) -> Result<Renderer> {
        unsafe {
            let cache_dir = super::cache::dir();
            gpu.pipeline_cache = prebuild::load_pipeline_cache(&gpu.device, cache_dir.as_deref());
            let d = &gpu.device;
            let (physical, physical_memory, imported, mirror) = gpu.physical_memory_buffer()?;
            let cmd_pool = d.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(gpu.family).flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?;
            let mut type_info = vk::SemaphoreTypeCreateInfo::default().semaphore_type(vk::SemaphoreType::TIMELINE).initial_value(0);
            let timeline = d.create_semaphore(&vk::SemaphoreCreateInfo::default().push_next(&mut type_info), None)?;
            let (rb, rm, rp) = gpu.host_buffer(
                RING_SIZE,
                vk::BufferUsageFlags::UNIFORM_BUFFER | vk::BufferUsageFlags::INDEX_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::STORAGE_BUFFER,
                false,
            )?;
            let ring = Ring { buffer: rb, memory: rm, ptr: rp, size: RING_SIZE, head: 0, tail: 0 };
            let (bb, bm, bp) = gpu.host_buffer(READBACK_SIZE, vk::BufferUsageFlags::TRANSFER_DST, true)?;
            let readback = Ring { buffer: bb, memory: bm, ptr: bp, size: READBACK_SIZE, head: 0, tail: 0 };
            let ubo_align = gpu.limits.min_uniform_buffer_offset_alignment.max(256);

            // Set 0: physical memory + four dynamic uniform buffers. Set 1: textures.
            let stages = vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT | vk::ShaderStageFlags::GEOMETRY;
            let mut b0 = vec![vk::DescriptorSetLayoutBinding::default()
                .binding(xenos::binding::PHYSICAL)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .descriptor_count(1)
                .stage_flags(stages)];
            for b in [xenos::binding::FLOAT_CONSTANTS, xenos::binding::BOOL_LOOP_CONSTANTS, xenos::binding::FETCH_CONSTANTS, xenos::binding::SYSTEM] {
                b0.push(
                    vk::DescriptorSetLayoutBinding::default()
                        .binding(b)
                        .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC)
                        .descriptor_count(1)
                        .stage_flags(stages),
                );
            }
            let set0_layout = d.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&b0), None)?;
            let b1: Vec<_> = (0..TEX_BINDINGS)
                .map(|i| {
                    vk::DescriptorSetLayoutBinding::default()
                        .binding(i)
                        .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                        .descriptor_count(1)
                        .stage_flags(stages)
                })
                .collect();
            let flags1 = vec![vk::DescriptorBindingFlags::PARTIALLY_BOUND; b1.len()];
            let mut flags1_info = vk::DescriptorSetLayoutBindingFlagsCreateInfo::default().binding_flags(&flags1);
            let mut info1 = vk::DescriptorSetLayoutCreateInfo::default().bindings(&b1);
            if gpu.partially_bound {
                info1 = info1.push_next(&mut flags1_info);
            }
            if gpu.push_descriptor.is_some() {
                // Draws push their textures (`Renderer::push_textures`).
                info1 = info1.flags(vk::DescriptorSetLayoutCreateFlags::PUSH_DESCRIPTOR_KHR);
                tracing::info!("[vk] textures go to draws as push descriptors");
            }
            let set1_layout = d.create_descriptor_set_layout(&info1, None)?;
            let layouts = [set0_layout, set1_layout];
            // Generic vertex parts' fetch layouts (`xenos::generic`).
            let push_range = gpu.limits.max_push_constants_size >= xenos::generic::PUSH_BYTES;
            let push = [vk::PushConstantRange::default().stage_flags(vk::ShaderStageFlags::VERTEX).size(xenos::generic::PUSH_BYTES)];
            let layout = d.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&layouts).push_constant_ranges(if push_range { &push } else { &[] }), None)?;

            let static_sizes = [
                vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_BUFFER, descriptor_count: 1 },
                vk::DescriptorPoolSize { ty: vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC, descriptor_count: 4 },
            ];
            let static_pool = d.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(1).pool_sizes(&static_sizes), None)?;
            let set0 = d.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(static_pool).set_layouts(&[set0_layout]))?[0];
            let phys_info = [vk::DescriptorBufferInfo { buffer: physical, offset: 0, range: vk::WHOLE_SIZE }];
            let ubo = |range: u64| [vk::DescriptorBufferInfo { buffer: ring.buffer, offset: 0, range }];
            let (u1, u2, u3, u4) = (ubo(8192), ubo(160), ubo(768), ubo(std::mem::size_of::<xenos::SystemConstants>() as u64));
            let mut writes = vec![vk::WriteDescriptorSet::default()
                .dst_set(set0)
                .dst_binding(0)
                .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                .buffer_info(&phys_info)];
            for (b, info) in [(1, &u1), (2, &u2), (3, &u3), (4, &u4)] {
                writes.push(
                    vk::WriteDescriptorSet::default()
                        .dst_set(set0)
                        .dst_binding(b)
                        .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER_DYNAMIC)
                        .buffer_info(info),
                );
            }
            d.update_descriptor_sets(&writes, &[]);

            let gs = gpu.shader_module(&spirv::rect_list_geometry_shader())?;
            let test_modules = if std::env::var("ITC_TEST_SHADERS").is_ok_and(|v| v != "0") {
                let vs = gpu.shader_module(&host_shaders::test_vs()?)?;
                let ps = gpu.shader_module(&host_shaders::test_ps()?)?;
                let tvs = gpu.shader_module(&host_shaders::textured_vs()?)?;
                let tps = gpu.shader_module(&host_shaders::textured_ps()?)?;
                tracing::info!("[vk] ITC_TEST_SHADERS: built-in test shaders replace every translated shader");
                Some([vs, ps, tvs, tps])
            } else {
                None
            };
            let dummy = [
                gpu.image(vk::ImageType::TYPE_2D, vk::Format::R8G8B8A8_UNORM, 1, 1, 1, 1, vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST, vk::ImageViewType::TYPE_2D)?,
                gpu.image(vk::ImageType::TYPE_3D, vk::Format::R8G8B8A8_UNORM, 1, 1, 1, 1, vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST, vk::ImageViewType::TYPE_3D)?,
                gpu.image(vk::ImageType::TYPE_2D, vk::Format::R8G8B8A8_UNORM, 1, 1, 1, 6, vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST, vk::ImageViewType::CUBE)?,
            ];
            let dummy_sampler = d.create_sampler(&vk::SamplerCreateInfo::default(), None)?;
            let resolve_cs = if imported && std::env::var("ITC_CPU_RESOLVE").is_err() {
                let b = [
                    vk::DescriptorSetLayoutBinding::default()
                        .binding(0)
                        .descriptor_type(vk::DescriptorType::STORAGE_BUFFER)
                        .descriptor_count(1)
                        .stage_flags(vk::ShaderStageFlags::COMPUTE),
                    vk::DescriptorSetLayoutBinding::default()
                        .binding(1)
                        .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                        .descriptor_count(1)
                        .stage_flags(vk::ShaderStageFlags::COMPUTE),
                    vk::DescriptorSetLayoutBinding::default()
                        .binding(2)
                        .descriptor_type(vk::DescriptorType::UNIFORM_BUFFER)
                        .descriptor_count(1)
                        .stage_flags(vk::ShaderStageFlags::COMPUTE),
                ];
                let set_layout = d.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&b), None)?;
                let layout = d.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&[set_layout]), None)?;
                let module = gpu.shader_module(&host_shaders::resolve_cs()?)?;
                let stage = vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::COMPUTE).module(module).name(c"main");
                let pipeline = d
                    .create_compute_pipelines(gpu.pipeline_cache, &[vk::ComputePipelineCreateInfo::default().stage(stage).layout(layout)], None)
                    .map_err(|(_, e)| anyhow!("resolve compute pipeline: {e}"))?[0];
                let (shadow, shadow_memory) = gpu.device_buffer(
                    device::PHYSICAL_SIZE,
                    vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST,
                )?;
                let sb = |i: u32, ty: vk::DescriptorType| {
                    vk::DescriptorSetLayoutBinding::default().binding(i).descriptor_type(ty).descriptor_count(1).stage_flags(vk::ShaderStageFlags::COMPUTE)
                };
                let ub = [sb(0, vk::DescriptorType::STORAGE_BUFFER), sb(1, vk::DescriptorType::STORAGE_BUFFER), sb(2, vk::DescriptorType::UNIFORM_BUFFER)];
                let untile_set_layout = d.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&ub), None)?;
                let untile_layout = d.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&[untile_set_layout]), None)?;
                let untile_module = gpu.shader_module(&host_shaders::untile_cs()?)?;
                let stage = vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::COMPUTE).module(untile_module).name(c"main");
                let untile_pipeline = d
                    .create_compute_pipelines(gpu.pipeline_cache, &[vk::ComputePipelineCreateInfo::default().stage(stage).layout(untile_layout)], None)
                    .map_err(|(_, e)| anyhow!("untile compute pipeline: {e}"))?[0];
                let db = [
                    sb(0, vk::DescriptorType::STORAGE_BUFFER),
                    sb(1, vk::DescriptorType::SAMPLED_IMAGE),
                    sb(2, vk::DescriptorType::UNIFORM_BUFFER),
                    sb(3, vk::DescriptorType::SAMPLED_IMAGE),
                ];
                let depth_set_layout = d.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&db), None)?;
                let depth_layout = d.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&[depth_set_layout]), None)?;
                let depth_module = gpu.shader_module(&host_shaders::resolve_depth_cs()?)?;
                let stage = vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::COMPUTE).module(depth_module).name(c"main");
                let depth_pipeline = d
                    .create_compute_pipelines(gpu.pipeline_cache, &[vk::ComputePipelineCreateInfo::default().stage(stage).layout(depth_layout)], None)
                    .map_err(|(_, e)| anyhow!("depth resolve pipeline: {e}"))?[0];
                let compute = |module: vk::ShaderModule, layout: vk::PipelineLayout| {
                    let stage = vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::COMPUTE).module(module).name(c"main");
                    d.create_compute_pipelines(gpu.pipeline_cache, &[vk::ComputePipelineCreateInfo::default().stage(stage).layout(layout)], None)
                        .map_err(|(_, e)| anyhow!("compute pipeline: {e}"))
                        .map(|p| p[0])
                };
                let ms_module = gpu.shader_module(&host_shaders::resolve_ms_cs()?)?;
                let ms_pipeline = compute(ms_module, layout)?;
                let depth_ms_module = gpu.shader_module(&host_shaders::resolve_depth_ms_cs()?)?;
                let depth_ms_pipeline = compute(depth_ms_module, depth_layout)?;
                let (scratch, scratch_memory) =
                    gpu.device_buffer(UNTILE_SCRATCH, vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC)?;
                let stb = [sb(0, vk::DescriptorType::STORAGE_BUFFER), sb(1, vk::DescriptorType::STORAGE_IMAGE), sb(2, vk::DescriptorType::UNIFORM_BUFFER)];
                let store_set_layout = d.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&stb), None)?;
                let store_layout = d.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&[store_set_layout]), None)?;
                let mut store_modules = [vk::ShaderModule::null(); 3];
                let mut store_pipelines = [vk::Pipeline::null(); 3];
                for (i, words) in [1, 2, 4].into_iter().enumerate() {
                    store_modules[i] = gpu.shader_module(&host_shaders::store_cs(words)?)?;
                    store_pipelines[i] = compute(store_modules[i], store_layout)?;
                }
                let ib = [b[0], b[1], b[2], sb(4, vk::DescriptorType::STORAGE_IMAGE)];
                let image_set_layout = d.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&ib), None)?;
                let image_layout = d.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&[image_set_layout]), None)?;
                let mut image_modules = [vk::ShaderModule::null(); 4];
                let mut image_pipelines = [vk::Pipeline::null(); 4];
                for (i, (ms, words)) in [(false, 1), (false, 2), (true, 1), (true, 2)].into_iter().enumerate() {
                    image_modules[i] = gpu.shader_module(&host_shaders::resolve_image_cs(ms, words)?)?;
                    image_pipelines[i] = compute(image_modules[i], image_layout)?;
                }
                let dib = [db[0], db[1], db[2], db[3], sb(4, vk::DescriptorType::STORAGE_IMAGE)];
                let depth_image_set_layout = d.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&dib), None)?;
                let depth_image_layout = d.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&[depth_image_set_layout]), None)?;
                let mut depth_image_modules = [vk::ShaderModule::null(); 2];
                let mut depth_image_pipelines = [vk::Pipeline::null(); 2];
                for (i, ms) in [false, true].into_iter().enumerate() {
                    depth_image_modules[i] = gpu.shader_module(&host_shaders::resolve_depth_image_cs(ms)?)?;
                    depth_image_pipelines[i] = compute(depth_image_modules[i], depth_image_layout)?;
                }
                Some(ResolveCompute {
                    set_layout,
                    layout,
                    pipeline,
                    module,
                    shadow,
                    shadow_memory,
                    untile_set_layout,
                    untile_layout,
                    depth_set_layout,
                    depth_layout,
                    depth_pipeline,
                    depth_module,
                    untile_pipeline,
                    untile_module,
                    ms_pipeline,
                    ms_module,
                    depth_ms_pipeline,
                    depth_ms_module,
                    scratch,
                    scratch_memory,
                    store_set_layout,
                    store_layout,
                    store_pipelines,
                    store_modules,
                    image_set_layout,
                    image_layout,
                    image_pipelines,
                    image_modules,
                    depth_image_set_layout,
                    depth_image_layout,
                    depth_image_pipelines,
                    depth_image_modules,
                })
            } else {
                None
            };
            let scaled_store = resolve_cs.is_some() && std::env::var("ITC_SCALED_STORE").map_or(true, |v| v != "0");
            let resolve_image = scaled_store && std::env::var("ITC_RESOLVE_IMAGE").map_or(true, |v| v != "0");
            let msaa_capable = msaa_supported(&gpu, resolve_cs.is_some());
            let msaa = msaa_capable && msaa_wanted();
            let transfer = if gpu.sample_rate_shading() && std::env::var("ITC_NO_EDRAM_TRANSFER").is_err() {
                edram::Transfer::new(&gpu).map_err(|e| tracing::warn!("[vk] EDRAM transfers unavailable: {e:#}")).ok()
            } else {
                None
            };
            // Translations and pipelines from earlier runs (`gpu::cache`): the
            // recorded pipelines whose shaders are cached are rebuilt now.
            let translations = TranslationCache::new(cache_dir.as_deref());
            let (pipeline_file, recorded) = cache_dir.as_deref().and_then(prebuild::PipelineFile::open).map_or((None, Vec::new()), |(f, k)| (Some(f), k));
            let jobs: Vec<_> = recorded
                .iter()
                .filter_map(|k| {
                    let (ShaderId::Xenos(vh, vo), ShaderId::Xenos(ph, po)) = (k.vs, k.ps) else { return None };
                    Some(prebuild::Job {
                        key: *k,
                        vs: translations.cached(&ShaderKey { hash: vh, stage: xenos::Stage::Vertex, opts: vo })?,
                        ps: translations.cached(&ShaderKey { hash: ph, stage: xenos::Stage::Pixel, opts: po })?,
                    })
                })
                .collect();
            if cache_dir.is_some() {
                tracing::info!("[cache] {} translated shaders loaded; {} recorded pipelines, {} to prebuild", translations.loaded, recorded.len(), jobs.len());
            }
            let libraries = gpu.pipeline_libraries.then(|| std::sync::Arc::new(library::Libraries::new(d.clone(), layout, gs, gpu.pipeline_cache)));
            let generic_fetch = library::generic_fetch().filter(|keep| push_range && libraries.is_some() && (*keep || library::optimise()));
            let prebuild = (!jobs.is_empty()).then(|| prebuild::Prebuild::start(d.clone(), layout, gs, gpu.pipeline_cache, libraries.clone(), jobs));
            let mut pack_keys = HashSet::default();
            let pack = libraries.as_ref().zip(pack::load()).map(|(l, shaders)| {
                let items = pack::items(shaders, |k| translations.cached(k), generic_fetch.is_some());
                pack_keys.extend(items.iter().filter(|i| i.generic.is_none()).map(|i| i.key));
                let cached = items.iter().filter(|i| i.cached.is_some()).count();
                let generic = items.iter().filter(|i| i.generic.is_some()).count();
                tracing::info!("[cache] shader pack: {} pixel shaders ({cached} already translated), {generic} generic vertex shaders", items.len() - generic);
                pack::PackBuild::start(d.clone(), l.clone(), items, if msaa { vec![1, 2, 4] } else { vec![1] })
            });
            tracing::info!(
                "[vk] renderer on {}: resolves {}; guest physical memory {}; MSAA {}; pipelines {}",
                gpu.name,
                if resolve_cs.is_some() { "by compute shader into guest memory" } else { "read back and converted on the CPU" },
                if imported { "imported with VK_EXT_external_memory_host (zero copy)" } else { "mirrored in a host-visible buffer (ranges copied per draw)" },
                match (msaa, msaa_capable) {
                    (true, _) => "2x/4x targets multisampled",
                    (false, true) => "off (2x/4x targets drawn at 1x; the setting or ITC_MSAA)",
                    (false, false) => "unavailable (2x/4x targets drawn at 1x)",
                },
                if libraries.is_some() { "linked from libraries" } else { "created whole" }
            );
            Ok(Renderer {
                resolve_cs,
                pending: Vec::new(),
                physical,
                physical_memory,
                imported,
                mirror,
                cmd_pool,
                cmd: vk::CommandBuffer::null(),
                free_cmds: Vec::new(),
                timeline,
                submitted: 0,
                in_flight: VecDeque::new(),
                recording: false,
                batch_draws: 0,
                dirty: false,
                ring,
                readback,
                ubo_align,
                static_pool,
                batch_pools: Vec::new(),
                free_pools: Vec::new(),
                set1_cache: HashMap::default(),
                set1_pools: Vec::new(),
                last_set1: None,
                last_draw_state: None,
                layouts: HashMap::default(),
                tex_memo: HashMap::default(),
                tex_memo_stamp: [u64::MAX; 3],
                tex_epoch: 0,
                scratch_bindings: Vec::new(),
                pushed: Vec::new(),
                last_blocks: Default::default(),
                last_floats: [(0, 0); 2],
                draw_gens: Default::default(),
                last_gens: [0; 3],
                set0_layout,
                set1_layout,
                layout,
                set0,
                gs,
                test_modules,
                translations,
                cache_dir,
                pipeline_file,
                prebuild,
                optimizer: libraries.as_ref().filter(|_| library::optimise()).map(|l| library::Optimizer::start(l.clone())),
                libraries,
                pack,
                replaced: Vec::new(),
                pack_keys,
                pack_used: [[0; 2]; 2],
                generic_fetch,
                fetch_layouts: HashMap::default(),
                generic: HashMap::default(),
                pipeline_cache_dirty: false,
                pipeline_cache_saved: std::time::Instant::now(),
                pipeline_cache_saving: None,
                modules: HashMap::default(),
                infos: HashMap::default(),
                pipelines: HashMap::default(),
                shader_memo: None,
                pipeline_memo: None,
                rts: HashMap::default(),
                pass: None,
                textures: HashMap::default(),
                tex_arena: device::Arena::default(),
                surface_gen: 0,
                detail: detail_wanted(),
                samplers: HashMap::default(),
                dummy,
                dummy_sampler,
                dummies_ready: false,
                readbacks: Vec::new(),
                resolved: Vec::new(),
                resolve_gen: 0,
                shadow_valid: Vec::new(),
                lazy: Default::default(),
                present: Default::default(),
                scaled: HashMap::default(),
                scaled_dead: Vec::new(),
                scaled_version: 0,
                scaled_store,
                resolve_image,
                scaled_slots: 0,
                scaled_width: 0,
                scaled_height: 0,
                resolve_src: HashMap::default(),
                present_rt: None,
                index_cache: if index_cache::enabled() {
                    index_cache::IndexCache::new(&gpu).map_err(|e| tracing::warn!("[vk] no index cache: {e:#}")).ok()
                } else {
                    None
                },
                hazards: Default::default(),
                frame: 0,
                stats: Stats::default(),
                frame_stats: Stats::default(),
                logged: Default::default(),
                gaps: Default::default(),
                gap_shaders: (0, 0),
                test_color: std::env::var("ITC_TEST_COLOR").ok().and_then(|v| {
                    let c: Vec<f32> = v.split(',').filter_map(|s| s.trim().parse().ok()).collect();
                    (c.len() == 4).then(|| [c[0], c[1], c[2], c[3]])
                }),
                dump: debug::config(),
                trace_seq: 0,
                write_seq: 0,
                tracked_pass: None,
                tracked_rows: 0,
                overlaps_copied: 0,
                overlaps_unconverted: 0,
                sync_ns: 0,
                sync_calls: 0,
                unconverted_pairs: HashSet::default(),
                overlap_pairs: HashMap::default(),
                prims: [[0; 2]; 32],
                msaa,
                msaa_capable,
                scale: Scale::new(res_wanted(), 32),
                transfer,
                overlaps_converted: 0,
                overlay_timer: crate::overlay::vk::GpuTimer::new(&gpu.instance, gpu._physical, gpu.family, &gpu.device),
                pass_timer: passes::PassTimer::new(&gpu.instance, gpu._physical, gpu.family, &gpu.device),
                fence_words: HashMap::default(),
                faults_seen: 0,
                gpu_ns_seen: 0,
                gpu,
            })
        }
    }

    /// Counts a hit of the known gap `name` (`ITC_GAPS=1` only, see
    /// `gaps_on`), logging the first with `detail`.
    fn gap(&mut self, name: &'static str, detail: impl FnOnce() -> String) {
        let n = self.gaps.entry(name).or_insert(0);
        *n += 1;
        if *n == 1 {
            tracing::warn!("[gap] {name}: {} (frame {}, shaders {:016x}/{:016x})", detail(), self.frame, self.gap_shaders.0, self.gap_shaders.1);
        }
    }

    fn log_once(&mut self, msg: String) {
        if self.logged.insert(msg.clone()) {
            tracing::warn!("[vk] {msg}");
        }
    }

    /// The newest timeline value the GPU has passed.
    /// Between draws: submits what is recorded when the GPU has run out of
    /// work, so it doesn't sit idle while the rest of the segment is decoded.
    /// `ITC_GPU_FEED=N` checks every N draws (default 16, 0 = off).
    fn feed_gpu(&mut self) {
        static EVERY: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
        let every = *EVERY.get_or_init(|| std::env::var("ITC_GPU_FEED").ok().and_then(|v| v.parse().ok()).unwrap_or(16));
        if every == 0 || !self.recording {
            return;
        }
        self.batch_draws += 1;
        if self.batch_draws % every != 0 || self.completed() < self.submitted {
            return;
        }
        self.kick();
    }

    fn completed(&self) -> u64 {
        unsafe { self.gpu.device.get_semaphore_counter_value(self.timeline) }.unwrap_or(0)
    }

    /// Waits until the GPU has passed `value` (submitted already).
    fn wait_value(&mut self, value: u64) -> Result<()> {
        if value == 0 || self.completed() >= value {
            return Ok(());
        }
        let t0 = std::time::Instant::now();
        let sems = [self.timeline];
        let values = [value];
        unsafe { self.gpu.device.wait_semaphores(&vk::SemaphoreWaitInfo::default().semaphores(&sems).values(&values), u64::MAX)? };
        let us = t0.elapsed().as_micros() as u64;
        self.stats.waits += 1;
        self.frame_stats.waits += 1;
        self.stats.us_wait += us;
        self.frame_stats.us_wait += us;
        Ok(())
    }

    /// Recycles what the batches the GPU has finished held.
    fn reclaim(&mut self) {
        let done = self.completed();
        while self.in_flight.front().is_some_and(|b| b.value <= done) {
            let b = self.in_flight.pop_front().unwrap();
            self.free_cmds.push(b.cmd);
            for p in b.pools {
                unsafe { self.gpu.device.reset_descriptor_pool(p, vk::DescriptorPoolResetFlags::empty()).ok() };
                self.free_pools.push(p);
            }
            self.ring.tail = b.ring_end;
        }
        self.pending.retain(|p| p.2 > done);
        let d = &self.gpu.device;
        self.replaced.retain(|&(v, p)| {
            if v <= done {
                unsafe { d.destroy_pipeline(p, None) };
            }
            v > done
        });
        if hazards::on() {
            self.hazard_check(done);
        }
        if let Some(t) = self.overlay_timer.as_mut() {
            t.collect(&self.gpu.device, done); // overlay hook
        }
        if let Some(t) = self.pass_timer.as_mut() {
            t.collect(&self.gpu.device, done);
        }
    }

    /// Room for `need` bytes in the upload ring: waits for old batches, or
    /// (true) submits the current one when it alone fills the ring.
    fn ensure_ring(&mut self, need: u64) -> Result<bool> {
        loop {
            if self.ring.fits(need) {
                return Ok(false);
            }
            if let Some(v) = self.in_flight.front().map(|b| b.value) {
                self.wait_value(v)?;
                self.reclaim();
            } else if self.recording {
                self.submit(true)?;
                return Ok(true);
            } else {
                return Err(anyhow!("{need} bytes don't fit the upload ring"));
            }
        }
    }

    fn new_pool(&mut self) -> Result<vk::DescriptorPool> {
        if let Some(p) = self.free_pools.pop() {
            return Ok(p);
        }
        let sizes = [
            vk::DescriptorPoolSize { ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER, descriptor_count: POOL_SETS * TEX_BINDINGS },
            vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_BUFFER, descriptor_count: POOL_SETS * 2 },
            vk::DescriptorPoolSize { ty: vk::DescriptorType::SAMPLED_IMAGE, descriptor_count: POOL_SETS * 2 },
            vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_IMAGE, descriptor_count: POOL_SETS },
            vk::DescriptorPoolSize { ty: vk::DescriptorType::UNIFORM_BUFFER, descriptor_count: POOL_SETS },
        ];
        Ok(unsafe { self.gpu.device.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(POOL_SETS).pool_sizes(&sizes), None)? })
    }

    /// A descriptor set from the current batch's pools.
    fn alloc_set(&mut self, layout: vk::DescriptorSetLayout) -> Result<vk::DescriptorSet> {
        let layouts = [layout];
        if let Some(&p) = self.batch_pools.last() {
            if let Ok(s) = unsafe { self.gpu.device.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(p).set_layouts(&layouts)) } {
                return Ok(s[0]);
            }
        }
        let p = self.new_pool()?;
        self.batch_pools.push(p);
        Ok(unsafe { self.gpu.device.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(p).set_layouts(&layouts))? }[0])
    }

    /// A texture set from the pools kept across batches.
    fn alloc_set1(&mut self) -> Result<vk::DescriptorSet> {
        let layouts = [self.set1_layout];
        if let Some(&p) = self.set1_pools.last() {
            if let Ok(s) = unsafe { self.gpu.device.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(p).set_layouts(&layouts)) } {
                return Ok(s[0]);
            }
        }
        let p = self.new_pool()?;
        self.set1_pools.push(p);
        Ok(unsafe { self.gpu.device.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(p).set_layouts(&layouts))? }[0])
    }

    /// Forgets every cached texture set: their pools go with the batch
    /// being recorded, reset once the GPU has finished it (and every batch
    /// before it, which may use them too).
    pub(super) fn retire_set1_cache(&mut self) {
        self.batch_pools.extend(self.set1_pools.drain(..));
        self.set1_cache.clear();
        self.last_set1 = None;
    }

    fn begin(&mut self) -> Result<()> {
        if self.recording {
            return Ok(());
        }
        self.reclaim();
        self.cmd = match self.free_cmds.pop() {
            Some(c) => c,
            None => unsafe {
                self.gpu
                    .device
                    .allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(self.cmd_pool).command_buffer_count(1))?[0]
            },
        };
        unsafe {
            self.gpu.device.reset_command_buffer(self.cmd, vk::CommandBufferResetFlags::empty())?;
            self.gpu
                .device
                .begin_command_buffer(self.cmd, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))?;
        }
        if let Some(t) = self.overlay_timer.as_mut() {
            t.begin(&self.gpu.device, self.cmd, self.submitted + 1); // overlay hook
        }
        if let Some(t) = self.pass_timer.as_mut() {
            t.begin(&self.gpu.device, self.cmd, self.submitted + 1);
        }
        self.recording = true;
        self.dirty = true;
        self.last_draw_state = None;
        if !self.dummies_ready {
            self.dummies_ready = true;
            for (img, _, _) in self.dummy {
                let layers = if img == self.dummy[2].0 { 6 } else { 1 };
                self.to_general(img, vk::ImageAspectFlags::COLOR, layers);
                let range = vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(layers);
                unsafe {
                    self.gpu.device.cmd_clear_color_image(self.cmd, img, vk::ImageLayout::GENERAL, &vk::ClearColorValue { float32: [0.0; 4] }, &[range])
                };
            }
            self.barrier();
        }
        Ok(())
    }

    /// Everything before against everything after (coarse but simple).
    fn barrier(&mut self) {
        self.dirty = false;
        let mb = [vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::MEMORY_WRITE)
            .dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE)];
        unsafe {
            self.gpu.device.cmd_pipeline_barrier(
                self.cmd,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::DependencyFlags::empty(),
                &mb,
                &[],
                &[],
            )
        };
    }

    /// Records a write of guest physical memory after all work so far (a
    /// D3D fence), made visible to the host and to later commands.
    ///
    /// Deferred to the end of the batch (`flush_fences`, before the submit):
    /// a fence that lands later than the work before it is still a correct
    /// fence (the CPU only ever learns of completion late), and writing each
    /// at once cost a render pass break and two full barriers, ~600 times a
    /// race frame. The CPU can't see any of them before the submit anyway.
    fn record_memory_write(&mut self, physical: u32, bytes: &[u8]) -> Result<()> {
        self.begin()?;
        let offset = physical & 0x1FFF_FFFC;
        // Marked written for the page watch at `flush_fences`, once per run
        // of words (three locked operations a mark, ~600 fences a frame).
        // Per dword: a newer value for the same word replaces the older one
        // (writes in one barrier-free group have no order among themselves).
        for (i, w) in bytes.chunks(4).enumerate() {
            let mut v = [0u8; 4];
            v[..w.len()].copy_from_slice(w);
            self.fence_words.insert(offset + 4 * i as u32, v);
        }
        self.stats.fences += 1;
        self.frame_stats.fences += 1;
        Ok(())
    }

    /// Records the batch's deferred fence writes (outside any pass), after
    /// everything recorded so far.
    fn flush_fences(&mut self) {
        if self.fence_words.is_empty() {
            return;
        }
        self.end_pass();
        if self.dirty {
            self.barrier();
        }
        // Runs of consecutive words, one update each.
        let mut words: Vec<(u32, [u8; 4])> = self.fence_words.drain().collect();
        words.sort_unstable_by_key(|w| w.0);
        let mut run: Vec<u8> = Vec::new();
        let mut i = 0;
        while i < words.len() {
            let start = words[i].0;
            run.clear();
            while i < words.len() && words[i].0 == start + run.len() as u32 && run.len() < 65536 {
                run.extend_from_slice(&words[i].1);
                i += 1;
            }
            unsafe { self.gpu.device.cmd_update_buffer(self.cmd, self.physical, start as u64, &run) };
            watch::mark_written(start, start + run.len() as u32);
        }
        let mb = [vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::HOST_READ | vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE)];
        unsafe {
            self.gpu.device.cmd_pipeline_barrier(
                self.cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::HOST | vk::PipelineStageFlags::ALL_COMMANDS,
                vk::DependencyFlags::empty(),
                &mb,
                &[],
                &[],
            )
        };
    }

    fn to_general(&mut self, image: vk::Image, aspect: vk::ImageAspectFlags, layers: u32) {
        self.dirty = true;
        let b = [vk::ImageMemoryBarrier::default()
            .image(image)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::GENERAL)
            .src_access_mask(vk::AccessFlags::empty())
            .dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .subresource_range(vk::ImageSubresourceRange::default().aspect_mask(aspect).level_count(1).layer_count(layers))];
        unsafe {
            self.gpu.device.cmd_pipeline_barrier(
                self.cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &b,
            )
        };
    }

    /// `ITC_GPU_PASSES`: the GPU does `label`'s work from here on.
    fn mark(&mut self, label: passes::Label) {
        if let Some(t) = self.pass_timer.as_mut() {
            t.mark(&self.gpu.device, self.cmd, label);
        }
    }

    fn end_pass(&mut self) {
        if self.pass.take().is_some() {
            unsafe { self.gpu.device.cmd_end_rendering(self.cmd) };
            self.dirty = true;
            self.barrier();
        }
    }

    /// Submits the current batch; with `wait` (or CPU resolves to finish)
    /// waits until the GPU has done everything submitted.
    fn submit(&mut self, wait: bool) -> Result<()> {
        if !self.recording {
            if wait {
                self.wait_value(self.submitted)?;
                self.reclaim();
            }
            return Ok(());
        }
        self.end_pass();
        self.flush_fences();
        let t0 = std::time::Instant::now();
        let value = self.submitted + 1;
        if let Some(t) = self.overlay_timer.as_mut() {
            t.end(&self.gpu.device, self.cmd, value); // overlay hook
        }
        if let Some(t) = self.pass_timer.as_mut() {
            t.end(&self.gpu.device, self.cmd);
        }
        unsafe {
            let d = &self.gpu.device;
            d.end_command_buffer(self.cmd)?;
            let cmds = [self.cmd];
            let sems = [self.timeline];
            let values = [value];
            let mut timeline_info = vk::TimelineSemaphoreSubmitInfo::default().signal_semaphore_values(&values);
            let info = vk::SubmitInfo::default().command_buffers(&cmds).signal_semaphores(&sems).push_next(&mut timeline_info);
            d.queue_submit(self.gpu.queue, &[info], vk::Fence::null())?;
        }
        self.submitted = value;
        self.in_flight.push_back(Batch { value, cmd: self.cmd, pools: std::mem::take(&mut self.batch_pools), ring_end: self.ring.head });
        self.recording = false;
        if !set1_keep() {
            self.retire_set1_cache();
        }
        for b in &mut self.last_blocks {
            b.1 = None;
        }
        self.stats.submits += 1;
        self.frame_stats.submits += 1;
        let us = t0.elapsed().as_micros() as u64;
        self.stats.us_submit += us;
        self.frame_stats.us_submit += us;
        if wait || !self.readbacks.is_empty() {
            self.wait_value(value)?;
        }
        self.reclaim();
        for rb in std::mem::take(&mut self.readbacks) {
            let bpp = format_bytes(rb.format) as usize;
            let base = unsafe { self.readback.ptr.add(rb.offset as usize) };
            let q = rb.scale;
            let (x0, y0, _, _) = rb.resolve.rect;
            let (hx0, hx1) = q.cols(x0, x0 + rb.width as i32);
            let row = (hx1 - hx0) as i64;
            let data = unsafe { std::slice::from_raw_parts(base, row as usize * q.h(rb.height) as usize * bpp) };
            let (w, h) = (rb.width as i64, rb.height as i64);
            resolve::write_rect(&rb.resolve, |x, y| {
                let (sx, sy) = (x as i64 - x0 as i64, y as i64 - y0 as i64);
                if sx < 0 || sy < 0 || sx >= w || sy >= h {
                    return [0.0; 4];
                }
                let i = (sy * q.y as i64 * row + (q.col(x as i32) - hx0) as i64) as usize * bpp;
                decode_texel(rb.format, &data[i..i + bpp])
            });
        }
        self.readback.head = 0;
        Ok(())
    }

    fn rt_size(key: &RtKey) -> (u32, u32) {
        let samples_x = if key.msaa >= 2 { 2 } else { 1 };
        let samples_y = if key.msaa >= 1 { 2 } else { 1 };
        let wide = !key.is_depth() && regs::color_format::is_64bpp(key.format & 0xFF);
        let tiles_per_row = ((key.pitch * samples_x).div_ceil(80) * if wide { 2 } else { 1 }).max(1);
        let mut rows = (2048u32.saturating_sub(key.base) / tiles_per_row) * (16 / samples_y);
        if crate::d3d::mirror() {
            // Surfaces are independent images, not EDRAM: as tall as the
            // tallest surface the game made here (when it made one) and at
            // least the screen's height, so a pass D3D would tile fits whole.
            if let Some(h) = crate::d3d::surface_rows(key.pitch, key.msaa, key.base).filter(|_| surface_sizes_on()) {
                rows = h;
            }
            rows = rows.max(crate::d3d::SCREEN_ROWS);
        }
        (key.pitch.clamp(1, 8192), rows.clamp(16, 4096))
    }

    /// The scale a new target `key` is drawn at: the frame's, or lower for
    /// targets a setting draws at a lower resolution (`ITC_TARGET_RES`).
    fn target_scale(&self, key: &RtKey) -> Scale {
        let cap = match target_res_env().iter().find(|(k, _)| k == key) {
            Some(&(_, r)) => r,
            None if SHADOW_TARGETS.contains(key) => self.detail.0,
            None if REFLECTION_TARGETS.contains(key) => self.detail.1,
            None => u32::MAX,
        };
        if cap < self.scale.y { Scale::new(cap.max(1), self.scale.x32 / self.scale.y) } else { self.scale }
    }

    /// At a frame's end: targets shorter than a surface the game has since
    /// made at their placement are dropped (made again, taller, at their next
    /// use). Waits for the GPU once; contents aren't carried over (the game
    /// made the surface to draw into it). The game makes its surfaces while
    /// loading, so until then a pass into the new rows is at most one frame
    /// clipped to the old height.
    fn grow_targets(&mut self) -> Result<()> {
        let short: Vec<RtKey> = self.rts.iter().filter(|(k, rt)| rt.height < Self::rt_size(k).1).map(|(k, _)| *k).collect();
        self.drop_targets(&short, "made taller for new surfaces")
    }

    /// At a frame's end, after Shadows or Reflections changed: their targets
    /// at another scale than the setting's are dropped (made again at the
    /// new one at their next use; the game draws them every frame).
    fn rescale_targets(&mut self) -> Result<()> {
        let keys: Vec<RtKey> = self.rts.iter().filter(|(k, rt)| rt.scale != self.target_scale(k)).map(|(k, _)| *k).collect();
        self.drop_targets(&keys, "dropped for the Shadows/Reflections setting")
    }

    /// Drops the targets `keys` after one GPU wait (made again at their next
    /// use; contents aren't kept).
    fn drop_targets(&mut self, keys: &[RtKey], why: &str) -> Result<()> {
        let short = keys;
        if short.is_empty() {
            return Ok(());
        }
        let t0 = std::time::Instant::now();
        self.begin()?;
        self.end_pass();
        self.flush_tracked_pass();
        let old: Vec<RenderTarget> = short.iter().filter_map(|k| self.rts.remove(k)).collect();
        self.last_draw_state = None;
        self.submit(true)?;
        unsafe {
            let d = &self.gpu.device;
            for rt in &old {
                for v in [rt.view, rt.srgb_view, rt.depth_view, rt.stencil_view] {
                    if v != vk::ImageView::null() {
                        d.destroy_image_view(v, None);
                    }
                }
                d.destroy_image(rt.image, None);
                d.free_memory(rt.memory, None);
            }
        }
        tracing::info!("[vk] {} render targets {why} ({short:X?}) in {:.1} ms", old.len(), t0.elapsed().as_secs_f64() * 1000.0);
        Ok(())
    }

    /// Settings > MSAA changed: every target with an EDRAM MSAA mode gets a new
    /// image with the new host sample count, and its contents move over as
    /// raw EDRAM words (the transfer path: going to 1x keeps guest sample 0,
    /// going up replicates the one sample), so EDRAM keeps what the game left
    /// in it. Pipelines are keyed by sample count and stay cached. Runs at a
    /// frame boundary; waits once for the GPU before freeing the old images.
    fn switch_msaa(&mut self, on: bool) -> Result<()> {
        let t0 = std::time::Instant::now();
        self.begin()?;
        self.end_pass();
        self.flush_tracked_pass();
        let mut keys: Vec<RtKey> = self.rts.keys().filter(|k| k.msaa > 0).copied().collect();
        keys.sort_by_key(|k| (k.base, k.pitch, k.format, k.msaa));
        self.msaa = on;
        let mut old = Vec::new();
        let mut moved = 0;
        for key in keys {
            let o = self.rts.remove(&key).unwrap();
            self.render_target(key)?;
            if o.edram.rows > 0 && self.transfer.is_some() && self.scale.is_one() {
                let (lo, hi) = edram::tile_range(&key, o.edram.rows);
                let to = self.rts[&key].side();
                if self.edram_transfer_sides(key, o.side(), key, to, lo, hi)? {
                    moved += 1;
                }
            }
            if let Some(n) = self.rts.get_mut(&key) {
                n.edram = o.edram;
            }
            old.push(o);
        }
        // The old images may still be in use by batches in flight.
        self.submit(true)?;
        unsafe {
            let d = &self.gpu.device;
            for rt in &old {
                for v in [rt.view, rt.srgb_view, rt.depth_view, rt.stencil_view] {
                    if v != vk::ImageView::null() {
                        d.destroy_image_view(v, None);
                    }
                }
                d.destroy_image(rt.image, None);
                d.free_memory(rt.memory, None);
            }
        }
        tracing::info!(
            "[vk] MSAA {} at frame {}: {} targets recreated ({moved} with contents moved) in {:.1} ms",
            if on { "on (the game's 2X/4X)" } else { "off (1x)" },
            self.frame,
            old.len(),
            t0.elapsed().as_secs_f64() * 1000.0
        );
        Ok(())
    }

    /// Settings > Resolution changed: every render target gets a new image
    /// at the new scale, created on its next use. Contents aren't carried
    /// over (one frame may show it). Runs at a frame boundary; waits once
    /// for the GPU before freeing the old images.
    fn switch_scale(&mut self, scale: Scale) -> Result<()> {
        let t0 = std::time::Instant::now();
        self.begin()?;
        self.end_pass();
        self.flush_tracked_pass();
        let old: Vec<RenderTarget> = self.rts.drain().map(|(_, rt)| rt).collect();
        let from = self.scale;
        self.scale = scale;
        self.last_draw_state = None;
        // The old images may still be in use by batches in flight.
        self.submit(true)?;
        self.drop_scaled();
        self.drop_free_present_slots();
        unsafe {
            let d = &self.gpu.device;
            for rt in &old {
                for v in [rt.view, rt.srgb_view, rt.depth_view, rt.stencil_view] {
                    if v != vk::ImageView::null() {
                        d.destroy_image_view(v, None);
                    }
                }
                d.destroy_image(rt.image, None);
                d.free_memory(rt.memory, None);
            }
        }
        tracing::info!(
            "[vk] scale {from} -> {scale} at frame {}: {} targets dropped in {:.1} ms",
            self.frame,
            old.len(),
            t0.elapsed().as_secs_f64() * 1000.0
        );
        Ok(())
    }

    fn render_target(&mut self, key: RtKey) -> Result<&RenderTarget> {
        if !self.rts.contains_key(&key) {
            let t0 = std::time::Instant::now();
            let (w, h) = Self::rt_size(&key);
            let scale = self.target_scale(&key);
            let max = self.gpu.limits.max_image_dimension2_d;
            if scale.w(w) > max || scale.h(h) > max {
                return Err(anyhow!("render target {key:X?} at {scale} ({}x{}) is over the device's {max}", scale.w(w), scale.h(h)));
            }
            let (format, usage, aspect) = if key.is_depth() {
                (
                    if key.format & 1 == 0 { self.gpu.d24s8 } else { vk::Format::D32_SFLOAT_S8_UINT },
                    vk::ImageUsageFlags::DEPTH_STENCIL_ATTACHMENT,
                    vk::ImageAspectFlags::DEPTH | vk::ImageAspectFlags::STENCIL,
                )
            } else {
                (color_vk_format(key.format), vk::ImageUsageFlags::COLOR_ATTACHMENT, vk::ImageAspectFlags::COLOR)
            };
            let usage = usage | vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED;
            let mutable = format == vk::Format::R8G8B8A8_UNORM;
            let flags = if mutable { vk::ImageCreateFlags::MUTABLE_FORMAT } else { vk::ImageCreateFlags::empty() };
            let samples = if self.msaa { 1 << key.msaa.min(2) } else { 1 };
            let (image, memory, view) = self.gpu.image_aspect(format, scale.w(w), scale.h(h), samples, usage, aspect, flags)?;
            let sub_view = |format: vk::Format, aspect: vk::ImageAspectFlags| unsafe {
                self.gpu.device.create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(image)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(format)
                        .subresource_range(vk::ImageSubresourceRange::default().aspect_mask(aspect).level_count(1).layer_count(1)),
                    None,
                )
            };
            let srgb_view = if mutable { sub_view(vk::Format::R8G8B8A8_SRGB, vk::ImageAspectFlags::COLOR)? } else { vk::ImageView::null() };
            let (depth_view, stencil_view) = if key.is_depth() {
                (sub_view(format, vk::ImageAspectFlags::DEPTH)?, sub_view(format, vk::ImageAspectFlags::STENCIL)?)
            } else {
                (vk::ImageView::null(), vk::ImageView::null())
            };
            self.begin()?;
            self.end_pass();
            self.to_general(image, aspect, 1);
            let range = vk::ImageSubresourceRange::default().aspect_mask(aspect).level_count(1).layer_count(1);
            unsafe {
                if key.is_depth() {
                    self.gpu.device.cmd_clear_depth_stencil_image(
                        self.cmd,
                        image,
                        vk::ImageLayout::GENERAL,
                        &vk::ClearDepthStencilValue { depth: 0.0, stencil: 0 },
                        &[range],
                    );
                } else {
                    self.gpu.device.cmd_clear_color_image(self.cmd, image, vk::ImageLayout::GENERAL, &vk::ClearColorValue { float32: [0.0; 4] }, &[range]);
                }
            }
            self.barrier();
            tracing::info!(
                "[vk] render target {key:X?}: {format:?} {w}x{h}, {samples} sample(s){}, {:.2} ms",
                if !scale.is_one() { format!(", at {scale}") } else { String::new() },
                t0.elapsed().as_secs_f64() * 1e3
            );
            self.rts.insert(
                key,
                RenderTarget {
                    image,
                    memory,
                    view,
                    format,
                    width: w,
                    height: h,
                    srgb_view,
                    depth_view,
                    stencil_view,
                    samples,
                    scale,
                    edram: Default::default(),
                },
            );
        }
        Ok(&self.rts[&key])
    }

    fn shader_module(&mut self, id: ShaderId, pixel: bool, spirv: &[u32]) -> Result<vk::ShaderModule> {
        if let Some(m) = self.modules.get(&(id, pixel)) {
            return Ok(*m);
        }
        let m = self.gpu.shader_module(spirv)?;
        self.modules.insert((id, pixel), m);
        if let ShaderId::Xenos(hash, opts) = id
            && self.pack.is_some()
        {
            let stage = if pixel { xenos::Stage::Pixel } else { xenos::Stage::Vertex };
            let had = self.pack_keys.contains(&ShaderKey { hash, stage, opts });
            self.pack_used[pixel as usize][had as usize] += 1;
            if !had {
                tracing::debug!("[cache] {stage:?} shader {hash:016x} {opts:?} not in the shader pack");
            }
        }
        Ok(m)
    }

    fn pipeline(&mut self, key: PipelineKey, vs: vk::ShaderModule, ps: vk::ShaderModule, layout: Option<&xenos::generic::FetchLayout>) -> Result<vk::Pipeline> {
        if let Some(p) = self.pipelines.get(&key) {
            return Ok(*p);
        }
        // Rebuilt at startup from an earlier run's record (`prebuild`)?
        if let Some(p) = self.prebuild.as_ref().and_then(|b| b.take(&key)) {
            self.pipelines.insert(key, p);
            return Ok(p);
        }
        let t = std::time::Instant::now();
        let p = match &self.libraries {
            Some(l) => {
                // A vertex shader without its part yet: drawn with its generic
                // one (if the pack built it) while the optimised link that
                // replaces this pipeline compiles it.
                let rect = key.topology == Topology::RectList;
                let generic = match (key.vs, layout, self.generic_fetch) {
                    (ShaderId::Xenos(_, opts), Some(fl), Some(_)) if !l.has_pre_raster(key.vs, rect) => l.generic(fl.key, opts, rect).map(|g| (g, fl)),
                    _ => None,
                };
                let p = match generic {
                    Some((g, fl)) => {
                        let p = l.link_generic(&key, g, ps)?;
                        self.generic.insert(key, Arc::new(fl.push_constants()));
                        self.stats.generic += 1;
                        p
                    }
                    None => l.link(&key, vs, ps, false)?,
                };
                if let Some(o) = &self.optimizer
                    && !(generic.is_some() && self.generic_fetch == Some(true))
                {
                    o.request(key, vs, ps);
                }
                p
            }
            None => unsafe { create_graphics_pipeline(&self.gpu.device, self.layout, self.gs, self.gpu.pipeline_cache, &key, vs, ps)? },
        };
        let parts = self.libraries.as_ref().map_or(String::new(), |l| format!(" (parts so far {:?})", l.counts()));
        let generic = if self.generic.contains_key(&key) { ", generic vertex part" } else { "" };
        tracing::debug!("[vk] pipeline {:?}/{:?} ({:?}{generic}): {:.2} ms{parts}", key.vs, key.ps, key.topology, t.elapsed().as_secs_f64() * 1000.0);
        self.stats.pipelines += 1;
        self.frame_stats.pipelines += 1;
        self.pipelines.insert(key, p);
        self.pipeline_cache_dirty = true;
        if let Some(f) = self.pipeline_file.as_mut() {
            f.record(&key);
        }
        Ok(p)
    }

    /// Saves the Vulkan pipeline cache when it has new pipelines: at most
    /// every 10 s on a thread of its own, or now (at exit).
    fn save_pipeline_cache(&mut self, now: bool) {
        let finished = self.prebuild.as_ref().is_some_and(|b| b.finished.swap(false, std::sync::atomic::Ordering::AcqRel));
        self.pipeline_cache_dirty |= finished;
        let busy = self.pipeline_cache_saving.as_ref().is_some_and(|t| !t.is_finished());
        if !self.pipeline_cache_dirty || (!now && (busy || self.pipeline_cache_saved.elapsed().as_secs() < 10)) {
            return;
        }
        if let Some(t) = self.pipeline_cache_saving.take() {
            let _ = t.join();
        }
        let Some(dir) = self.cache_dir.clone() else { return };
        let (device, cache) = (self.gpu.device.clone(), self.gpu.pipeline_cache);
        if now {
            prebuild::save_pipeline_cache(&device, cache, &dir);
        } else {
            self.pipeline_cache_saving = std::thread::Builder::new().name("itc-cache-save".into()).spawn(move || prebuild::save_pipeline_cache(&device, cache, &dir)).ok();
        }
        self.pipeline_cache_dirty = false;
        self.pipeline_cache_saved = std::time::Instant::now();
    }

    fn begin_pass(&mut self, key: PassKey) -> Result<()> {
        if self.pass == Some(key) {
            return Ok(());
        }
        self.end_pass();
        let mut colors = Vec::new();
        let (mut w, mut h) = (u32::MAX, u32::MAX);
        for (i, c) in key.colors.iter().enumerate() {
            let mut a = vk::RenderingAttachmentInfo::default()
                .image_layout(vk::ImageLayout::GENERAL)
                .load_op(vk::AttachmentLoadOp::LOAD)
                .store_op(vk::AttachmentStoreOp::STORE);
            if let Some(k) = c {
                let rt = &self.rts[k];
                a = a.image_view(if key.gamma[i] && rt.srgb_view != vk::ImageView::null() { rt.srgb_view } else { rt.view });
                (w, h) = (w.min(rt.scale.w(rt.width)), h.min(rt.scale.h(rt.height)));
            }
            colors.push(a);
        }
        let mut depth = vk::RenderingAttachmentInfo::default();
        if let Some(k) = key.depth {
            let rt = &self.rts[&k];
            depth = depth
                .image_view(rt.view)
                .image_layout(vk::ImageLayout::GENERAL)
                .load_op(vk::AttachmentLoadOp::LOAD)
                .store_op(vk::AttachmentStoreOp::STORE);
            (w, h) = (w.min(rt.scale.w(rt.width)), h.min(rt.scale.h(rt.height)));
        }
        let mut info = vk::RenderingInfo::default()
            .render_area(vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: w, height: h } })
            .layer_count(1)
            .color_attachments(&colors);
        if key.depth.is_some() {
            info = info.depth_attachment(&depth).stencil_attachment(&depth);
        }
        if self.pass_timer.is_some() {
            let (color, k) = match (key.colors.iter().flatten().next(), key.depth) {
                (Some(c), _) => (true, *c),
                (None, Some(d)) => (false, d),
                (None, None) => (false, RtKey { base: 0, pitch: 0, format: 0, msaa: 0 }),
            };
            self.mark(passes::Label::Pass { color, pitch: k.pitch, format: k.format, msaa: k.msaa });
        }
        unsafe { self.gpu.device.cmd_begin_rendering(self.cmd, &info) };
        self.pass = Some(key);
        self.dirty = true;
        Ok(())
    }

    fn sampler(&mut self, t: &TextureFetch) -> Result<vk::Sampler> {
        let key = SamplerKey {
            clamp: t.clamp,
            mag: t.mag_filter,
            min: t.min_filter,
            mip: t.mip_filter,
            aniso: t.aniso,
            border: t.border_color,
            lod_bias: t.lod_bias,
            mip_min: t.mip_min,
            mip_max: t.mip_max,
        };
        if let Some(s) = self.samplers.get(&key) {
            return Ok(*s);
        }
        let filter = |f: u32| {
            if f == 1 { vk::Filter::LINEAR } else { vk::Filter::NEAREST }
        };
        // Mip filter 2 is "base map": level mip_min only.
        let min_lod = key.mip_min as f32;
        let max_lod = if key.mip == 2 { min_lod + 0.25 } else { (key.mip_max as f32).max(min_lod) };
        let mut info = vk::SamplerCreateInfo::default()
            .mag_filter(filter(key.mag))
            .min_filter(filter(key.min))
            .mipmap_mode(if key.mip == 1 { vk::SamplerMipmapMode::LINEAR } else { vk::SamplerMipmapMode::NEAREST })
            .address_mode_u(address_mode(key.clamp[0]))
            .address_mode_v(address_mode(key.clamp[1]))
            .address_mode_w(address_mode(key.clamp[2]))
            .mip_lod_bias((key.lod_bias as f32 / 32.0).clamp(-15.0, 15.0))
            .min_lod(min_lod)
            .max_lod(max_lod)
            .border_color(match key.border {
                0 => vk::BorderColor::FLOAT_TRANSPARENT_BLACK,
                1 => vk::BorderColor::FLOAT_OPAQUE_WHITE,
                _ => vk::BorderColor::FLOAT_OPAQUE_BLACK,
            });
        if key.aniso > 1 {
            info = info.anisotropy_enable(true).max_anisotropy((1u32 << (key.aniso - 1)) as f32);
        }
        let s = unsafe { self.gpu.device.create_sampler(&info, None)? };
        self.samplers.insert(key, s);
        Ok(s)
    }

    /// Waits for resolves still on the GPU (or still to be converted on the
    /// CPU) that write [a, b): the CPU is about to read that memory.
    fn wait_resolves(&mut self, a: u32, b: u32, why: lazy::Reader) -> Result<()> {
        self.materialize(a, b, why)?;
        let value = self.pending.iter().filter(|&&(s, e, _)| s < b && a < e).map(|p| p.2).max();
        if value.is_none() && !self.readback_overlaps(a, b) {
            return Ok(());
        }
        self.frame_stats.texture_waits += 1;
        let value = value.unwrap_or(0);
        if value > self.submitted || self.readback_overlaps(a, b) {
            self.submit(false)?;
        }
        self.wait_value(value)?;
        self.reclaim();
        Ok(())
    }

    fn readback_overlaps(&self, a: u32, b: u32) -> bool {
        self.readbacks.iter().any(|r| {
            let s = r.resolve.dest_base & 0x1FFF_FFFF;
            let bpp = resolve::dest_bpp(r.resolve.dest.format).unwrap_or(4);
            let e = s + r.resolve.dest_pitch.max(1) * r.resolve.dest_height.max(1) * bpp;
            s < b && a < e
        })
    }

    /// The image view for texture slot `slot`, sampled by the shader as
    /// `dim` (1 = 1D/2D, 2 = 3D, 3 = cube): mips, cube faces and volumes,
    /// loaded on the CPU, or on the GPU from the shadow when this frame's
    /// resolves wrote it.
    /// What decides `texture`'s result besides the fetch constant and
    /// resolves (`tex_memo_resolved`): the frame (textures are checked once
    /// a frame; other GPU writes are seen at the next), CPU writes to watched
    /// pages (scaled surfaces see them at once), and textures, views or
    /// scaled surfaces dropped.
    fn tex_stamp(&self) -> [u64; 3] {
        [self.frame, watch::FAULTS.load(Ordering::Relaxed), self.tex_epoch]
    }

    /// A resolve wrote [start, end): textures loaded from there are stale.
    fn tex_memo_resolved(&mut self, start: u32, end: u32) {
        if !self.tex_memo.is_empty() {
            self.tex_memo.retain(|_, m| !m.ranges.1.iter().any(|&(a, b)| start < b && a < end));
        }
    }

    /// The view and sampler for texture fetch `slot` sampled with `dim`
    /// (`texture_lookup`), memoised within a frame by the fetch constant.
    fn texture(&mut self, regs: &[u32], slot: u32, dim: u32) -> Result<Option<(vk::ImageView, vk::Sampler)>> {
        if !tex_memo_on() || gaps_on() || hazards::on() {
            return self.texture_lookup(regs, slot, dim);
        }
        let base = (regs::SHADER_CONSTANT_FETCH_00_0 + slot * 6) as usize;
        let mut k = [0u32; 7];
        k[..6].copy_from_slice(&regs[base..base + 6]);
        k[6] = dim;
        let stamp = self.tex_stamp();
        if stamp != self.tex_memo_stamp {
            self.tex_memo.clear();
            self.tex_memo_stamp = stamp;
        } else if let Some(m) = self.tex_memo.get(&k) {
            let (view, scaled) = (m.view, m.scaled);
            self.frame_stats.tex_memo_hits += 1;
            if let Some((w, h)) = scaled {
                self.scaled_slots |= 1 << slot;
                self.scaled_width = self.scaled_width.max(w);
                self.scaled_height = self.scaled_height.max(h);
            }
            return Ok(Some(view));
        }
        let (slots, resolves) = (self.scaled_slots, self.resolve_gen);
        self.scaled_slots &= !(1 << slot);
        let r = self.texture_lookup(regs, slot, dim)?;
        let scaled = self.scaled_slots & (1 << slot) != 0;
        self.scaled_slots |= slots;
        // Only a result nothing changed under (a lookup may wait for
        // resolves or retire surfaces).
        if let Some(view) = r
            && self.tex_stamp() == stamp
            && self.resolve_gen == resolves
            && let Some(ranges) = self.layouts.get(&<[u32; 6]>::try_from(&k[..6]).unwrap()).cloned()
        {
            let scaled = scaled.then(|| {
                let t = TextureFetch::decode(&k[..6]);
                (t.width, t.height)
            });
            self.tex_memo.insert(k, TexMemo { view, scaled, ranges });
        }
        Ok(r)
    }

    fn texture_lookup(&mut self, regs: &[u32], slot: u32, dim: u32) -> Result<Option<(vk::ImageView, vk::Sampler)>> {
        self.frame_stats.tex_lookups += 1;
        let base = (regs::SHADER_CONSTANT_FETCH_00_0 + slot * 6) as usize;
        let words: [u32; 6] = regs[base..base + 6].try_into().unwrap();
        let t = TextureFetch::decode(&words);
        tex_trace(self.frame, t.base);
        if t.kind != 2 {
            return Ok(None);
        }
        let fetch_dim = t.dimension.max(1);
        if fetch_dim != dim {
            if gaps_on() {
                self.gap("texture dimension differs from the shader's (not bound)", || format!("slot {slot}: fetch dimension {} sampled as {dim}, format {}, {}x{}", t.dimension, t.format, t.width, t.height));
            }
            self.log_once(format!("texture slot {slot}: fetch dimension {} sampled as {dim}", t.dimension));
            return Ok(None);
        }
        // The layout and its ranges depend on the fetch constant alone.
        let memo = match self.layouts.get(&words) {
            Some(m) => Arc::clone(m),
            None => match texture::layout(&t) {
                Ok(l) => {
                    if self.layouts.len() > 4096 {
                        self.layouts.clear();
                    }
                    let ranges = l.ranges();
                    let m = Arc::new((l, ranges));
                    self.layouts.insert(words, Arc::clone(&m));
                    m
                }
                Err(e) => {
                    self.log_once(format!("texture not loaded (slot {slot}, format {}, dimension {}): {e}", t.format, t.dimension));
                    return Ok(None);
                }
            },
        };
        let layout = &memo.0;
        let signed = t.signed() && layout.info.host.signed().is_some();
        if gaps_on() {
            let exp_adjust = (((words[3] >> 13) & 0x3F) as i32) << 26 >> 26;
            if exp_adjust != 0 {
                self.gap("texture exponent adjust (ignored)", || format!("slot {slot}, format {}, exp adjust {exp_adjust}, base {:08x}", t.format, t.base));
            }
            if matches!(t.format, texture::fmt::K_16 | texture::fmt::K_16_16 | texture::fmt::K_16_16_16_16) {
                self.gap("16-bit fixed texture", || format!("slot {slot}, format {}, signs {:02x}, exp adjust {exp_adjust}, base {:08x} {}x{}", t.format, t.signs, t.base, t.width, t.height));
            }
        }
        if gaps_on() && t.dimension == 0 {
            self.gap("1D texture (drawn as 2D)", || format!("slot {slot}, format {}, width {}", t.format, t.width));
        }
        if (0..4).any(|c| (t.signs >> (2 * c)) & 3 == 1) && !signed {
            if gaps_on() {
                self.gap("mixed signed components (sampled unsigned)", || format!("format {}, signs {:02x}", t.format, t.signs));
            }
            self.log_once(format!("texture format {} with signed components {:02x} sampled unsigned", t.format, t.signs));
        }
        let key = TexKey {
            base: t.base,
            mip_address: t.mip_address,
            format: t.format,
            width: t.width,
            height: t.height,
            depth: t.depth,
            dimension: t.dimension,
            pitch: t.pitch,
            tiled: t.tiled,
            endian: t.endian,
            packed: t.packed_mips,
            levels: layout.level_count(),
            signed,
            scale: Scale::ONE,
        };
        if !self.scale.is_one()
            && let Some(skey) = self.scaled_texture(&t, layout, key, signed)?
        {
            self.scaled_slots |= 1 << slot;
            self.scaled_width = self.scaled_width.max(t.width);
            self.scaled_height = self.scaled_height.max(t.height);
            return self.texture_view(skey, &t);
        }
        let ranges: &[(u32, u32)] = &memo.1;
        let frame = self.frame;
        if hazards::on() {
            for &(a, b) in ranges {
                self.hazard_range(a, b - a, hazards::Kind::Texture);
            }
        }
        let overlaps = |s: u32, e: u32| ranges.iter().any(|&(a, b)| s < b && a < e);
        let watching = watch::enabled();
        let needs_check = match self.textures.get_mut(&key) {
            None => true,
            Some(tex) => {
                if self.resolved.iter().any(|&(s, e, g)| g > tex.checked_gen && overlaps(s, e)) {
                    true
                } else if tex.checked_frame == frame {
                    false
                } else if tex.watch_gen != 0 && !ranges.iter().any(|&(a, b)| watch::written_since(a, b, tex.watch_gen)) {
                    // Nothing wrote its pages since the last check.
                    tex.checked_frame = frame;
                    tex.checked_gen = self.resolve_gen;
                    self.frame_stats.textures_clean += 1;
                    false
                } else {
                    true
                }
            }
        };
        if needs_check {
            let covered = ranges.iter().all(|&(a, b)| self.shadow_valid.iter().any(|&(s, e)| s <= a && b <= e) || self.lazy_covers(a, b));
            let any_resolved = self.resolved.iter().any(|&(s, e, _)| overlaps(s, e)) || ranges.iter().any(|&(a, b)| self.lazy_overlaps(a, b));
            // Pages closed before the bytes are read: a write from now on is seen.
            let watch_texture = |r: &mut Renderer| -> u32 {
                let hashed = r.textures.get(&key).is_some_and(|t| t.hash_until > frame);
                if !watching || hashed {
                    return 0;
                }
                let tp = std::time::Instant::now();
                let g = watch::snapshot();
                for &(a, b) in ranges {
                    watch::protect(a, b);
                }
                r.frame_stats.ns_protect += tp.elapsed().as_nanos() as u64;
                g
            };
            if any_resolved && covered && self.gpu_untile_ok(&layout) {
                self.ensure_texture(key, &t, &layout, signed)?;
                let g = watch_texture(self);
                let shadow = self.resolve_cs.as_ref().unwrap().shadow;
                self.untile_on_gpu(key, &t, &layout, shadow)?;
                if let Some(tex) = self.textures.get_mut(&key) {
                    tex.hash = None;
                    tex.watch_gen = g;
                }
            } else {
                for &(a, b) in ranges {
                    self.wait_resolves(a, b, lazy::Reader::CpuTexture)?;
                }
                // CPU writes since the last watched check (a GPU untile's
                // content is stale then: don't adopt the bytes as its hash).
                let cpu_dirty = self
                    .textures
                    .get(&key)
                    .is_some_and(|tex| tex.watch_gen != 0 && ranges.iter().any(|&(a, b)| watch::cpu_written_since(a, b, tex.watch_gen)));
                let g = watch_texture(self);
                self.frame_stats.textures_hashed += 1;
                // Hash the guest bytes in place (unswapped): converts only on a change.
                let th = std::time::Instant::now();
                let mut hash = 0u64;
                for &(a, b) in ranges {
                    let bytes = unsafe { crate::memory::slice(crate::memory::physical_to_guest(a), (b - a) as usize) };
                    hash = hash.rotate_left(17) ^ texture::hash_bytes(bytes);
                }
                self.frame_stats.us_hash += th.elapsed().as_micros() as u64;
                if let Some(tex) = self.textures.get_mut(&key) {
                    tex.watch_gen = g;
                    // Written by the CPU at every check: hash it every frame
                    // for a while instead of faulting on its pages.
                    tex.cpu_streak = if cpu_dirty { tex.cpu_streak.saturating_add(1) } else { 0 };
                    if tex.cpu_streak >= 3 {
                        tex.cpu_streak = 0;
                        tex.hash_until = frame + 300;
                        tex.watch_gen = 0;
                    }
                }
                let direct = !any_resolved && direct_untile_on() && self.gpu_untile_ok(&layout);
                match self.textures.get_mut(&key) {
                    Some(tex) if tex.hash == Some(hash) => {}
                    // Loaded on the GPU from what these bytes now hold.
                    Some(tex) if tex.hash.is_none() && !cpu_dirty => tex.hash = Some(hash),
                    // Written by the CPU, in a format the untile shader
                    // loads: untiled on the GPU straight from guest memory
                    // (as the Xenos reads it, when the batch runs).
                    _ if direct => {
                        let tc = std::time::Instant::now();
                        let new = !self.textures.contains_key(&key);
                        self.ensure_texture(key, &t, &layout, signed)?;
                        let tw = std::time::Instant::now();
                        let physical = self.physical;
                        self.untile_on_gpu(key, &t, &layout, physical)?;
                        if tex_log() {
                            tracing::info!(
                                "[vk] TEXLOG frame {} GPU {}x{} levels {} bytes 0 new {} convert 0 create {:.3} upload {:.3}",
                                self.frame, t.width, t.height, layout.levels.len(), new,
                                (tw - tc).as_secs_f64() * 1e3, tw.elapsed().as_secs_f64() * 1e3
                            );
                        }
                        if let Some(tex) = self.textures.get_mut(&key) {
                            tex.hash = Some(hash);
                        }
                    }
                    _ => {
                        let tu = std::time::Instant::now();
                        let (data, subs) = texture::convert(&t, &layout);
                        self.frame_stats.us_untile += tu.elapsed().as_micros() as u64;
                        let tc = std::time::Instant::now();
                        let new = !self.textures.contains_key(&key);
                        self.ensure_texture(key, &t, &layout, signed)?;
                        let tw = std::time::Instant::now();
                        self.upload_texture(key, &t, &layout, &data, &subs)?;
                        if tex_log() {
                            tracing::info!(
                                "[vk] TEXLOG frame {} {:?} {}x{} levels {} bytes {} new {} convert {:.3} create {:.3} upload {:.3}",
                                self.frame, layout.info.convert, t.width, t.height, layout.levels.len(), data.len(), new,
                                (tc - tu).as_secs_f64() * 1e3, (tw - tc).as_secs_f64() * 1e3, tw.elapsed().as_secs_f64() * 1e3
                            );
                        }
                        if let Some(tex) = self.textures.get_mut(&key) {
                            tex.hash = Some(hash);
                        }
                    }
                }
            }
            if let Some(tex) = self.textures.get_mut(&key) {
                tex.checked_frame = frame;
                tex.checked_gen = self.resolve_gen;
            }
        }
        self.texture_view(key, &t)
    }

    /// The view of texture `key` with `t`'s swizzle, and `t`'s sampler.
    fn texture_view(&mut self, key: TexKey, t: &TextureFetch) -> Result<Option<(vk::ImageView, vk::Sampler)>> {
        let sampler = self.sampler(t)?;
        let Some(tex) = self.textures.get_mut(&key) else {
            return Ok(None);
        };
        let view = match tex.views.get(&t.swizzle) {
            Some(v) => *v,
            None => {
                let sw = t.swizzle;
                let components = vk::ComponentMapping {
                    r: swizzle_component(sw),
                    g: swizzle_component(sw >> 3),
                    b: swizzle_component(sw >> 6),
                    a: swizzle_component(sw >> 9),
                };
                // Stacked 2D textures show their first layer.
                let layers = if tex.view_type == vk::ImageViewType::CUBE { tex.layers } else { 1 };
                // Sampling only (a storage texture's format may not allow storage).
                let mut usage = vk::ImageViewUsageCreateInfo::default().usage(vk::ImageUsageFlags::SAMPLED);
                let v = unsafe {
                    self.gpu.device.create_image_view(
                        &vk::ImageViewCreateInfo::default()
                            .push_next(&mut usage)
                            .image(tex.image)
                            .view_type(tex.view_type)
                            .format(host_vk_format(tex.host))
                            .components(components)
                            .subresource_range(
                                vk::ImageSubresourceRange::default()
                                    .aspect_mask(vk::ImageAspectFlags::COLOR)
                                    .level_count(tex.levels)
                                    .layer_count(layers),
                            ),
                        None,
                    )?
                };
                tex.views.insert(sw, v);
                v
            }
        };
        Ok(Some((view, sampler)))
    }

    /// The texture's image, created on first use.
    fn ensure_texture(&mut self, key: TexKey, t: &TextureFetch, layout: &texture::Layout, signed: bool) -> Result<()> {
        if self.textures.contains_key(&key) {
            return Ok(());
        }
        self.begin()?;
        self.end_pass();
        let host = if signed { layout.info.host.signed().unwrap() } else { layout.info.host };
        let levels = layout.level_count();
        let (ty, view_type, depth, layers) = if layout.volume {
            (vk::ImageType::TYPE_3D, vk::ImageViewType::TYPE_3D, layout.slices, 1)
        } else if layout.cube {
            (vk::ImageType::TYPE_2D, vk::ImageViewType::CUBE, 1, 6)
        } else {
            (vk::ImageType::TYPE_2D, vk::ImageViewType::TYPE_2D, 1, layout.slices)
        };
        // Scaled textures are written by the store shader through an
        // unsigned-integer view of the same texel size.
        let storage = !key.scale.is_one()
            && self.scaled_store
            && view_type == vk::ImageViewType::TYPE_2D
            && levels == 1
            && layers == 1
            && store_format(layout.info.bpb).is_some();
        let (usage, flags) = if storage {
            (
                vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::STORAGE,
                vk::ImageCreateFlags::MUTABLE_FORMAT | vk::ImageCreateFlags::EXTENDED_USAGE,
            )
        } else {
            (vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST, vk::ImageCreateFlags::empty())
        };
        let (image, memory) = if key.scale.is_one() && texture_arena_on() {
            let cube = if view_type == vk::ImageViewType::CUBE { vk::ImageCreateFlags::CUBE_COMPATIBLE } else { vk::ImageCreateFlags::empty() };
            self.gpu.texture_image(&mut self.tex_arena, ty, host_vk_format(host), t.width, t.height, depth, layers, levels, usage, flags | cube)?
        } else {
            let (image, memory, view) = self.gpu.image_flags(
                ty,
                host_vk_format(host),
                t.width,
                t.height,
                depth,
                layers,
                levels,
                usage,
                if view_type == vk::ImageViewType::TYPE_2D && layers > 1 { vk::ImageViewType::TYPE_2D_ARRAY } else { view_type },
                flags,
            )?;
            unsafe { self.gpu.device.destroy_image_view(view, None) };
            (image, memory)
        };
        let b = [vk::ImageMemoryBarrier::default()
            .image(image)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::GENERAL)
            .dst_access_mask(vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .subresource_range(vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(levels).layer_count(layers))];
        unsafe {
            self.gpu.device.cmd_pipeline_barrier(
                self.cmd,
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::ALL_COMMANDS,
                vk::DependencyFlags::empty(),
                &[],
                &[],
                &b,
            )
        };
        self.textures.insert(
            key,
            Texture {
                image,
                memory,
                views: HashMap::default(),
                host,
                view_type,
                levels,
                layers,
                hash: None,
                checked_frame: 0,
                checked_gen: 0,
                watch_gen: 0,
                cpu_streak: 0,
                hash_until: 0,
                scaled_version: 0,
                storage,
            },
        );
        Ok(())
    }

    /// The image region of a subresource: Vulkan's level size (from the
    /// base size), which the guest level (from the power-of-two size) holds.
    fn level_extent(t: &TextureFetch, layout: &texture::Layout, level: u32) -> vk::Extent3D {
        vk::Extent3D {
            width: (t.width >> level).max(1),
            height: (t.height >> level).max(1),
            depth: if layout.volume { (layout.slices >> level).max(1) } else { 1 },
        }
    }

    fn upload_texture(&mut self, key: TexKey, t: &TextureFetch, layout: &texture::Layout, data: &[u8], subs: &[texture::Subresource]) -> Result<()> {
        self.ensure_ring(data.len() as u64 + 256)?;
        self.begin()?;
        self.end_pass();
        let offset = self.ring.alloc(data.len() as u64, 256).ok_or_else(|| anyhow!("texture of {} bytes doesn't fit the upload ring", data.len()))?;
        self.ring.write(offset, data);
        let block = layout.info.host.block_size();
        let regions: Vec<vk::BufferImageCopy> = subs
            .iter()
            .map(|s| {
                vk::BufferImageCopy::default()
                    .buffer_offset(offset + s.offset as u64)
                    .buffer_row_length(s.row_texels)
                    .buffer_image_height(s.rows * block)
                    .image_subresource(
                        vk::ImageSubresourceLayers::default()
                            .aspect_mask(vk::ImageAspectFlags::COLOR)
                            .mip_level(s.level)
                            .base_array_layer(if layout.volume { 0 } else { s.slice })
                            .layer_count(1),
                    )
                    .image_extent(Self::level_extent(t, layout, s.level))
            })
            .collect();
        let image = self.textures[&key].image;
        self.mark(passes::Label::TextureLoad);
        unsafe { self.gpu.device.cmd_copy_buffer_to_image(self.cmd, self.ring.buffer, image, vk::ImageLayout::GENERAL, &regions) };
        self.barrier();
        self.stats.textures_uploaded += 1;
        self.frame_stats.textures_uploaded += 1;
        Ok(())
    }

    /// Whether the untile shader can load this texture (from the shadow,
    /// or guest memory).
    fn gpu_untile_ok(&self, layout: &texture::Layout) -> bool {
        let i = &layout.info;
        let depth = matches!(i.convert, texture::Convert::Depth24Unorm | texture::Convert::Depth24Float);
        let copy_ok = i.convert == texture::Convert::Copy && (matches!(i.bpb, 4 | 8 | 16) || (matches!(i.bpb, 1 | 2) && untile_small_on()));
        if self.resolve_cs.is_none() || layout.volume || !(copy_ok || (depth && i.bpb == 4)) {
            return false;
        }
        let bytes: u64 = layout.levels.iter().map(|l| untile_bytes(l, i.bpb)).sum();
        bytes * layout.slices as u64 <= UNTILE_SCRATCH
    }

    /// One dispatch of the bound untile pipeline (ring space ensured).
    fn dispatch_untile(&mut self, params: &UntileParams) -> Result<()> {
        let shadow = self.resolve_cs.as_ref().unwrap().shadow;
        self.dispatch_untile_from(params, shadow)
    }

    /// The same, reading `src` (the shadow, or a scaled surface).
    fn dispatch_untile_from(&mut self, params: &UntileParams, shadow: vk::Buffer) -> Result<()> {
        let (scratch, set_layout, playout) = {
            let c = self.resolve_cs.as_ref().unwrap();
            (c.scratch, c.untile_set_layout, c.untile_layout)
        };
        let bytes = unsafe { std::slice::from_raw_parts(params as *const _ as *const u8, std::mem::size_of::<UntileParams>()) };
        let off = self.ring.alloc(bytes.len() as u64, self.ubo_align).unwrap();
        self.ring.write(off, bytes);
        let set = self.alloc_set(set_layout)?;
        let src = [vk::DescriptorBufferInfo { buffer: shadow, offset: 0, range: vk::WHOLE_SIZE }];
        let dst = [vk::DescriptorBufferInfo { buffer: scratch, offset: 0, range: vk::WHOLE_SIZE }];
        let ubo = [vk::DescriptorBufferInfo { buffer: self.ring.buffer, offset: off, range: bytes.len() as u64 }];
        let writes = [
            vk::WriteDescriptorSet::default().dst_set(set).dst_binding(0).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&src),
            vk::WriteDescriptorSet::default().dst_set(set).dst_binding(1).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&dst),
            vk::WriteDescriptorSet::default().dst_set(set).dst_binding(2).descriptor_type(vk::DescriptorType::UNIFORM_BUFFER).buffer_info(&ubo),
        ];
        unsafe {
            let d = &self.gpu.device;
            d.update_descriptor_sets(&writes, &[]);
            d.cmd_bind_descriptor_sets(self.cmd, vk::PipelineBindPoint::COMPUTE, playout, 0, &[set], &[]);
            d.cmd_dispatch(self.cmd, params.width.div_ceil(8), params.height.div_ceil(8), 1);
        }
        Ok(())
    }

    /// Untiles every subresource from the shadow into the scratch rows on
    /// the GPU, then copies them into the image.
    fn untile_on_gpu(&mut self, key: TexKey, t: &TextureFetch, layout: &texture::Layout, src: vk::Buffer) -> Result<()> {
        let count = layout.levels.len() as u64 * layout.slices as u64;
        self.ensure_ring(count * (self.ubo_align + 64))?;
        self.begin()?;
        self.end_pass();
        // Earlier resolves into the shadow, and earlier copies out of the scratch.
        self.barrier();
        let i = layout.info;
        let (scratch, pipeline) = {
            let c = self.resolve_cs.as_ref().unwrap();
            (c.scratch, c.untile_pipeline)
        };
        let image = self.textures[&key].image;
        let mut offset = 0u64;
        let mut regions = Vec::new();
        unsafe { self.gpu.device.cmd_bind_pipeline(self.cmd, vk::PipelineBindPoint::COMPUTE, pipeline) };
        for (li, level) in layout.levels.iter().enumerate() {
            for slice in 0..layout.slices {
                let params = UntileParams {
                    src_word: (level.address + slice * level.slice_size) / 4,
                    pitch: level.pitch_blocks,
                    width: level.width_blocks,
                    height: level.height_blocks,
                    off_x: level.offset_x,
                    off_y: level.offset_y,
                    tiled: t.tiled as u32,
                    endian: t.endian,
                    log_bpb: i.bpb.trailing_zeros(),
                    dst_word: (offset / 4) as u32,
                    row_blocks: untile_row_blocks(level, i.bpb),
                    convert: match i.convert {
                        texture::Convert::Depth24Unorm => 1,
                        texture::Convert::Depth24Float => 2,
                        _ => 0,
                    },
                };
                self.mark(passes::Label::TextureUntile);
                self.dispatch_untile_from(&params, src)?;
                regions.push(
                    vk::BufferImageCopy::default()
                        .buffer_offset(offset)
                        .buffer_row_length(untile_row_blocks(level, i.bpb) * i.block_w)
                        .buffer_image_height(level.height_blocks * i.block_h)
                        .image_subresource(
                            vk::ImageSubresourceLayers::default()
                                .aspect_mask(vk::ImageAspectFlags::COLOR)
                                .mip_level(li as u32)
                                .base_array_layer(slice)
                                .layer_count(1),
                        )
                        .image_extent(Self::level_extent(t, layout, li as u32)),
                );
                offset += untile_bytes(level, i.bpb);
            }
        }
        self.barrier();
        self.mark(passes::Label::TextureUntile);
        unsafe { self.gpu.device.cmd_copy_buffer_to_image(self.cmd, scratch, image, vk::ImageLayout::GENERAL, &regions) };
        self.barrier();
        self.stats.textures_uploaded += 1;
        self.frame_stats.textures_uploaded += 1;
        self.frame_stats.textures_gpu += 1;
        Ok(())
    }

    fn set1(&mut self, bindings: &[(u32, vk::ImageView, vk::Sampler)]) -> Result<vk::DescriptorSet> {
        // Keyed by the bound textures alone (the rest are dummies); the
        // previous draw's set first.
        if let Some((b, set)) = &self.last_set1 {
            if b.as_slice() == bindings {
                return Ok(*set);
            }
        }
        if let Some(set) = self.set1_cache.get(bindings).copied() {
            self.last_set1 = Some((bindings.to_vec(), set));
            return Ok(set);
        }
        if self.set1_cache.len() >= SET1_CACHE_MAX {
            self.retire_set1_cache();
        }
        let set = self.alloc_set1()?;
        let info = |v, s| [vk::DescriptorImageInfo { sampler: s, image_view: v, image_layout: vk::ImageLayout::GENERAL }];
        fn write(set: vk::DescriptorSet, b: u32, info: &[vk::DescriptorImageInfo; 1]) -> vk::WriteDescriptorSet<'_> {
            vk::WriteDescriptorSet::default().dst_set(set).dst_binding(b).descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER).image_info(info)
        }
        if self.gpu.partially_bound && bindings.len() <= 32 {
            // Only the draw's textures: what the shaders sample.
            let mut infos = [[vk::DescriptorImageInfo::default()]; 32];
            for (i, &(_, v, s)) in bindings.iter().enumerate() {
                infos[i] = info(v, s);
            }
            let mut writes = [vk::WriteDescriptorSet::default(); 32];
            for (i, &(b, _, _)) in bindings.iter().enumerate() {
                writes[i] = write(set, b, &infos[i]);
            }
            unsafe { self.gpu.device.update_descriptor_sets(&writes[..bindings.len()], &[]) };
        } else {
            // Unused bindings: the 2D dummy (they aren't sampled).
            let mut list: Vec<(vk::ImageView, vk::Sampler)> = (0..TEX_BINDINGS).map(|_| (self.dummy[0].2, self.dummy_sampler)).collect();
            for &(b, v, s) in bindings {
                list[b as usize] = (v, s);
            }
            let infos: Vec<[vk::DescriptorImageInfo; 1]> = list.iter().map(|&(v, s)| info(v, s)).collect();
            let writes: Vec<_> = infos.iter().enumerate().map(|(i, info)| write(set, i as u32, info)).collect();
            unsafe { self.gpu.device.update_descriptor_sets(&writes, &[]) };
        }
        self.set1_cache.insert(bindings.to_vec(), set);
        self.last_set1 = Some((bindings.to_vec(), set));
        self.frame_stats.set1_writes += 1;
        Ok(set)
    }

    /// Copies the guest ranges a draw reads into the mirror (no import).
    fn mirror_range(&mut self, addr: u32, size: u32) {
        if self.imported || self.mirror.is_null() {
            return;
        }
        let a = (addr & 0x1FFF_FFFF) as usize;
        let n = (size as usize).min((512 << 20) - a);
        unsafe {
            std::ptr::copy_nonoverlapping(crate::memory::host(crate::memory::physical_to_guest(a as u32)), self.mirror.add(a), n);
        }
    }

    /// For a draw into `target` in a 21:9 frame that stays 16:9: (the
    /// widening, the centre column in game pixels it narrows about, whether
    /// it is the presented frame's UI).
    /// - 2D UI: into the presented target, sampling no scaled texture at
    ///   least half the frame's width (the scene composite is not UI).
    /// - A screen-space image pasted into another target (viewport transform
    ///   off): one rendered at most half that target's width and under half
    ///   its height, such as the cockpit's rear-view mirror on the scene.
    ///   Passes over the whole target (post-processing from the frame's
    ///   size or half of it) stay wide.
    fn ui_squeeze(&self, target: RtKey, regs: &[u32]) -> Option<(f32, f32, bool)> {
        let a = self.scale.x() / self.scale.y as f32;
        let (rt, width) = self.present_rt?;
        if a == 1.0 {
            return None;
        }
        if rt == target {
            return (self.scaled_width * 2 < width).then_some((a, width as f32 / 2.0, true));
        }
        if self.scaled_slots == 0 || regs[regs::PA_CL_VTE_CNTL as usize] & regs::vte::X_SCALE != 0 {
            return None;
        }
        let (_, _, w, h, _) = regs::scissor(regs[regs::PA_SC_WINDOW_SCISSOR_TL as usize], regs[regs::PA_SC_WINDOW_SCISSOR_BR as usize]);
        let (sw, sh) = (self.scaled_width as i32, self.scaled_height as i32);
        (sw * 2 <= w && sh * 2 < h).then_some((a, w as f32 / 2.0, false))
    }

    /// The viewport for a target of `tw` x `th`: 8192 square (a power of two,
    /// so pixels to NDC and back is exact up to the offset) when the device
    /// allows it, else the target size.
    /// In the game's pixels: the Vulkan viewport is `scale` times this.
    fn viewport_size(&self, tw: u32, th: u32) -> (u32, u32) {
        const V: u32 = 8192;
        let l = &self.gpu.limits;
        let vs = self.scale.w(V).max(self.scale.h(V));
        if l.max_viewport_dimensions[0] >= vs && l.max_viewport_dimensions[1] >= vs && l.viewport_bounds_range[1] >= vs as f32 && tw <= V && th <= V {
            (V, V)
        } else {
            (tw, th)
        }
    }

    fn try_draw(&mut self, regs: &[u32], shaders: &ShaderState, packet: &draw::DrawPacket) -> Result<bool> {
        let (mut vs_opts, mut ps_opts) = regs::shader_options(regs);
        // Point lists draw as sprites: quads from the VS variant (no
        // geometry shader), sprite coordinates in param_gen's z/w.
        let sprites = packet.initiator.prim_type == regs::prim::POINT_LIST && self.test_modules.is_none();
        vs_opts.vs_point_sprite = sprites;
        ps_opts.ps_point_coord = sprites;

        // Shaders.
        let (Some(vs_m), Some(ps_m)) = (shaders.vs.as_ref(), shaders.ps.as_ref()) else {
            self.stats.skipped_shader += 1;
            self.frame_stats.skipped_shader += 1;
            return Ok(false);
        };
        if self.test_modules.is_some() {
            return self.draw_with(regs, shaders, packet, None, ps_opts, sprites, ps_m);
        }
        // The draw borrows the memo (no reference counting per draw: the
        // atomics also waited for the ring writes before them).
        let key = (vs_m.hash, vs_opts, ps_m.hash, ps_opts);
        let memo = match self.shader_memo.take() {
            Some(m) if m.key == key => m,
            _ => {
                if let Some(p) = &self.pack {
                    for (k, c) in p.take() {
                        self.translations.insert(k, c);
                    }
                }
                let vs_c = self.translations.get(vs_m, vs_opts);
                let ps_c = self.translations.get(ps_m, ps_opts);
                let (Some(vs_c), Some(ps_c)) = (vs_c, ps_c) else {
                    self.stats.skipped_shader += 1;
                    self.frame_stats.skipped_shader += 1;
                    return Ok(false);
                };
                let vs_id = ShaderId::Xenos(vs_m.hash, vs_opts);
                let ps_id = ShaderId::Xenos(ps_m.hash, ps_opts);
                let vs_mod = self.shader_module(vs_id, false, &vs_c.spirv)?;
                let ps_mod = self.shader_module(ps_id, true, &ps_c.spirv)?;
                self.infos.entry(vs_id).or_insert_with(|| vs_c.info.clone());
                let vs_layout = if self.generic_fetch.is_some() { self.fetch_layouts.entry(vs_m.hash).or_insert_with(|| xenos::generic::fetch_layout(&vs_m.words).map(Arc::new)).clone() } else { None };
                ShaderMemo { key, vs_id, ps_id, vs_mod, ps_mod, vs_c, ps_c, vs_layout }
            }
        };
        let r = self.draw_with(regs, shaders, packet, Some(&memo), ps_opts, sprites, ps_m);
        self.shader_memo = Some(memo);
        r
    }

    /// `try_draw` with the shaders resolved (`memo`; None: the test shaders).
    #[allow(clippy::too_many_arguments)]
    fn draw_with(
        &mut self,
        regs: &[u32],
        shaders: &ShaderState,
        packet: &draw::DrawPacket,
        memo: Option<&ShaderMemo>,
        ps_opts: xenos::Options,
        sprites: bool,
        ps_m: &super::shader::Microcode,
    ) -> Result<bool> {
        if gaps_on() {
            self.gap_shaders = (shaders.vs.as_ref().map_or(0, |m| m.hash), ps_m.hash);
        }
        let mode = regs[regs::RB_MODECONTROL as usize] & 7;
        let color_mask = regs[regs::RB_COLOR_MASK as usize];
        let dc = DepthControl::decode(regs[regs::RB_DEPTHCONTROL as usize]);
        let textured_test = packet.initiator.prim_type != regs::prim::RECTANGLE_LIST;
        let (vs_id, mut ps_id, vs_mod, mut ps_mod, ps_info) = match memo {
            Some(m) => (m.vs_id, m.ps_id, m.vs_mod, m.ps_mod, Some((&*m.vs_c, &*m.ps_c))),
            None => {
                let [cv, cp, tv, tp] = self.test_modules.unwrap();
                if textured_test {
                    (ShaderId::TestTextured, ShaderId::TestTextured, tv, tp, None)
                } else {
                    (ShaderId::Test, ShaderId::Test, cv, cp, None)
                }
            }
        };

        // Render targets.
        let surface = SurfaceInfo::decode(regs[regs::RB_SURFACE_INFO as usize]);
        let mut pass = PassKey { colors: [None; 4], gamma: [false; 4], depth: None };
        let mut colors = [vk::Format::UNDEFINED; 4];
        let mut masks = [0u32; 4];
        let mut blend = [0u32; 4];
        let (mut exp_scale, mut clamps) = {
            let d = xenos::SystemConstants::default();
            (d.color_exp_scale, d.color_clamp)
        };
        if mode == regs::edram_mode::COLOR_DEPTH {
            for i in 0..4 {
                let m = (color_mask >> (4 * i)) & 0xF;
                let written = match &ps_info {
                    Some((_, p)) => p.info.color_targets & (1 << i) != 0,
                    None => i == 0,
                };
                if m == 0 || !written {
                    continue;
                }
                let ci = ColorInfo::decode(regs[regs::COLOR_INFO[i] as usize]);
                let key = RtKey { base: ci.base, pitch: surface.pitch, format: rt_storage_format(ci.format), msaa: surface.msaa };
                let gamma = ci.format == regs::color_format::K_8_8_8_8_GAMMA;
                colors[i] = self.render_target(key)?.format;
                if gamma && colors[i] == vk::Format::R8G8B8A8_UNORM {
                    colors[i] = vk::Format::R8G8B8A8_SRGB;
                    pass.gamma[i] = true;
                }
                pass.colors[i] = Some(key);
                exp_scale[i] = 2f32.powi(ci.exp_bias);
                clamps[i] = output_clamp(ci.format);
                masks[i] = m;
                blend[i] = regs[regs::BLENDCONTROL[i] as usize];
            }
        }
        let mut depth_format = vk::Format::UNDEFINED;
        if dc.z_enable || dc.stencil_enable {
            let di = DepthInfo::decode(regs[regs::RB_DEPTH_INFO as usize]);
            let key = RtKey { base: di.base, pitch: surface.pitch, format: 0x100 | di.format, msaa: surface.msaa };
            depth_format = self.render_target(key)?.format;
            pass.depth = Some(key);
        }
        if pass.colors.iter().all(|c| c.is_none()) && pass.depth.is_none() {
            self.stats.noop += 1;
            self.frame_stats.noop += 1;
            return Ok(false);
        }
        if gaps_on() {
            let fixed16 = (0..4).filter(|&i| pass.colors[i].is_some()).map(|i| ColorInfo::decode(regs[regs::COLOR_INFO[i] as usize]).format).find(|&f| f == regs::color_format::K_16_16 || f == regs::color_format::K_16_16_16_16);
            self.draw_gaps(regs, &pass, surface.msaa, sprites, ps_info.map(|(v, p)| (v.info.notes.clone(), p.info.notes.clone(), p.info.interpolators.min(v.info.interpolators))), fixed16);
        }
        // Colours the PS writes without an attachment: a variant that doesn't
        // export them (an unconsumed output is undefined behaviour).
        if let Some((_, ps_c)) = &ps_info {
            let bound = (0..4).filter(|&i| pass.colors[i].is_some()).fold(0u8, |m, i| m | 1 << i);
            let dropped = ps_c.info.color_targets & !bound;
            if dropped != 0 {
                let opts = xenos::Options { ps_dropped_outputs: dropped, ..ps_opts };
                let Some(c) = self.translations.get(ps_m, opts) else {
                    self.stats.skipped_shader += 1;
                    self.frame_stats.skipped_shader += 1;
                    return Ok(false);
                };
                ps_id = ShaderId::Xenos(ps_m.hash, opts);
                ps_mod = self.shader_module(ps_id, true, &c.spirv)?;
            }
        }

        // Indices.
        let ti = fine_timers().then(std::time::Instant::now);
        // ITC_TEST_SHADERS: raw_max gives the clear's vertex stride.
        let Some((topology, indices, raw_max)) = self.draw_indices(regs, packet, sprites)? else {
            self.log_once(format!("primitive type {:#x} not drawn", packet.initiator.prim_type));
            self.stats.skipped_other += 1;
            self.frame_stats.skipped_other += 1;
            return Ok(false);
        };
        let index_count = indices.count();
        if index_count == 0 {
            self.stats.skipped_other += 1;
            self.frame_stats.skipped_other += 1;
            return Ok(false);
        }
        if let Some(t) = ti {
            self.frame_stats.ns_index += t.elapsed().as_nanos() as u64;
        }

        self.begin()?;
        if hazards::on()
            && let draw::IndexSource::Dma { base, count, .. } = packet.indices
        {
            self.hazard_range(base, count * if packet.initiator.index_32bit { 4 } else { 2 }, hazards::Kind::Index);
        }

        // Vertex data (mirror path) and textures.
        self.scaled_slots = 0;
        self.scaled_width = 0;
        self.scaled_height = 0;
        // Reused across draws (no allocation per draw).
        let mut tex_bindings = std::mem::take(&mut self.scratch_bindings);
        tex_bindings.clear();
        let mut stride = 0u32;
        // Sign modes 2 (biased) and 3 (gamma) on any component: the shader applies them.
        let mut shader_signs = false;
        match &ps_info {
            Some((vs_c, ps_c)) => {
                for &v in &vs_c.info.vertex_fetch_constants {
                    let (a, _, s) = regs::vertex_fetch(regs, v as u32);
                    self.mirror_range(a, s);
                    if hazards::on() {
                        self.hazard_range(a, s, hazards::Kind::Vertex);
                    }
                }
                for &u in vs_c.info.textures.iter().chain(ps_c.info.textures.iter()) {
                    // One binding per slot (`xenos::binding::TEX_SET`).
                    let (binding, dim) = match u.dim {
                        xenos::TextureDim::D1 | xenos::TextureDim::D2 => (u.slot as u32, 1),
                        xenos::TextureDim::D3 => (u.slot as u32, 2),
                        xenos::TextureDim::Cube => (u.slot as u32, 3),
                    };
                    if tex_bindings.iter().any(|b| b.0 == binding) {
                        // Sampled by both shaders. With two dimensions (a
                        // fetch constant has one) the first one's view.
                        if vs_c.info.textures.iter().chain(ps_c.info.textures.iter()).any(|o| o.slot == u.slot && o.dim != u.dim) {
                            self.log_once(format!("texture slot {} sampled with two dimensions: the first one's view", u.slot));
                        }
                        continue;
                    }
                    let signs = (regs[(regs::SHADER_CONSTANT_FETCH_00_0 + u.slot as u32 * 6) as usize] >> 2) & 0xFF;
                    shader_signs |= (0..4).any(|c| (signs >> (2 * c)) & 2 != 0);
                    if binding < TEX_BINDINGS {
                        let t0 = fine_timers().then(std::time::Instant::now);
                        let r = self.texture(regs, u.slot as u32, dim)?;
                        if let Some(t0) = t0 {
                            self.frame_stats.us_texture += t0.elapsed().as_micros() as u64;
                        }
                        // A texture that can't be loaded samples the dummy
                        // (written: unused bindings may be left unwritten).
                        let (v, s) = r.unwrap_or((self.dummy[dim as usize - 1].2, self.dummy_sampler));
                        tex_bindings.push((binding, v, s));
                    }
                }
            }
            None if textured_test => {
                if let Some((v, s)) = self.texture(regs, 0, 1)? {
                    tex_bindings.push((0, v, s));
                }
            }
            None => {
                let (a, _, s) = regs::vertex_fetch(regs, 0);
                self.mirror_range(a, s);
                let max = raw_max + 1;
                stride = (s / 4) / max.max(1);
            }
        }
        // Texture checks may have submitted (a pending resolve was read).
        self.begin()?;

        // Pipeline.
        let first = pass.colors.iter().flatten().chain(pass.depth.iter()).next().copied().unwrap();
        let (tw, th, samples, pass_scale) = {
            let rt = &self.rts[&first];
            (rt.width, rt.height, rt.samples, rt.scale)
        };
        // A depth target at a higher scale than the colour is fine (the pass
        // uses its top left); a lower one clips the pass.
        if pass.colors.iter().flatten().chain(pass.depth.iter()).any(|k| self.rts[k].scale.y < pass_scale.y) {
            self.log_once(format!("a pass has a target at a lower scale than its first ({pass:?}): clipped"));
        }
        let pkey = PipelineKey { vs: vs_id, ps: ps_id, topology, colors, masks, blend, depth: depth_format, samples };
        let (pipeline, generic_push) = match &self.pipeline_memo {
            Some((k, p, g)) if *k == pkey => (*p, g.clone()),
            _ => {
                let layout = memo.and_then(|m| m.vs_layout.clone());
                let p = self.pipeline(pkey, vs_mod, ps_mod, layout.as_deref())?;
                let g = self.generic.get(&pkey).cloned();
                self.pipeline_memo = Some((pkey, p, g.clone()));
                (p, g)
            }
        };

        // Uniforms and indices into the ring. The viewport (and the NDC
        // transform) is one size for every pass, not the attachment's: a
        // depth-only pass sized by its depth target and the colour pass that
        // tests EQUAL/GEQUAL against it then rasterise bit-identical depths.
        let tc = fine_timers().then(std::time::Instant::now);
        let (vw, vh) = self.viewport_size(tw, th);
        let (ndc_scale, ndc_offset) = regs::ndc_transform(regs, vw, vh);
        // A 21:9 frame: the 2D UI (draws into the presented target that
        // sample no widened scene image) stays 16:9, narrowed about the frame's
        // centre by the vertex shader. Translucent layers keep vertices at
        // the frame's edges there (fades cover the frame); opaque ones are
        // drawn over a black copy that does (pillarboxed loading screens).
        let squeeze = self.ui_squeeze(first, regs);
        let ui = squeeze.is_some_and(|(_, _, ui)| ui);
        if squeeze.is_some() && !ui {
            let msg = format!("16:9 image in a wide target: vs {:016x}, target {:?}, texture {}x{}", shaders.vs.as_ref().map_or(0, |m| m.hash), first, self.scaled_width, self.scaled_height);
            if self.logged.insert(msg.clone()) {
                tracing::info!("[vk] {msg}");
            }
        }
        let opaque_ui = ui && regs[regs::RB_BLENDCONTROL0 as usize] == 0x0001_0001;
        let ui_squeeze = squeeze.map_or([0.0; 4], |(a, c, _)| {
            let ndc = |x: f32| x * 2.0 / vw as f32 - 1.0;
            // Edge vertices: within 4 guest pixels of the frame's edges.
            [a, 8.0 / vw as f32, ndc(0.0), ndc(2.0 * c)]
        });
        let cc = ColorControl::decode(regs[regs::RB_COLORCONTROL as usize]);
        let (point_xy, point_minmax) = draw::point_sizes(regs);
        let mut sys = xenos::SystemConstants {
            ndc_scale,
            ndc_offset,
            flags: if shader_signs { xenos::FLAG_TEXTURE_SIGNS } else { 0 } | if ui && !opaque_ui { xenos::FLAG_UI_EDGES } else { 0 },
            alpha_func: if cc.alpha_test { cc.alpha_func } else { 7 },
            alpha_ref: regs::f(regs, regs::RB_ALPHA_REF),
            point_size: ((regs[regs::PA_SU_POINT_SIZE as usize] & 0xFFFF) as f32 / 8.0).max(1.0),
            // Point sprites are sized against this: wider in x by the frame's
            // x/y scale ratio, so they stay square in a 21:9 frame.
            target_size: [vw as f32 * (pass_scale.x() / pass_scale.y as f32), vh as f32],
            _pad: [0.0; 2],
            color_exp_scale: exp_scale,
            color_clamp: clamps,
            point_size_xy: point_xy,
            point_minmax,
            res_scale: [pass_scale.x(), pass_scale.y as f32],
            ui_squeeze,
            scaled_textures: self.scaled_slots,
            ui_centre: squeeze.map_or(0.0, |(_, c, _)| c),
        };
        if self.test_modules.is_some() {
            if textured_test {
                // The unit quad over the window scissor; single-channel textures grey.
                let (_, _, sw, sh, _) = regs::scissor(regs[regs::PA_SC_WINDOW_SCISSOR_TL as usize], regs[regs::PA_SC_WINDOW_SCISSOR_BR as usize]);
                sys.ndc_scale = [2.0 * sw as f32 / vw as f32, 2.0 * sh as f32 / vh as f32, 1.0, 1.0];
                sys.ndc_offset = [-1.0, -1.0, 0.0, 0.0];
                let t = TextureFetch::decode(&regs[regs::SHADER_CONSTANT_FETCH_00_0 as usize..][..6]);
                let single = texture::format_info(t.format).is_some_and(|i| matches!(i.host, HostFormat::R8 | HostFormat::R16 | HostFormat::R16f | HostFormat::R32f));
                sys._pad = [if topology == Topology::TriangleStrip { 1.0 } else { 0.0 }, if single { 1.0 } else { 0.0 }];
            } else {
                sys._pad = [stride as f32, if stride >= 7 { 0.0 } else { 1.0 }];
            }
        }
        let mut test_floats = None;
        if let Some(c) = self.test_color.filter(|_| self.test_modules.is_some() && topology == Topology::RectList) {
            // ITC_TEST_COLOR=r,g,b,a: rectangle lists (clears) draw this colour as PS c0.
            sys._pad[1] = 1.0;
            let mut floats = reg_bytes(regs, 0x4000..0x4800).to_vec();
            for (i, v) in c.iter().enumerate() {
                floats[256 * 16 + i * 4..256 * 16 + i * 4 + 4].copy_from_slice(&v.to_le_bytes());
            }
            test_floats = Some(floats);
        }
        // The pillarbox pass under an opaque 2D draw (its system constants).
        let fill_sys = opaque_ui.then(|| xenos::SystemConstants { flags: sys.flags | xenos::FLAG_UI_EDGES | xenos::FLAG_UI_FILL, ..sys });
        // The register file is host-order (little-endian) dwords: the blocks
        // are its bytes, not copies.
        let sys_bytes = unsafe { std::slice::from_raw_parts(&sys as *const _ as *const u8, std::mem::size_of::<xenos::SystemConstants>()) };
        let blocks: [&[u8]; 4] = [
            test_floats.as_deref().unwrap_or(reg_bytes(regs, 0x4000..0x4800)),
            reg_bytes(regs, 0x4900..0x4928),
            reg_bytes(regs, 0x4800..0x48C0),
            sys_bytes,
        ];
        // Host order is little-endian: the u32 indices as bytes (ring only).
        let index_bytes: &[u8] = match &indices {
            index_cache::Indices::Ring(v) => unsafe { std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 4) },
            index_cache::Indices::Cached { .. } => &[],
        };
        let need = 5 * self.ubo_align + 8192 + 1024 + index_bytes.len() as u64 + 64;
        if self.ensure_ring(need)? {
            return self.try_draw(regs, shaders, packet);
        }
        self.begin()?;
        // Set 1 after the last possible submit (its pool belongs to the batch).
        // With push descriptors there is none: the textures are pushed when
        // the draw is recorded.
        let t1 = tc.map(|_| std::time::Instant::now());
        let set1 = if self.gpu.push_descriptor.is_some() { Ok(vk::DescriptorSet::null()) } else { self.set1(&tex_bindings) };
        self.scratch_bindings = tex_bindings;
        let set1 = set1?;
        let t1_end = tc.map(|_| std::time::Instant::now());
        if let (Some(a), Some(b)) = (t1, t1_end) {
            self.frame_stats.ns_set1 += (b - a).as_nanos() as u64;
        }
        let mut offsets = [0u32; 4];
        // The float constants the shaders read, vertex and pixel (only those
        // are written: ~1,300 8 KB blocks a race frame otherwise).
        let floats: [(u32, u32); 2] = match ps_info {
            Some((v, p)) if test_floats.is_none() && self.test_modules.is_none() && const_ranges_on() => [
                v.info.float_constants.map_or((0, 256), |(a, b)| (a as u32, b as u32)),
                p.info.float_constants.map_or((256, 512), |(a, b)| (a as u32, b as u32)),
            ],
            _ => [(0, 256), (256, 512)],
        };
        // Blocks 0-2 are cp::CONST_BLOCKS in the order floats, bools, fetch.
        const GEN_OF_BLOCK: [Option<usize>; 4] = [Some(0), Some(2), Some(1), None];
        for (i, b) in blocks.into_iter().enumerate() {
            // The same constants as the previous draw in this batch: reuse
            // them. Known unchanged when the CP's counter is (no compare);
            // compared otherwise (tests, the system constants).
            let counter = GEN_OF_BLOCK[i].map(|g| self.draw_gens.0[g]).filter(|&g| g != 0 && !(i == 0 && test_floats.is_some()));
            let last = &mut self.last_blocks[i];
            if let Some(o) = last.1 {
                let same = match counter {
                    Some(g) => self.last_gens[GEN_OF_BLOCK[i].unwrap()] == g,
                    None => last.0 == b,
                } && (i != 0 || (covers(self.last_floats[0], floats[0]) && covers(self.last_floats[1], floats[1])));
                if same {
                    offsets[i] = o;
                    continue;
                }
            }
            let o = self.ring.alloc(b.len() as u64, self.ubo_align).unwrap();
            if i == 0 && const_poison() {
                // Test: what isn't written below reads as NaN.
                let nan = [0xFF, 0xFF, 0xC0, 0x7F].repeat(b.len() / 4);
                self.ring.write(o, &nan);
            }
            if i == 0 {
                for &(lo, hi) in &floats {
                    if lo < hi {
                        let (a, z) = (lo as usize * 16, hi as usize * 16);
                        self.ring.write(o + a as u64, &b[a..z]);
                    }
                }
                self.last_floats = floats;
            } else {
                self.ring.write(o, b);
            }
            self.frame_stats.block_uploads[i] += 1;
            offsets[i] = o as u32;
            let last = &mut self.last_blocks[i];
            last.1 = Some(o as u32);
            match counter {
                Some(g) => {
                    // Not compared again while the counter tells.
                    last.0.clear();
                    self.last_gens[GEN_OF_BLOCK[i].unwrap()] = g;
                }
                None => {
                    last.0.clear();
                    last.0.extend_from_slice(b);
                    if let Some(gi) = GEN_OF_BLOCK[i] {
                        self.last_gens[gi] = 0;
                    }
                }
            }
        }
        // One index buffer bound per command buffer: the ring or the cache,
        // with the draw's first index.
        let (index_buffer, first_index) = match &indices {
            index_cache::Indices::Ring(_) => {
                let o = self.ring.alloc(index_bytes.len() as u64, 4).unwrap();
                self.ring.write(o, index_bytes);
                (self.ring.buffer, (o / 4) as u32)
            }
            index_cache::Indices::Cached { first, .. } => (self.index_cache.as_ref().unwrap().buffer, *first),
        };
        if let (Some(c), Some(a), Some(b)) = (tc, t1, t1_end) {
            self.frame_stats.ns_consts += ((a - c) + b.elapsed()).as_nanos() as u64;
        }

        // Record.
        let sc = ScModeCntl::decode(regs[regs::PA_SU_SC_MODE_CNTL as usize]);
        if sprites && !self.logged.contains("points") {
            self.logged.insert("points".into());
            tracing::info!("[vk] point list drawn as sprites ({point_xy:?} px, VS size clamp {point_minmax:?})");
        }
        // Polygon offset: one bias for both faces in Vulkan, the front's if
        // enabled (Xenia's preferred face). The offset is in depth units
        // (x 2^24: the minimum resolvable difference of 24-bit depth), the
        // scale in 1/16 subpixel units.
        let polygonal = !sprites && !matches!(topology, Topology::PointList | Topology::LineList | Topology::LineStrip);
        let (bias_scale, bias_offset) = {
            let raw = regs[regs::PA_SU_SC_MODE_CNTL as usize];
            let para = raw >> 13 & 1 != 0;
            if polygonal && sc.poly_offset_front && !sc.cull_front {
                (regs::f(regs, regs::PA_SU_POLY_OFFSET_FRONT_SCALE), regs::f(regs, regs::PA_SU_POLY_OFFSET_FRONT_SCALE + 1))
            } else if polygonal && sc.poly_offset_back && !sc.cull_back {
                (regs::f(regs, regs::PA_SU_POLY_OFFSET_FRONT_SCALE + 2), regs::f(regs, regs::PA_SU_POLY_OFFSET_FRONT_SCALE + 3))
            } else if !polygonal && para {
                (regs::f(regs, regs::PA_SU_POLY_OFFSET_FRONT_SCALE), regs::f(regs, regs::PA_SU_POLY_OFFSET_FRONT_SCALE + 1))
            } else {
                (0.0, 0.0)
            }
        };
        let (sx0, sy0, sx1, sy1, offset_disable) =
            regs::scissor(regs[regs::PA_SC_WINDOW_SCISSOR_TL as usize], regs[regs::PA_SC_WINDOW_SCISSOR_BR as usize]);
        let (mut x0, mut y0, mut x1, mut y1) = (sx0, sy0, sx1, sy1);
        if !offset_disable {
            let (wx, wy) = regs::window_offset(regs[regs::PA_SC_WINDOW_OFFSET as usize]);
            (x0, y0, x1, y1) = (x0 + wx, y0 + wy, x1 + wx, y1 + wy);
        }
        let (ax0, ay0, ax1, ay1, _) =
            regs::scissor(regs[regs::PA_SC_SCREEN_SCISSOR_TL as usize], regs[regs::PA_SC_SCREEN_SCISSOR_BR as usize]);
        // Scissor edges inside the frame narrow with the UI; the frame's own
        // edges stay (edge vertices and the pillarbox reach them).
        let (x0, x1) = match squeeze {
            Some((a, c, _)) => {
                let w = 2.0 * c;
                let x0 = if x0 as f32 <= 0.0 { x0 } else { ((x0 as f32 - c) / a + c).floor() as i32 };
                let x1 = if x1 as f32 >= w { x1 } else { ((x1 as f32 - c) / a + c).ceil() as i32 };
                (x0, x1)
            }
            None => (x0, x1),
        };
        let (x0, y0) = (x0.max(ax0).clamp(0, tw as i32), y0.max(ay0).clamp(0, th as i32));
        let (x1, y1) = (x1.min(ax1).clamp(x0, tw as i32), y1.min(ay1).clamp(y0, th as i32));
        // The image's pixels from here on (the resolution scale).
        let sc_ = pass_scale;
        let (svw, svh) = (sc_.w(vw), sc_.h(vh));
        if self.tracked_pass != Some(pass) {
            self.flush_tracked_pass();
            for k in pass.colors.into_iter().flatten().chain(pass.depth) {
                self.rt_sync(k, y1 as u32)?;
            }
            self.tracked_pass = Some(pass);
        }
        self.tracked_rows = self.tracked_rows.max(y1 as u32);
        self.begin_pass(pass)?;
        let tr = fine_timers().then(std::time::Instant::now);
        let (sref, smask, swmask) = regs::stencil_ref_mask(regs[regs::RB_STENCILREFMASK as usize]);
        let (bref, bmask, bwmask) = regs::stencil_ref_mask(regs[regs::RB_STENCILREFMASK_BF as usize]);
        let cull = if topology == Topology::RectList || sprites || sc.poly_mode != 0 {
            vk::CullModeFlags::NONE
        } else {
            let mut c = vk::CullModeFlags::NONE;
            if sc.cull_front {
                c |= vk::CullModeFlags::FRONT;
            }
            if sc.cull_back {
                c |= vk::CullModeFlags::BACK;
            }
            c
        };
        if passes::draws() {
            self.mark(passes::Label::Draw { vs: shaders.vs.as_ref().map_or(0, |m| m.hash), ps: ps_m.hash });
        }
        let d = &self.gpu.device;
        let sop = |f, fail, pass, zfail| {
            (vk::StencilOp::from_raw(fail as i32), vk::StencilOp::from_raw(pass as i32), vk::StencilOp::from_raw(zfail as i32), vk::CompareOp::from_raw(f as i32))
        };
        let front = sop(dc.stencil_func, dc.stencil_fail, dc.stencil_zpass, dc.stencil_zfail);
        let back = if dc.backface_enable { sop(dc.stencil_func_bf, dc.stencil_fail_bf, dc.stencil_zpass_bf, dc.stencil_zfail_bf) } else { front };
        let has_depth = pass.depth.is_some();
        let (br, bm, bw) = if dc.backface_enable { (bref, bmask, bwmask) } else { (sref, smask, swmask) };
        let ((x0, x1), y0, y1) = (sc_.cols(x0, x1), y0 * sc_.y as i32, y1 * sc_.y as i32);
        // Depth slopes per (scaled) pixel are 1/scale as steep.
        let bias_slope = bias_scale / 16.0 * sc_.y as f32;
        let state = DrawState {
            pipeline,
            sets: [self.set0, set1],
            offsets,
            index_buffer,
            viewport: [svw, svh],
            scissor: [x0, y0, x1, y1],
            blend: [0, 1, 2, 3].map(|i| regs::f(regs, regs::RB_BLEND_RED + i).to_bits()),
            cull,
            face: if sc.face_cw { vk::FrontFace::CLOCKWISE } else { vk::FrontFace::COUNTER_CLOCKWISE },
            depth: (has_depth && dc.z_enable, has_depth && dc.z_enable && dc.z_write, vk::CompareOp::from_raw(dc.z_func as i32)),
            stencil: has_depth && dc.stencil_enable,
            ops: [front, back],
            masks: [(sref, smask, swmask), (br, bm, bw)],
            bias: [(bias_offset * 16_777_216.0).to_bits(), bias_slope.to_bits()],
        };
        // Only what differs from the previous draw in this command buffer
        // (Vulkan keeps bound and dynamic state across draws and passes).
        let last = if state_skip() { self.last_draw_state.replace(state) } else { None };
        let changed = |f: &dyn Fn(&DrawState) -> bool| last.as_ref().is_none_or(|l| f(l));
        unsafe {
            if changed(&|l| l.pipeline != state.pipeline) {
                d.cmd_bind_pipeline(self.cmd, vk::PipelineBindPoint::GRAPHICS, pipeline);
            }
            // A generic vertex part's fetch layout (every draw: other
            // pipeline layouts in the command buffer may disturb it).
            if let Some(g) = &generic_push {
                let bytes = std::slice::from_raw_parts(g.as_ptr() as *const u8, std::mem::size_of_val(&**g));
                d.cmd_push_constants(self.cmd, self.layout, vk::ShaderStageFlags::VERTEX, 0, bytes);
            }
            let nsets = if set1 == vk::DescriptorSet::null() { 1 } else { 2 };
            if changed(&|l| l.sets != state.sets || l.offsets != state.offsets) {
                d.cmd_bind_descriptor_sets(self.cmd, vk::PipelineBindPoint::GRAPHICS, self.layout, 0, &state.sets[..nsets], &offsets);
            }
            if let Some(push) = &self.gpu.push_descriptor
                && (last.is_none() || self.pushed != self.scratch_bindings)
            {
                push_textures(push, self.cmd, self.layout, &self.scratch_bindings);
                self.pushed.clone_from(&self.scratch_bindings);
            }
            if changed(&|l| l.index_buffer != state.index_buffer) {
                d.cmd_bind_index_buffer(self.cmd, index_buffer, 0, vk::IndexType::UINT32);
            }
            if changed(&|l| l.viewport != state.viewport) {
                d.cmd_set_viewport(self.cmd, 0, &[vk::Viewport { x: 0.0, y: 0.0, width: svw as f32, height: svh as f32, min_depth: 0.0, max_depth: 1.0 }]);
            }
            if changed(&|l| l.scissor != state.scissor) {
                d.cmd_set_scissor(
                    self.cmd,
                    0,
                    &[vk::Rect2D { offset: vk::Offset2D { x: x0, y: y0 }, extent: vk::Extent2D { width: (x1 - x0) as u32, height: (y1 - y0) as u32 } }],
                );
            }
            if changed(&|l| l.blend != state.blend) {
                d.cmd_set_blend_constants(self.cmd, &state.blend.map(f32::from_bits));
            }
            if changed(&|l| l.cull != state.cull) {
                d.cmd_set_cull_mode(self.cmd, cull);
            }
            if changed(&|l| l.face != state.face) {
                d.cmd_set_front_face(self.cmd, state.face);
            }
            if changed(&|l| l.depth != state.depth) {
                d.cmd_set_depth_test_enable(self.cmd, state.depth.0);
                d.cmd_set_depth_write_enable(self.cmd, state.depth.1);
                d.cmd_set_depth_compare_op(self.cmd, state.depth.2);
            }
            if changed(&|l| l.stencil != state.stencil) {
                d.cmd_set_stencil_test_enable(self.cmd, state.stencil);
            }
            if changed(&|l| l.ops != state.ops) {
                d.cmd_set_stencil_op(self.cmd, vk::StencilFaceFlags::FRONT, front.0, front.1, front.2, front.3);
                d.cmd_set_stencil_op(self.cmd, vk::StencilFaceFlags::BACK, back.0, back.1, back.2, back.3);
            }
            if changed(&|l| l.masks != state.masks) {
                d.cmd_set_stencil_reference(self.cmd, vk::StencilFaceFlags::FRONT, sref);
                d.cmd_set_stencil_compare_mask(self.cmd, vk::StencilFaceFlags::FRONT, smask);
                d.cmd_set_stencil_write_mask(self.cmd, vk::StencilFaceFlags::FRONT, swmask);
                d.cmd_set_stencil_reference(self.cmd, vk::StencilFaceFlags::BACK, br);
                d.cmd_set_stencil_compare_mask(self.cmd, vk::StencilFaceFlags::BACK, bm);
                d.cmd_set_stencil_write_mask(self.cmd, vk::StencilFaceFlags::BACK, bw);
            }
            if changed(&|l| l.bias != state.bias) {
                d.cmd_set_depth_bias(self.cmd, bias_offset * 16_777_216.0, 0.0, bias_slope);
            }
            if let Some(f) = fill_sys {
                let bytes = std::slice::from_raw_parts(&f as *const _ as *const u8, std::mem::size_of::<xenos::SystemConstants>());
                let o = self.ring.alloc(bytes.len() as u64, self.ubo_align).unwrap();
                self.ring.write(o, bytes);
                let mut fill_offsets = offsets;
                fill_offsets[3] = o as u32;
                d.cmd_bind_descriptor_sets(self.cmd, vk::PipelineBindPoint::GRAPHICS, self.layout, 0, &state.sets[..nsets], &fill_offsets);
                d.cmd_draw_indexed(self.cmd, index_count, 1, first_index, 0, 0);
                d.cmd_bind_descriptor_sets(self.cmd, vk::PipelineBindPoint::GRAPHICS, self.layout, 0, &state.sets[..nsets], &offsets);
            }
            d.cmd_draw_indexed(self.cmd, index_count, 1, first_index, 0, 0);
        }
        if let Some(t) = tr {
            self.frame_stats.ns_record += t.elapsed().as_nanos() as u64;
        }
        if self.tracing() {
            let uses: Vec<xenos::TextureUse> =
                ps_info.as_ref().map(|(v, p)| v.info.textures.iter().chain(p.info.textures.iter()).copied().collect()).unwrap_or_default();
            self.trace_draw(regs, shaders, &pass, &uses, packet.initiator.prim_type, index_count as usize);
        }
        self.stats.drawn += 1;
        self.frame_stats.drawn += 1;
        Ok(true)
    }

    fn try_resolve(&mut self, regs: &[u32]) -> Result<bool> {
        let Some(r) = resolve::decode(regs) else {
            return Ok(false);
        };
        let surface = SurfaceInfo::decode(regs[regs::RB_SURFACE_INFO as usize]);
        let src_key = if r.control.src_select >= 4 {
            let di = DepthInfo::decode(regs[regs::RB_DEPTH_INFO as usize]);
            RtKey { base: di.base, pitch: surface.pitch, format: 0x100 | di.format, msaa: surface.msaa }
        } else {
            let ci = ColorInfo::decode(regs[regs::COLOR_INFO[r.control.src_select as usize] as usize]);
            RtKey { base: ci.base, pitch: surface.pitch, format: rt_storage_format(ci.format), msaa: surface.msaa }
        };
        self.begin()?;
        self.end_pass();
        self.render_target(src_key)?;
        self.flush_tracked_pass();
        self.rt_sync(src_key, r.rect.3.max(0) as u32)?;
        let (image, format, iw, ih, samples) = {
            let rt = self.render_target(src_key)?;
            (rt.image, rt.format, rt.width, rt.height, rt.samples)
        };
        self.stats.resolves += 1;
        self.frame_stats.resolves += 1;
        let (x0, y0, x1, y1) = r.rect;
        let (w, h) = ((x1 - x0).max(0) as u32, (y1 - y0).max(0) as u32);
        let depth = src_key.is_depth();
        // Depth goes out as its 32-bit EDRAM word, whatever the 32 bpp destination format.
        let log_bpp = if depth {
            (resolve::dest_bpp(r.dest.format) == Some(4)).then_some(2)
        } else {
            // 8/16 bpp words are shared by neighbouring texels: linear rows must start on a word.
            host_shaders::resolve_cs_log_bpp(r.dest.format).filter(|&l| l >= 2 || !r.dest.linear || (r.dest_pitch << l) % 4 == 0)
        };
        let copy = r.control.command != 3 && resolve::dest_bpp(r.dest.format).is_some() && (!depth || (log_bpp.is_some() && self.resolve_cs.is_some()));
        if r.control.command != 3 && depth && !copy {
            self.log_once(format!("depth resolve to format {} not copied (needs the compute path, 32 bpp)", r.dest.format));
        }
        if gaps_on() && r.control.command != 3 {
            if matches!(r.dest.format, texture::fmt::K_16_16 | texture::fmt::K_16_16_16_16) {
                self.gap("16-bit fixed resolve destination (unorm)", || {
                    format!("format {}, exp bias {}, to {:08x} pitch {}, from target {src_key:?}", r.dest.format, r.dest.exp_bias, r.dest_base, r.dest_pitch)
                });
            }
            if !self.scale.is_one() && resolve::dest_bpp(r.dest.format).is_some_and(|b| b < 4) {
                self.gap("8/16 bpp resolve at a resolution scale (no scaled surface)", || format!("format {}, {}x{}", r.dest.format, r.dest_pitch, r.dest_height));
            }
        }
        if r.control.command != 3 && resolve::dest_bpp(r.dest.format).is_none() {
            self.log_once(format!("resolve destination format {} not supported", r.dest.format));
        }
        let (sx, sy) = (x0, y0);
        if copy && w > 0 && h > 0 && sx >= 0 && sy >= 0 && self.resolve_cs.is_some() && log_bpp.is_some() {
            // Clipped to the source image and the destination surface.
            let w = w.min(iw.saturating_sub(sx as u32)).min(r.dest_pitch.saturating_sub(x0 as u32));
            let h = h.min(ih.saturating_sub(sy as u32)).min(if r.dest_height != 0 { r.dest_height.saturating_sub(y0 as u32) } else { u32::MAX });
            let log_bpp = log_bpp.unwrap();
            let sample_mask = resolve_sample_mask(samples, r.control.sample_select, depth);
            let params = ResolveParams {
                src: [sx, sy],
                dst: [x0 as u32, y0 as u32],
                size: [w, h],
                dest_word: (r.dest_base & 0x1FFF_FFFF) / 4,
                pitch: r.dest_pitch,
                tiled: (!r.dest.linear) as u32,
                endian: r.dest.endian & 3,
                format: if depth { src_key.format & 1 } else { r.dest.format },
                swap: r.dest.swap as u32,
                scale: 2f32.powi(r.dest.exp_bias),
                log_bpp,
                samples: sample_mask,
                res: self.rts[&src_key].scale.y,
                res_x: self.rts[&src_key].scale.x(),
                convert: 0,
                point: 0,
                pad: 0,
            };
            // The destination span in the shadow: what the dispatch won't
            // overwrite comes from guest memory first (unless a resolve this
            // frame left it there), then the span goes back whole.
            let height = if r.dest_height != 0 { r.dest_height } else { y0 as u32 + h };
            let (start, end, keep) =
                resolve::dest_span(r.dest_base & 0x1FFF_FFFF, r.dest_pitch, height, !r.dest.linear, 1 << log_bpp, (x0 as u32, y0 as u32, w, h));
            let end = end.min(device::PHYSICAL_SIZE as u32);
            let shadow = self.resolve_cs.as_ref().unwrap().shadow;
            let known = self.shadow_valid.iter().any(|&(s, e)| s <= start && end <= e) || self.lazy_covers(start, end);
            if !known {
                // Guest memory is read below: bring it up to date.
                self.materialize(start, end, lazy::Reader::PartialResolve)?;
            }
            let regions: Vec<vk::BufferCopy> = keep
                .iter()
                .filter(|_| !known)
                .filter(|&&(s, e)| e.min(end) > s)
                .map(|&(s, e)| vk::BufferCopy { src_offset: s as u64, dst_offset: s as u64, size: (e.min(end) - s) as u64 })
                .collect();
            if !regions.is_empty() {
                self.mark(passes::Label::Readback);
                unsafe { self.gpu.device.cmd_copy_buffer(self.cmd, self.physical, shadow, &regions) };
                self.dirty = true;
                self.barrier();
            }
            let scaled = !self.rts[&src_key].scale.is_one() && log_bpp >= 2 && watch::enabled();
            let mut one = params;
            one.point = (scaled && !resolve_average()) as u32;
            self.dispatch_resolve(&one, shadow, src_key, depth, samples)?;
            if !self.rts[&src_key].scale.is_one() {
                self.scaled_resolve(&params, start, end, height, src_key, depth, samples)?;
            }
            watch::mark_written(start, end);
            if !self.keep_lazy(start, end) {
                self.copy_to_guest(shadow, &[vk::BufferCopy { src_offset: start as u64, dst_offset: start as u64, size: (end - start) as u64 }]);
                self.pending.push((start, end, self.submitted + 1));
            }
            if !known {
                self.shadow_valid.push((start, end));
            }
            self.resolve_src.insert(r.dest_base & 0x1FFF_FFFF, src_key);
            self.resolve_gen += 1;
            self.resolved.push((start, end, self.resolve_gen));
            self.tex_memo_resolved(start, end);
        } else if copy && !depth && samples > 1 {
            // vkCmdCopyImageToBuffer can't read a multisampled image (the
            // compute path takes every format the readback would, except
            // unaligned linear 8/16 bpp rows).
            self.log_once(format!("resolve of a multisampled target to format {} (linear {}) not copied", r.dest.format, r.dest.linear));
        } else if copy && !depth && w > 0 && h > 0 && sx >= 0 && sy >= 0 {
            let w = w.min(iw.saturating_sub(sx as u32));
            let h = h.min(ih.saturating_sub(sy as u32));
            let q = self.rts[&src_key].scale;
            let bpp = format_bytes(format) as u64;
            let (hx0, hx1) = q.cols(sx, sx + w as i32);
            let size = (hx1 - hx0) as u64 * q.h(h) as u64 * bpp;
            let offset = match self.readback.alloc(size, 16) {
                Some(o) => o,
                None => {
                    self.submit(true)?;
                    self.begin()?;
                    self.end_pass();
                    self.readback.alloc(size, 16).ok_or_else(|| anyhow!("resolve of {size} bytes doesn't fit the readback buffer"))?
                }
            };
            let region = vk::BufferImageCopy::default()
                .buffer_offset(offset)
                .image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1))
                .image_offset(vk::Offset3D { x: hx0, y: sy * q.y as i32, z: 0 })
                .image_extent(vk::Extent3D { width: (hx1 - hx0) as u32, height: q.h(h), depth: 1 });
            self.mark(passes::Label::Readback);
            unsafe { self.gpu.device.cmd_copy_image_to_buffer(self.cmd, image, vk::ImageLayout::GENERAL, self.readback.buffer, &[region]) };
            let mut rr = r;
            rr.rect = (x0, y0, x0 + w as i32, y0 + h as i32);
            self.readbacks.push(Readback { resolve: rr, offset, width: w, height: h, format, scale: q });
            let start = r.dest_base & 0x1FFF_FFFF;
            let bpp = resolve::dest_bpp(r.dest.format).unwrap_or(4);
            let height = if r.dest_height != 0 { r.dest_height } else { y0 as u32 + h };
            let (_, end, _) = resolve::dest_span(start, r.dest_pitch.max(1), height.max(1), !r.dest.linear, bpp, (x0 as u32, y0 as u32, w, h));
            self.resolve_src.insert(r.dest_base & 0x1FFF_FFFF, src_key);
            self.resolve_gen += 1;
            self.resolved.push((start, end, self.resolve_gen));
            self.tex_memo_resolved(start, end);
            watch::mark_written(start, end);
            self.barrier();
        }
        if self.tracing() {
            let bias = if depth { 0 } else { ColorInfo::decode(regs[regs::COLOR_INFO[r.control.src_select as usize & 3] as usize]).exp_bias };
            self.trace_resolve(&r, src_key, bias, image, format, (iw, ih));
        }
        // Clears after the copy, over the resolve rectangle in the source
        // (EDRAM) coordinates: the rest of the target keeps its contents.
        if r.control.color_clear || r.control.depth_clear {
            let rect = (sx, sy, w, h);
            if r.control.color_clear && r.control.src_select < 4 {
                let ci = ColorInfo::decode(regs[regs::COLOR_INFO[r.control.src_select as usize] as usize]);
                let key = RtKey { base: ci.base, pitch: surface.pitch, format: rt_storage_format(ci.format), msaa: surface.msaa };
                let c = clear_color(key.format, regs[regs::RB_COLOR_CLEAR as usize], regs[regs::RB_COLOR_CLEAR_LO as usize]);
                self.clear_rect(key, rect, vk::ClearValue { color: c })?;
            }
            if r.control.depth_clear {
                let di = DepthInfo::decode(regs[regs::RB_DEPTH_INFO as usize]);
                let key = RtKey { base: di.base, pitch: surface.pitch, format: 0x100 | di.format, msaa: surface.msaa };
                let v = regs[regs::RB_DEPTH_CLEAR as usize];
                let depth = if di.format == 0 { (v >> 8) as f32 / 16_777_215.0 } else { texture::float24_to_f32(v >> 8) };
                self.clear_rect(key, rect, vk::ClearValue { depth_stencil: vk::ClearDepthStencilValue { depth, stencil: v & 0xFF } })?;
            }
        }
        Ok(true)
    }

    /// Runs the resolve shader for `p` from target `src_key` into `dest`
    /// (the shadow, or a scaled surface).
    fn dispatch_resolve(&mut self, p: &ResolveParams, dest: vk::Buffer, src_key: RtKey, depth: bool, samples: u32) -> Result<()> {
        self.dispatch_resolve_to(p, dest, None, src_key, depth, samples)
    }

    /// `dispatch_resolve`, also (depth) or only (colour) into a texture's
    /// storage view `image` (a scaled resolve, `scaled.rs`).
    fn dispatch_resolve_to(&mut self, p: &ResolveParams, dest: vk::Buffer, image: Option<vk::ImageView>, src_key: RtKey, depth: bool, samples: u32) -> Result<()> {
        let bytes = unsafe { std::slice::from_raw_parts(p as *const _ as *const u8, std::mem::size_of::<ResolveParams>()) };
        self.ensure_ring(bytes.len() as u64 + self.ubo_align)?;
        self.begin()?;
        self.end_pass();
        let off = self.ring.alloc(bytes.len() as u64, self.ubo_align).unwrap();
        self.ring.write(off, bytes);
        let (view, stencil_view) = {
            let rt = &self.rts[&src_key];
            if depth { (rt.depth_view, rt.stencil_view) } else { (rt.view, vk::ImageView::null()) }
        };
        let (set_layout, pipeline, playout) = {
            let c = self.resolve_cs.as_ref().unwrap();
            let ms = samples > 1;
            match (depth, ms) {
                _ if image.is_some() && depth => (c.depth_image_set_layout, c.depth_image_pipelines[ms as usize], c.depth_image_layout),
                _ if image.is_some() => (c.image_set_layout, c.image_pipelines[2 * ms as usize + (p.log_bpp == 3) as usize], c.image_layout),
                (true, false) => (c.depth_set_layout, c.depth_pipeline, c.depth_layout),
                (true, true) => (c.depth_set_layout, c.depth_ms_pipeline, c.depth_layout),
                (false, false) => (c.set_layout, c.pipeline, c.layout),
                (false, true) => (c.set_layout, c.ms_pipeline, c.layout),
            }
        };
        let set = self.alloc_set(set_layout)?;
        self.mark(passes::Label::Resolve { pitch: src_key.pitch, format: src_key.format, msaa: src_key.msaa, w: p.size[0], h: p.size[1] });
        let d = &self.gpu.device;
        let buf = [vk::DescriptorBufferInfo { buffer: dest, offset: 0, range: vk::WHOLE_SIZE }];
        let img = [vk::DescriptorImageInfo { sampler: vk::Sampler::null(), image_view: view, image_layout: vk::ImageLayout::GENERAL }];
        let stencil = [vk::DescriptorImageInfo { sampler: vk::Sampler::null(), image_view: stencil_view, image_layout: vk::ImageLayout::GENERAL }];
        let ubo = [vk::DescriptorBufferInfo { buffer: self.ring.buffer, offset: off, range: bytes.len() as u64 }];
        let mut writes = vec![
            vk::WriteDescriptorSet::default().dst_set(set).dst_binding(0).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&buf),
            vk::WriteDescriptorSet::default().dst_set(set).dst_binding(1).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&img),
            vk::WriteDescriptorSet::default().dst_set(set).dst_binding(2).descriptor_type(vk::DescriptorType::UNIFORM_BUFFER).buffer_info(&ubo),
        ];
        if depth {
            writes.push(vk::WriteDescriptorSet::default().dst_set(set).dst_binding(3).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&stencil));
        }
        let out = [vk::DescriptorImageInfo { sampler: vk::Sampler::null(), image_view: image.unwrap_or_default(), image_layout: vk::ImageLayout::GENERAL }];
        if image.is_some() {
            writes.push(vk::WriteDescriptorSet::default().dst_set(set).dst_binding(4).descriptor_type(vk::DescriptorType::STORAGE_IMAGE).image_info(&out));
        }
        let (w, h, x0, log_bpp) = (p.size[0], p.size[1], p.dst[0], p.log_bpp);
        unsafe {
            d.update_descriptor_sets(&writes, &[]);
            d.cmd_bind_pipeline(self.cmd, vk::PipelineBindPoint::COMPUTE, pipeline);
            d.cmd_bind_descriptor_sets(self.cmd, vk::PipelineBindPoint::COMPUTE, playout, 0, &[set], &[]);
            // 8/16 bpp: one invocation per word of 4 or 2 texels.
            let groups_x = if log_bpp >= 2 { w.div_ceil(8) } else { ((x0 % (4 >> log_bpp)) + w).div_ceil(4 >> log_bpp).div_ceil(8) };
            d.cmd_dispatch(self.cmd, groups_x, h.div_ceil(8), 1);
        }
        self.dirty = true;
        self.barrier();
        Ok(())
    }

    /// Clears `rect` (x, y, w, h in pixels) of a target, bringing the rest
    /// of its rows up to date first (a partial write).
    fn clear_rect(&mut self, key: RtKey, rect: (i32, i32, u32, u32), value: vk::ClearValue) -> Result<()> {
        let (iw, ih) = {
            let rt = self.render_target(key)?;
            (rt.width, rt.height)
        };
        let (x0, y0) = (rect.0.clamp(0, iw as i32) as u32, rect.1.clamp(0, ih as i32) as u32);
        let x1 = (rect.0 + rect.2 as i32).clamp(x0 as i32, iw as i32) as u32;
        let y1 = (rect.1 + rect.3 as i32).clamp(y0 as i32, ih as i32) as u32;
        if x1 <= x0 || y1 <= y0 {
            return Ok(());
        }
        self.begin()?;
        self.end_pass();
        self.rt_sync(key, y1)?;
        self.rt_written(key, y1);
        let rt = &self.rts[&key];
        let q = rt.scale;
        let (hx0, hx1) = q.cols(x0 as i32, x1 as i32);
        let area = vk::Rect2D { offset: vk::Offset2D { x: hx0, y: (y0 * q.y) as i32 }, extent: vk::Extent2D { width: (hx1 - hx0) as u32, height: (y1 - y0) * q.y } };
        let attachment = vk::RenderingAttachmentInfo::default()
            .image_view(rt.view)
            .image_layout(vk::ImageLayout::GENERAL)
            .load_op(vk::AttachmentLoadOp::LOAD)
            .store_op(vk::AttachmentStoreOp::STORE);
        let colors = [attachment];
        let mut info = vk::RenderingInfo::default().render_area(area).layer_count(1);
        let aspect = if key.is_depth() {
            info = info.depth_attachment(&attachment).stencil_attachment(&attachment);
            vk::ImageAspectFlags::DEPTH | vk::ImageAspectFlags::STENCIL
        } else {
            info = info.color_attachments(&colors);
            vk::ImageAspectFlags::COLOR
        };
        let clear = [vk::ClearAttachment { aspect_mask: aspect, color_attachment: 0, clear_value: value }];
        let rects = [vk::ClearRect { rect: area, base_array_layer: 0, layer_count: 1 }];
        self.mark(passes::Label::Clear);
        unsafe {
            let d = &self.gpu.device;
            d.cmd_begin_rendering(self.cmd, &info);
            d.cmd_clear_attachments(self.cmd, &clear, &rects);
            d.cmd_end_rendering(self.cmd);
        }
        self.barrier();
        Ok(())
    }
}

impl Backend for Renderer {
    fn gpu_pending(&self) -> u64 {
        self.submitted - self.completed().min(self.submitted)
    }

    fn draw(&mut self, regs: &[u32], gens: crate::gpu::cp::ConstGens, shaders: &ShaderState, packet: &draw::DrawPacket) -> bool {
        // Clock reads per draw only with ITC_RENDER_TIMERS (~5% of the CP).
        let t0 = fine_timers().then(std::time::Instant::now);
        self.draw_gens = gens;
        self.feed_gpu();
        let r = self.try_draw(regs, shaders, packet);
        if let Some(t0) = t0 {
            self.frame_stats.us_draw += t0.elapsed().as_micros() as u64;
        }
        let pt = (packet.initiator.prim_type & 31) as usize;
        self.prims[pt][0] += 1;
        if matches!(r, Ok(true)) {
            self.prims[pt][1] += 1;
        }
        match r {
            Ok(drawn) => drawn,
            Err(e) => {
                self.log_once(format!("draw failed: {e:#}"));
                self.stats.skipped_other += 1;
                self.frame_stats.skipped_other += 1;
                false
            }
        }
    }

    fn resolve(&mut self, regs: &[u32]) -> bool {
        let t0 = std::time::Instant::now();
        let r = self.try_resolve(regs);
        self.frame_stats.us_resolve += t0.elapsed().as_micros() as u64;
        match r {
            Ok(done) => done,
            Err(e) => {
                self.log_once(format!("resolve failed: {e:#}"));
                false
            }
        }
    }

    fn flush(&mut self) {
        if let Err(e) = self.submit(true) {
            self.log_once(format!("submit failed: {e:#}"));
            self.recording = false;
            self.readbacks.clear();
            self.readback.head = 0;
        }
    }

    fn kick(&mut self) {
        if let Err(e) = self.submit(false) {
            self.log_once(format!("submit failed: {e:#}"));
            self.recording = false;
            self.readbacks.clear();
            self.readback.head = 0;
        }
    }

    fn make_visible(&mut self, start: u32, end: u32) {
        if let Err(e) = self.materialize(start, end, lazy::Reader::Present) {
            self.log_once(format!("writing resolved memory failed: {e:#}"));
        }
    }

    fn present(&mut self, f: &FrontBuffer) -> Option<present::GpuFrame> {
        self.present_from_shadow(f).unwrap_or_else(|e| {
            self.log_once(format!("presenting on the GPU failed: {e:#}"));
            None
        })
    }

    fn serve_requests(&mut self) {
        if lazy::requested()
            && let Err(e) = self.serve_lazy_requests()
        {
            self.log_once(format!("writing resolved memory failed: {e:#}"));
        }
    }

    fn write_memory(&mut self, physical: u32, bytes: &[u8]) -> bool {
        if !self.imported {
            return false;
        }
        match self.record_memory_write(physical, bytes) {
            Ok(()) => true,
            Err(e) => {
                self.log_once(format!("fence write failed: {e:#}"));
                false
            }
        }
    }

    fn end_frame(&mut self, frame: u64) {
        if let Some(t) = self.pass_timer.as_mut() {
            t.frame(frame);
        }
        if let Some(o) = &self.optimizer {
            for (key, p) in o.take() {
                if let Some(old) = self.pipelines.insert(key, p) {
                    self.replaced.push((self.submitted + 1, old));
                }
                self.generic.remove(&key);
                // The memo may hold the pipeline replaced.
                self.pipeline_memo = None;
                self.stats.optimised += 1;
            }
        }
        self.save_pipeline_cache(false);
        if frame % 600 == 0
            && let Some(c) = &self.index_cache
        {
            tracing::info!("[vk] index cache: {} hits ({} indices), {} built, {} uncached, {} flushes; {} draws not looked up ({} indices)", c.hits, c.hit_indices, c.misses, c.uncached, c.flushes, c.skipped, c.skipped_indices);
        }
        if hazards::on() {
            self.hazard_frame(frame - 1);
        }
        self.frame = frame;
        let s = std::mem::take(&mut self.frame_stats);
        // Overlay hook: the stats panel's draw counters, VRAM, Vulkan version.
        crate::overlay::vk::renderer_frame(&self.gpu.instance, self.gpu._physical, s.drawn, s.resolves, self.pipelines.len(), self.textures.len());
        let line = format!(
            "frame {frame}: {} drawn, {} skipped (shader {}, other {}), {} no-op, {} resolves, {} pipelines, {} textures uploaded ({} on the GPU, {} scaled, {} hashed), {} resolved into textures; {} submits, {} GPU fences, {} waits ({} for textures); ms: draws {:.1} (textures {:.1}: hash {:.1}, untile {:.1}) resolves {:.1} submits {:.1} waits {:.1}; of draws: sync {:.1} idx {:.1} consts {:.1} set1 {:.1} record {:.1}; watch: {} clean, protect {:.2} ms, faults {}; {} set1 writes; texture memo {} hits, {} lookups; blocks uploaded {:?}; gpu {:.1}",
            s.drawn,
            s.skipped_shader + s.skipped_other,
            s.skipped_shader,
            s.skipped_other,
            s.noop,
            s.resolves,
            s.pipelines,
            s.textures_uploaded,
            s.textures_gpu,
            s.textures_scaled,
            s.textures_hashed,
            s.resolves_to_image,
            s.submits,
            s.fences,
            s.waits,
            s.texture_waits,
            s.us_draw as f64 / 1000.0,
            s.us_texture as f64 / 1000.0,
            s.us_hash as f64 / 1000.0,
            s.us_untile as f64 / 1000.0,
            s.us_resolve as f64 / 1000.0,
            s.us_submit as f64 / 1000.0,
            s.us_wait as f64 / 1000.0,
            s.ns_sync as f64 / 1e6,
            s.ns_index as f64 / 1e6,
            s.ns_consts as f64 / 1e6,
            s.ns_set1 as f64 / 1e6,
            s.ns_record as f64 / 1e6,
            s.textures_clean,
            s.ns_protect as f64 / 1e6,
            watch::FAULTS.load(std::sync::atomic::Ordering::Relaxed) - self.faults_seen,
            s.set1_writes,
            s.tex_memo_hits,
            s.tex_lookups,
            s.block_uploads,
            (self.overlay_timer.as_ref().map_or(0, |t| t.busy_ns) - self.gpu_ns_seen) as f64 / 1e6,
        );
        self.gpu_ns_seen = self.overlay_timer.as_ref().map_or(0, |t| t.busy_ns);
        self.faults_seen = watch::FAULTS.load(std::sync::atomic::Ordering::Relaxed);
        if frame <= 5 || frame % 150 == 0 {
            tracing::info!("[vk] {line}");
        } else {
            tracing::debug!("[vk] {line}");
        }
        // Every texture is checked again next frame anyway.
        self.resolved.clear();
        self.shadow_valid.clear();
        self.reclaim_scaled();
        // Overlay hook: Settings > MSAA, applied between frames.
        msaa_switch_schedule(frame);
        let want = self.msaa_capable && msaa_wanted();
        if want != self.msaa {
            if let Err(e) = self.switch_msaa(want) {
                self.log_once(format!("MSAA switch failed: {e:#}"));
            }
        }
        detail_switch_schedule(frame);
        let detail = detail_wanted();
        if detail != self.detail {
            tracing::info!("[vk] shadows at most {}x, reflections at most {}x (frame {frame})", detail.0.min(MAX_SCALE), detail.1.min(MAX_SCALE));
            self.detail = detail;
            if let Err(e) = self.rescale_targets() {
                self.log_once(format!("Shadows/Reflections switch failed: {e:#}"));
            }
        }
        let surfaces = crate::d3d::SURFACE_GEN.load(std::sync::atomic::Ordering::Acquire);
        if surfaces != self.surface_gen {
            self.surface_gen = surfaces;
            if let Err(e) = self.grow_targets() {
                self.log_once(format!("growing render targets failed: {e:#}"));
            }
        }
        res_switch_schedule(frame);
        let want = Scale::new(res_wanted(), wide_wanted());
        if want != self.scale {
            if let Err(e) = self.switch_scale(want) {
                self.log_once(format!("scale switch failed: {e:#}"));
            }
        }
    }

    fn summary(&self) -> String {
        let mut line = self.stats_line();
        let prims: Vec<String> =
            self.prims.iter().enumerate().filter(|(_, c)| c[0] != 0).map(|(i, c)| format!("{i:#x}: {}/{}", c[1], c[0])).collect();
        line += &format!("; primitives (drawn/all): {}", prims.join(", "));
        if !self.overlap_pairs.is_empty() {
            let mut pairs: Vec<_> = self.overlap_pairs.iter().collect();
            pairs.sort_by_key(|p| std::cmp::Reverse(*p.1));
            for ((k, o), n) in pairs.iter().take(12) {
                line += &format!("\n    overlap x{n}: {k:X?} over {o:X?}");
            }
        }
        line
    }
}

impl Renderer {
    pub fn stats_line(&self) -> String {
        let s = self.stats;
        let [[vm, vh], [pm, ph]] = self.pack_used;
        let gaps = if self.gaps.is_empty() { String::new() } else { format!("; gaps hit: {:?}", self.gaps) };
        let pack = if self.pack.is_some() { format!("; shader pack had {vh} of {} vertex and {ph} of {} pixel shaders drawn", vh + vm, ph + pm) } else { String::new() };
        format!(
            "{} drawn, {} skipped for shaders, {} skipped otherwise, {} no-op, {} resolves, {} pipelines ({} optimised in the background, {} drawn with a generic vertex part first), {} texture uploads, {} submits; {} shaders translated, {} failed; EDRAM overlaps: {} copied, {} converted, {} not converted ({} checks, {} ms){pack}{gaps}",
            s.drawn,
            s.skipped_shader,
            s.skipped_other,
            s.noop,
            s.resolves,
            s.pipelines,
            s.optimised,
            s.generic,
            s.textures_uploaded,
            s.submits,
            self.translations.translated,
            self.translations.failed,
            self.overlaps_copied,
            self.overlaps_converted,
            self.overlaps_unconverted,
            self.sync_calls,
            self.sync_ns / 1_000_000
        )
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        if let Some(mut b) = self.prebuild.take() {
            b.finish(&self.gpu.device);
            self.pipeline_cache_dirty = true;
        }
        if let Some(mut p) = self.pack.take() {
            p.finish();
            self.pipeline_cache_dirty = true;
        }
        let late = self.optimizer.as_mut().map(|o| o.finish()).unwrap_or_default();
        self.save_pipeline_cache(true);
        if let Some(t) = self.pipeline_cache_saving.take() {
            let _ = t.join();
        }
        unsafe {
            let d = &self.gpu.device;
            let _ = d.device_wait_idle();
            if let Some(t) = self.overlay_timer.take() {
                t.destroy(d); // overlay hook
            }
            if let Some(t) = self.pass_timer.take() {
                t.destroy(d);
            }
            for (_, p) in self.pipelines.drain().chain(late) {
                d.destroy_pipeline(p, None);
            }
            for (_, p) in self.replaced.drain(..) {
                d.destroy_pipeline(p, None);
            }
            if let Some(l) = self.libraries.take() {
                l.destroy();
            }
            for (_, m) in self.modules.drain() {
                d.destroy_shader_module(m, None);
            }
            for m in self.test_modules.take().into_iter().flatten() {
                d.destroy_shader_module(m, None);
            }
            d.destroy_shader_module(self.gs, None);
            for (_, sf) in self.scaled.drain() {
                d.destroy_buffer(sf.buffer, None);
                d.free_memory(sf.memory(), None);
            }
            for (_, b, m) in self.scaled_dead.drain(..) {
                d.destroy_buffer(b, None);
                d.free_memory(m, None);
            }
            if let Some(c) = self.index_cache.take() {
                c.destroy(d);
            }
            if let Some(c) = self.resolve_cs.take() {
                d.destroy_pipeline(c.pipeline, None);
                d.destroy_shader_module(c.module, None);
                d.destroy_pipeline_layout(c.layout, None);
                d.destroy_descriptor_set_layout(c.set_layout, None);
                d.destroy_buffer(c.shadow, None);
                d.free_memory(c.shadow_memory, None);
                d.destroy_pipeline(c.untile_pipeline, None);
                for (p, m) in c.store_pipelines.into_iter().zip(c.store_modules) {
                    d.destroy_pipeline(p, None);
                    d.destroy_shader_module(m, None);
                }
                d.destroy_pipeline_layout(c.store_layout, None);
                d.destroy_descriptor_set_layout(c.store_set_layout, None);
                for (p, m) in c.image_pipelines.into_iter().zip(c.image_modules).chain(c.depth_image_pipelines.into_iter().zip(c.depth_image_modules)) {
                    d.destroy_pipeline(p, None);
                    d.destroy_shader_module(m, None);
                }
                d.destroy_pipeline_layout(c.image_layout, None);
                d.destroy_descriptor_set_layout(c.image_set_layout, None);
                d.destroy_pipeline_layout(c.depth_image_layout, None);
                d.destroy_descriptor_set_layout(c.depth_image_set_layout, None);
                for (p, m) in [(c.ms_pipeline, c.ms_module), (c.depth_ms_pipeline, c.depth_ms_module)] {
                    d.destroy_pipeline(p, None);
                    d.destroy_shader_module(m, None);
                }
                d.destroy_pipeline(c.depth_pipeline, None);
                d.destroy_shader_module(c.depth_module, None);
                d.destroy_pipeline_layout(c.depth_layout, None);
                d.destroy_descriptor_set_layout(c.depth_set_layout, None);
                d.destroy_shader_module(c.untile_module, None);
                d.destroy_pipeline_layout(c.untile_layout, None);
                d.destroy_descriptor_set_layout(c.untile_set_layout, None);
                d.destroy_buffer(c.scratch, None);
                d.free_memory(c.scratch_memory, None);
            }
            if let Some(mut t) = self.transfer.take() {
                t.destroy(d);
            }
            for (_, rt) in self.rts.drain() {
                for v in [rt.view, rt.srgb_view, rt.depth_view, rt.stencil_view] {
                    if v != vk::ImageView::null() {
                        d.destroy_image_view(v, None);
                    }
                }
                d.destroy_image(rt.image, None);
                d.free_memory(rt.memory, None);
            }
            for (_, t) in self.textures.drain() {
                for (_, v) in t.views {
                    d.destroy_image_view(v, None);
                }
                d.destroy_image(t.image, None);
                d.free_memory(t.memory, None);
            }
            self.tex_arena.free(d);
            for (img, mem, view) in self.dummy {
                d.destroy_image_view(view, None);
                d.destroy_image(img, None);
                d.free_memory(mem, None);
            }
            for (_, s) in self.samplers.drain() {
                d.destroy_sampler(s, None);
            }
            d.destroy_sampler(self.dummy_sampler, None);
            for b in self.in_flight.drain(..) {
                self.batch_pools.extend(b.pools);
            }
            for p in self.batch_pools.drain(..).chain(self.free_pools.drain(..)).chain(self.set1_pools.drain(..)) {
                d.destroy_descriptor_pool(p, None);
            }
            d.destroy_descriptor_pool(self.static_pool, None);
            d.destroy_pipeline_layout(self.layout, None);
            d.destroy_descriptor_set_layout(self.set0_layout, None);
            d.destroy_descriptor_set_layout(self.set1_layout, None);
            for r in [&self.ring, &self.readback] {
                d.destroy_buffer(r.buffer, None);
                d.free_memory(r.memory, None);
            }
            d.destroy_buffer(self.physical, None);
            d.free_memory(self.physical_memory, None);
            d.destroy_semaphore(self.timeline, None);
            d.destroy_command_pool(self.cmd_pool, None);
        }
    }
}

/// ITC_RENDER_TIMERS=1: the frame line splits draw time into indices,
/// constants, set 1 and recording (off by default: ~0.5 ms of clock reads a
/// race frame).
/// A level's row in the untile output, in blocks: whole words (blocks of
/// 1 or 2 bytes are packed 4 or 2 to a word).
fn untile_row_blocks(level: &texture::Level, bpb: u32) -> u32 {
    level.width_blocks.next_multiple_of((4 / bpb).max(1))
}

/// A level slice's bytes in the untile output (256-aligned).
fn untile_bytes(level: &texture::Level, bpb: u32) -> u64 {
    (untile_row_blocks(level, bpb) as u64 * level.height_blocks as u64 * bpb as u64).next_multiple_of(256)
}

/// `ITC_UNTILE_SMALL=0`: textures with 1 or 2 bytes a block are untiled on
/// the CPU, not by the untile shader.
fn untile_small_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ITC_UNTILE_SMALL").map_or(true, |v| v != "0"))
}

/// Pushes a draw's textures as set 1 (`bindings`: binding, view, sampler).
fn push_textures(push: &ash::khr::push_descriptor::Device, cmd: vk::CommandBuffer, layout: vk::PipelineLayout, bindings: &[(u32, vk::ImageView, vk::Sampler)]) {
    let mut infos = [[vk::DescriptorImageInfo::default()]; TEX_BINDINGS as usize];
    let mut writes = [vk::WriteDescriptorSet::default(); TEX_BINDINGS as usize];
    let n = bindings.len().min(TEX_BINDINGS as usize);
    for (i, &(_, v, s)) in bindings[..n].iter().enumerate() {
        infos[i] = [vk::DescriptorImageInfo { sampler: s, image_view: v, image_layout: vk::ImageLayout::GENERAL }];
    }
    for (i, &(b, _, _)) in bindings[..n].iter().enumerate() {
        writes[i] = vk::WriteDescriptorSet::default().dst_binding(b).descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER).image_info(&infos[i]);
    }
    if n > 0 {
        unsafe { push.cmd_push_descriptor_set(cmd, vk::PipelineBindPoint::GRAPHICS, layout, xenos::binding::TEX_SET, &writes[..n]) };
    }
}

/// `ITC_TEX_TRACE=base,...` (hex, debug): logs once per frame which of
/// those texture bases draws fetched.
fn tex_trace(frame: u64, base: u32) {
    static BASES: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
    static SEEN: std::sync::Mutex<(u64, Vec<u32>)> = std::sync::Mutex::new((0, Vec::new()));
    let bases = BASES.get_or_init(|| std::env::var("ITC_TEX_TRACE").unwrap_or_default().split(',').filter_map(|v| u32::from_str_radix(v.trim(), 16).ok()).collect());
    if bases.is_empty() {
        return;
    }
    let mut g = SEEN.lock().unwrap();
    if g.0 != frame {
        if !g.1.is_empty() {
            tracing::info!("[tex-trace] frame {}: {:08X?}", g.0, g.1);
        }
        *g = (frame, Vec::new());
    }
    if bases.contains(&base) && !g.1.contains(&base) {
        g.1.push(base);
    }
}

/// Settings > Shadows: the shadow maps' targets (1024x1024 depth and colour)
/// and the 512x512 ones drawn with them, by EDRAM placement.
const SHADOW_TARGETS: [RtKey; 5] = [
    RtKey { base: 0, pitch: 0x410, format: 0x101, msaa: 0 },
    RtKey { base: 0x340, pitch: 0x410, format: 0x101, msaa: 0 },
    RtKey { base: 0, pitch: 0x410, format: 0, msaa: 0 },
    RtKey { base: 0, pitch: 0x230, format: 0, msaa: 0 },
    RtKey { base: 0xE0, pitch: 0x230, format: 0x101, msaa: 0 },
];
/// Settings > Reflections: the cars' reflection map (256x256 4X, 16-bit
/// float). Its depth target is the minimap's too, so it keeps the frame's
/// scale (a larger depth target is fine).
const REFLECTION_TARGETS: [RtKey; 1] = [RtKey { base: 0, pitch: 0x118, format: 3, msaa: 2 }];

static SHADOW_SETTING: AtomicU32 = AtomicU32::new(u32::MAX);
static REFLECTION_SETTING: AtomicU32 = AtomicU32::new(u32::MAX);

/// Settings > Shadows and Reflections: the most resolution scale of their
/// targets (`Detail::cap`), applied at the next frame boundary.
pub fn set_detail_settings(shadows: u32, reflections: u32) {
    SHADOW_SETTING.store(shadows, Ordering::Relaxed);
    REFLECTION_SETTING.store(reflections, Ordering::Relaxed);
}

/// `ITC_SHADOWS` / `ITC_REFLECTIONS` = low|medium|high win over the settings.
fn detail_env(name: &'static str) -> Option<u32> {
    let v = std::env::var(name).ok()?;
    match v.as_str() {
        "low" => Some(1),
        "medium" => Some(2),
        "high" => Some(u32::MAX),
        _ => None,
    }
}

fn detail_wanted() -> (u32, u32) {
    static ENV: std::sync::OnceLock<(Option<u32>, Option<u32>)> = std::sync::OnceLock::new();
    let (s, r) = *ENV.get_or_init(|| (detail_env("ITC_SHADOWS"), detail_env("ITC_REFLECTIONS")));
    (s.unwrap_or_else(|| SHADOW_SETTING.load(Ordering::Relaxed)), r.unwrap_or_else(|| REFLECTION_SETTING.load(Ordering::Relaxed)))
}

/// `ITC_DETAIL_SWITCH=frame:SR,...` (S and R each l, m or h): sets Shadows
/// and Reflections at those presented frames, as the overlay would (a test
/// hook for the live switch).
fn detail_switch_schedule(frame: u64) {
    static PLAN: std::sync::OnceLock<Vec<(u64, u32, u32)>> = std::sync::OnceLock::new();
    let plan = PLAN.get_or_init(|| {
        let cap = |c: char| match c {
            'l' => Some(1),
            'm' => Some(2),
            'h' => Some(u32::MAX),
            _ => None,
        };
        std::env::var("ITC_DETAIL_SWITCH")
            .unwrap_or_default()
            .split(',')
            .filter_map(|e| {
                let (f, v) = e.split_once(':')?;
                let mut c = v.chars();
                Some((f.parse().ok()?, cap(c.next()?)?, cap(c.next()?)?))
            })
            .collect()
    });
    if let Some(&(_, s, r)) = plan.iter().find(|(f, _, _)| *f == frame) {
        set_detail_settings(s, r);
    }
}

/// `ITC_TARGET_RES=pitch:msaa:base:format=res,...` (hex but res): those
/// render targets at resolution `res` (at most the frame's), the 21:9
/// widening as the rest. A test hook for per-target scales.
fn target_res_env() -> &'static [(RtKey, u32)] {
    static V: std::sync::OnceLock<Vec<(RtKey, u32)>> = std::sync::OnceLock::new();
    V.get_or_init(|| {
        let Ok(s) = std::env::var("ITC_TARGET_RES") else { return Vec::new() };
        s.split(',')
            .filter_map(|e| {
                let (k, r) = e.split_once('=')?;
                let f: Vec<u32> = k.split(':').map(|x| u32::from_str_radix(x, 16).ok()).collect::<Option<_>>()?;
                let [pitch, msaa, base, format] = f[..] else { return None };
                Some((RtKey { base, pitch, format, msaa }, r.parse().ok()?))
            })
            .collect()
    })
}

/// `ITC_RESOLVE_AVERAGE=1`: a scaled resolve's 1x copy averages the
/// scaled pixels under each texel (`ResolveParams::point`).
fn resolve_average() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ITC_RESOLVE_AVERAGE").is_ok_and(|v| v != "0"))
}

/// `ITC_SURFACE_SIZES=0`: with the mirror, render targets are as tall as
/// the EDRAM rows below their base (up to 4096), not as the game's surfaces.
fn surface_sizes_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ITC_SURFACE_SIZES").map_or(true, |v| v != "0"))
}

/// `ITC_TEXTURE_ARENA=0`: every texture gets an allocation of its own.
fn texture_arena_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ITC_TEXTURE_ARENA").map_or(true, |v| v != "0"))
}

/// `ITC_DIRECT_UNTILE=0`: textures the CPU wrote are untiled on the CPU,
/// not on the GPU from guest memory.
fn direct_untile_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ITC_DIRECT_UNTILE").map_or(true, |v| v != "0"))
}

/// `ITC_TEX_LOG=1`: a line per texture load (format, size, CPU convert,
/// image creation and upload recording times), for upload bursts.
fn tex_log() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ITC_TEX_LOG").is_ok_and(|v| v != "0"))
}

fn fine_timers() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ITC_RENDER_TIMERS").is_ok_and(|v| v != "0"))
}

/// Registers `range` as bytes (host order, little-endian).
fn reg_bytes(regs: &[u32], range: std::ops::Range<u32>) -> &[u8] {
    let w = &regs[range.start as usize..range.end as usize];
    unsafe { std::slice::from_raw_parts(w.as_ptr() as *const u8, w.len() * 4) }
}

pub fn create() -> Result<Box<Renderer>> {
    let r = Renderer::new().map(Box::new).context("creating the Vulkan renderer")?;
    // Texture checks only re-read textures whose pages were written.
    watch::install();
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_ranges_cover() {
        assert!(covers((0, 256), (10, 20)));
        assert!(covers((10, 20), (10, 20)));
        assert!(covers((30, 40), (0, 0)));
        assert!(!covers((10, 20), (9, 20)));
        assert!(!covers((10, 20), (10, 21)));
        assert!(!covers((0, 0), (5, 6)));
    }

    #[test]
    fn aliased_colour_formats_share_storage() {
        use regs::color_format::*;
        assert_eq!(rt_storage_format(K_8_8_8_8_GAMMA), K_8_8_8_8);
        assert_eq!(rt_storage_format(K_2_10_10_10_FLOAT_AS_16_16_16_16), K_2_10_10_10_FLOAT);
        assert_eq!(rt_storage_format(K_2_10_10_10_AS_10_10_10_10), K_2_10_10_10);
        assert_eq!(rt_storage_format(K_16_16_FLOAT), K_16_16_FLOAT);
        for f in 0..16 {
            // One host format per EDRAM storage format.
            assert_eq!(color_vk_format(rt_storage_format(f)), color_vk_format(f), "format {f}");
            assert!(!is_64bpp(rt_storage_format(f)) || is_64bpp(f));
        }
        assert!(!is_64bpp(K_2_10_10_10_FLOAT_AS_16_16_16_16));
    }

    /// The compute resolve against the CPU one (`resolve::write_rect`), for
    /// 8/16/32/64 bpp formats, tiled and linear, with a rectangle that starts
    /// and ends inside words: texels outside it keep their bytes; from 1x,
    /// 2x and 4x sources (averaged samples). Skipped without a Vulkan device.
    #[test]
    fn gpu_resolves_match_the_cpu() {
        use super::texture::fmt;
        use crate::gpu::tiling;
        use crate::heap;
        use crate::memory::physical;
        crate::memory::init().unwrap();
        let mut r = match Renderer::new() {
            Ok(r) if r.resolve_cs.is_some() && r.imported => r,
            _ => {
                eprintln!("no Vulkan renderer with host import: skipped");
                return;
            }
        };
        let mut regs = vec![0u32; 0x5003];
        let verts = heap::physical().alloc(64, 64);
        let rect = |x0: f32, y0: f32, x1: f32, y1: f32| {
            for (i, v) in [x0 - 0.5, y0 - 0.5, x1 - 0.5, y0 - 0.5, x1 - 0.5, y1 - 0.5].iter().enumerate() {
                tiling::gpu_store(verts + i as u32 * 4, 2, v.to_bits());
            }
        };
        regs[regs::SHADER_CONSTANT_FETCH_00_0 as usize] = physical(verts) | 3;
        regs[regs::SHADER_CONSTANT_FETCH_00_0 as usize + 1] = 6 << 2 | 2;
        regs[regs::PA_SU_VTX_CNTL as usize] = 4;
        regs[regs::RB_COLOR_INFO as usize] = 0; // k_8_8_8_8 at tile 0
        let clear = 0x80F0_4020u32;
        let rgba = [0, 1, 2, 3].map(|i| ((clear >> (8 * i)) & 0xFF) as f32 / 255.0);
        let size = 64 * 32 * 8;
        let (dest, expect) = (heap::physical().alloc(size, 0x1000), heap::physical().alloc(size, 0x1000));
        let formats = [
            fmt::K_8,
            fmt::K_8_8,
            fmt::K_5_6_5,
            fmt::K_1_5_5_5,
            fmt::K_4_4_4_4,
            fmt::K_16,
            fmt::K_16_FLOAT,
            fmt::K_8_8_8_8,
            fmt::K_2_10_10_10_FLOAT_EDRAM,
            fmt::K_10_11_11,
            fmt::K_11_11_10,
            fmt::K_16_16,
            fmt::K_16_16_16_16,
            fmt::K_16_16_16_16_FLOAT,
        ];
        // 1x, 2x (both samples) and 4x (all four) sources.
        for (msaa, select) in [(0, 0), (1, 4), (2, 6)] {
            // Fill the target: a null copy with a colour clear.
            regs[regs::RB_SURFACE_INFO as usize] = 64 | msaa << 16;
            regs[regs::RB_COPY_CONTROL as usize] = 3 << 20 | 1 << 8;
            regs[regs::RB_COLOR_CLEAR as usize] = clear;
            rect(0.0, 0.0, 64.0, 32.0);
            assert!(r.resolve(&regs));
            for format in formats {
                for (linear, endian, swap) in [(false, 2u32, false), (true, 1, true), (false, 3, true)] {
                    for i in 0..size {
                        let b = (i * 7 + format) as u8;
                        unsafe {
                            crate::memory::slice_mut(dest, size as usize)[i as usize] = b;
                            crate::memory::slice_mut(expect, size as usize)[i as usize] = b;
                        }
                    }
                    regs[regs::RB_COPY_CONTROL as usize] = 1 << 20 | select << 4;
                    regs[regs::RB_COPY_DEST_PITCH as usize] = 32 << 16 | 64;
                    regs[regs::RB_COPY_DEST_INFO as usize] = (swap as u32) << 24 | format << 7 | (linear as u32) << 3 | endian;
                    rect(3.0, 1.0, 41.0, 22.0);
                    regs[regs::RB_COPY_DEST_BASE as usize] = physical(expect);
                    let cpu = resolve::decode(&regs).unwrap();
                    assert_eq!(resolve::write_rect(&cpu, |_, _| rgba), 38 * 21);
                    regs[regs::RB_COPY_DEST_BASE as usize] = physical(dest);
                    assert!(r.resolve(&regs));
                    r.flush();
                    // The CPU rewrites the destination next: forget the shadow.
                    r.end_frame(1);
                    let (got, want) = unsafe { (crate::memory::slice(dest, size as usize), crate::memory::slice(expect, size as usize)) };
                    let bad = got.iter().zip(want).position(|(a, b)| a != b);
                    assert!(bad.is_none(), "msaa {msaa} format {format} linear {linear} endian {endian}: first difference at byte {:?}", bad);
                }
            }
        }
        heap::physical().free(dest);
        heap::physical().free(expect);
        heap::physical().free(verts);
    }

    /// The untile shader reading guest memory matches the CPU untile for
    /// 1, 2, 4, 8 and 16 bytes a block, tiled and linear, every endian
    /// mode, and widths whose rows don't fill whole words. Skipped without a
    /// Vulkan device that imports host memory.
    #[test]
    fn gpu_untile_matches_the_cpu() {
        use super::texture::fmt;
        use crate::heap;
        use crate::memory::physical;
        crate::memory::init().unwrap();
        let mut r = match Renderer::new() {
            Ok(r) if r.resolve_cs.is_some() && r.imported => r,
            _ => {
                eprintln!("no Vulkan renderer with host import: skipped");
                return;
            }
        };
        let size = 256 * 1024;
        let (src, dest) = (heap::physical().alloc(size, 0x1000), heap::physical().alloc(size, 0x1000));
        for format in [fmt::K_8, fmt::K_8_8, fmt::K_16, fmt::K_8_8_8_8, fmt::K_DXT1, fmt::K_DXT4_5] {
            for (w, h) in [(37, 19), (64, 32), (130, 7)] {
                for tiled in [true, false] {
                    for endian in 0..4 {
                        let mut t = TextureFetch::decode(&[0; 6]);
                        t.format = format;
                        t.tiled = tiled;
                        t.endian = endian;
                        t.base = physical(src);
                        (t.width, t.height, t.depth, t.dimension) = (w, h, 1, 1);
                        t.pitch = w.next_multiple_of(32);
                        (t.mip_min, t.mip_max, t.packed_mips) = (0, 0, false);
                        let layout = texture::layout(&t).unwrap();
                        let (level, info) = (layout.levels[0], layout.info);
                        assert!(r.gpu_untile_ok(&layout), "format {format}");
                        for i in 0..size {
                            unsafe { crate::memory::slice_mut(src, size as usize)[i as usize] = (i * 13 + i / 251 + format) as u8 };
                            unsafe { crate::memory::slice_mut(dest, size as usize)[i as usize] = 0xEE };
                        }
                        let (cpu, subs) = texture::convert(&t, &layout);
                        r.begin().unwrap();
                        r.end_pass();
                        r.barrier();
                        let (scratch, pipeline) = {
                            let c = r.resolve_cs.as_ref().unwrap();
                            (c.scratch, c.untile_pipeline)
                        };
                        unsafe { r.gpu.device.cmd_bind_pipeline(r.cmd, vk::PipelineBindPoint::COMPUTE, pipeline) };
                        let params = UntileParams {
                            src_word: level.address / 4,
                            pitch: level.pitch_blocks,
                            width: level.width_blocks,
                            height: level.height_blocks,
                            off_x: level.offset_x,
                            off_y: level.offset_y,
                            tiled: tiled as u32,
                            endian,
                            log_bpb: info.bpb.trailing_zeros(),
                            dst_word: 0,
                            row_blocks: untile_row_blocks(&level, info.bpb),
                            convert: 0,
                        };
                        let physical_buffer = r.physical;
                        r.dispatch_untile_from(&params, physical_buffer).unwrap();
                        r.barrier();
                        let bytes = untile_bytes(&level, info.bpb);
                        r.copy_to_guest(scratch, &[vk::BufferCopy { src_offset: 0, dst_offset: physical(dest) as u64, size: bytes }]);
                        r.flush();
                        let got = unsafe { crate::memory::slice(dest, bytes as usize) };
                        let stride = (untile_row_blocks(&level, info.bpb) * info.bpb) as usize;
                        let row = (level.width_blocks * info.bpb) as usize;
                        for y in 0..level.height_blocks as usize {
                            let want = &cpu[subs[0].offset + y * row..][..row];
                            assert_eq!(&got[y * stride..][..row], want, "format {format} {w}x{h} tiled {tiled} endian {endian}: block row {y}");
                        }
                    }
                }
            }
        }
        heap::physical().free(src);
        heap::physical().free(dest);
    }

    /// EDRAM transfers and multisampled resolves: an 80x32 k_8_8_8_8 target
    /// is filled cell by cell (8x1-pixel clears of distinct words), then
    /// targets of other formats, sample counts and depth at the same EDRAM
    /// base are resolved: what they read must be the 8888 target's words
    /// reinterpreted through the EDRAM layout (CPU model:
    /// `edram::model_word`). Skipped without a Vulkan device.
    #[test]
    fn edram_transfers_reinterpret_bits() {
        use super::texture::fmt;
        use crate::gpu::tiling;
        use crate::heap;
        use crate::memory::physical;
        crate::memory::init().unwrap();
        let mut r = match Renderer::new() {
            Ok(r) if r.resolve_cs.is_some() && r.imported && r.transfer.is_some() => r,
            _ => {
                eprintln!("no Vulkan renderer with host import and EDRAM transfers: skipped");
                return;
            }
        };
        let mut regs = vec![0u32; 0x5003];
        let verts = heap::physical().alloc(64, 64);
        let rect = |x0: u32, y0: u32, x1: u32, y1: u32| {
            for (i, v) in [x0, y0, x1, y0, x1, y1].iter().enumerate() {
                tiling::gpu_store(verts + i as u32 * 4, 2, (*v as f32 - 0.5).to_bits());
            }
        };
        regs[regs::SHADER_CONSTANT_FETCH_00_0 as usize] = physical(verts) | 3;
        regs[regs::SHADER_CONSTANT_FETCH_00_0 as usize + 1] = 6 << 2 | 2;
        regs[regs::PA_SU_VTX_CNTL as usize] = 4;
        // The source words: bytes 1 and 3 keep 16-bit halves finite and normal.
        let word = |x: u32, y: u32| {
            let bx = x / 8;
            (bx * 16 + y) & 0xFF | (0x10 + (bx + y) % 0x60) << 8 | ((y * 7 + bx * 3) & 0xFF) << 16 | (0x10 + (y * 3 + bx) % 0x60) << 24
        };
        let src = RtKey { base: 0, pitch: 80, format: 0, msaa: 0 };
        let fill = |r: &mut Renderer, regs: &mut Vec<u32>| {
            regs[regs::RB_SURFACE_INFO as usize] = 80;
            regs[regs::RB_COLOR_INFO as usize] = 0;
            regs[regs::RB_COPY_CONTROL as usize] = 3 << 20 | 1 << 8;
            for y in 0..32 {
                for bx in 0..10 {
                    regs[regs::RB_COLOR_CLEAR as usize] = word(bx * 8, y);
                    rect(bx * 8, y, bx * 8 + 8, y + 1);
                    assert!(r.resolve(regs));
                }
            }
        };
        let size = 80 * 32 * 8;
        let dest = heap::physical().alloc(size, 0x1000);
        // (target, destination format, sample select, rows): the words read back.
        let resolve = |r: &mut Renderer, regs: &mut Vec<u32>, key: RtKey, dest_format: u32, select: u32, rows: u32, refill: bool| -> Vec<u32> {
            if refill {
                fill(r, regs);
            }
            regs[regs::RB_SURFACE_INFO as usize] = key.pitch | key.msaa << 16;
            let src_select = if key.is_depth() {
                regs[regs::RB_DEPTH_INFO as usize] = key.base | (key.format & 1) << 16;
                4
            } else {
                regs[regs::RB_COLOR_INFO as usize] = key.base | key.format << 16;
                0
            };
            regs[regs::RB_COPY_CONTROL as usize] = 1 << 20 | select << 4 | src_select;
            regs[regs::RB_COPY_DEST_PITCH as usize] = rows << 16 | key.pitch;
            regs[regs::RB_COPY_DEST_INFO as usize] = dest_format << 7 | 1 << 3;
            regs[regs::RB_COPY_DEST_BASE as usize] = physical(dest);
            unsafe { crate::memory::slice_mut(dest, size as usize).fill(0xCD) };
            rect(0, 0, key.pitch, rows);
            assert!(r.resolve(regs));
            r.flush();
            r.end_frame(1);
            let wide = regs::color_format::is_64bpp(key.format) && !key.is_depth();
            let n = (key.pitch * rows * if wide { 2 } else { 1 }) as usize;
            unsafe { crate::memory::slice(dest, n * 4) }.chunks_exact(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect()
        };
        // The source word at a target's EDRAM word for (x, y, guest sample).
        let src_word_at = |key: &RtKey, x: u32, y: u32, g: u32, k: u32| {
            let w = edram::model_word(key, x, y, g) + k;
            (0..80 * 32).find_map(|i| (edram::model_word(&src, i % 80, i / 80, 0) == w).then(|| word(i % 80, i / 80))).unwrap()
        };

        // 8888 -> 7e3 (same tiles): resolved back to 7e3, the words are the source's.
        let k = RtKey { base: 0, pitch: 80, format: regs::color_format::K_2_10_10_10_FLOAT, msaa: 0 };
        let got = resolve(&mut r, &mut regs, k, fmt::K_2_10_10_10_FLOAT_EDRAM, 0, 32, true);
        for (i, g) in got.iter().enumerate() {
            let (x, y) = (i as u32 % 80, i as u32 / 80);
            assert_eq!(*g, word(x, y), "7e3 at ({x}, {y})");
        }

        // 8888 1x -> 8888 2x: a pixel's samples are two source rows.
        let k = RtKey { base: 0, pitch: 80, format: 0, msaa: 1 };
        for select in [0, 1, 4] {
            let got = resolve(&mut r, &mut regs, k, fmt::K_8_8_8_8, select, 16, true);
            for (i, g) in got.iter().enumerate() {
                let (x, y) = (i as u32 % 80, i as u32 / 80);
                let (a, b) = (src_word_at(&k, x, y, 0, 0), src_word_at(&k, x, y, 1, 0));
                assert_eq!(a, word(x, 2 * y), "2x sample 0 is the upper row");
                let want = match select {
                    0 => a,
                    1 => b,
                    _ => (0..4).fold(0, |w, c| {
                        let (p, q) = ((a >> (8 * c)) & 0xFF, (b >> (8 * c)) & 0xFF);
                        w | ((p + q + 1) / 2) << (8 * c)
                    }),
                };
                for c in 0..4 {
                    let (gc, wc) = ((g >> (8 * c)) & 0xFF, (want >> (8 * c)) & 0xFF);
                    assert!(gc.abs_diff(wc) <= (select == 4) as u32, "2x select {select} at ({x}, {y}): {g:08x} vs {want:08x}");
                }
            }
        }

        // Settings > MSAA switched live: the 2x target's EDRAM survives as
        // guest sample 0 at 1x, and back at 2x both samples hold it.
        if r.msaa {
            let upper: Vec<u32> = (0..80 * 16).map(|i| src_word_at(&k, i % 80, i / 80, 0, 0)).collect();
            r.switch_msaa(false).unwrap();
            r.msaa_capable = false; // end_frame mustn't switch back (the setting says on)
            assert_eq!(r.rts[&k].samples, 1);
            assert_eq!(resolve(&mut r, &mut regs, k, fmt::K_8_8_8_8, 0, 16, false), upper, "1x after the switch");
            r.msaa_capable = true;
            r.switch_msaa(true).unwrap();
            assert_eq!(r.rts[&k].samples, 2);
            for select in [0, 1] {
                assert_eq!(resolve(&mut r, &mut regs, k, fmt::K_8_8_8_8, select, 16, false), upper, "2x again, select {select}");
            }
        }

        // 8888 32 bpp -> 16_16_16_16_FLOAT 64 bpp (40-sample tiles, two words per pixel).
        let k = RtKey { base: 0, pitch: 80, format: regs::color_format::K_16_16_16_16_FLOAT, msaa: 0 };
        let got = resolve(&mut r, &mut regs, k, fmt::K_16_16_16_16_FLOAT, 0, 8, true);
        for (i, g) in got.iter().enumerate() {
            let (p, h) = (i as u32 / 2, i as u32 % 2);
            let (x, y) = (p % 80, p / 80);
            assert_eq!(*g, src_word_at(&k, x, y, 0, h), "64 bpp at ({x}, {y}) word {h}");
        }

        // 8888 -> D24S8 4x (depth tiles swap their 40-sample halves), sample 0.
        let k = RtKey { base: 0, pitch: 40, format: 0x100, msaa: 2 };
        let got = resolve(&mut r, &mut regs, k, fmt::K_24_8, 0, 16, true);
        for (i, g) in got.iter().enumerate() {
            let (x, y) = (i as u32 % 40, i as u32 / 40);
            assert_eq!(*g, src_word_at(&k, x, y, 0, 0), "depth 4x at ({x}, {y})");
        }

        // A round trip through depth and multisampled stores: 8888 -> D24FS8
        // 1x -> 8888 4x -> 2_10_10_10 1x gives back the source words.
        let d = RtKey { base: 0, pitch: 80, format: 0x101, msaa: 0 };
        resolve(&mut r, &mut regs, d, fmt::K_24_8_FLOAT, 0, 32, true);
        let e = RtKey { base: 0, pitch: 40, format: 0, msaa: 2 };
        resolve(&mut r, &mut regs, e, fmt::K_8_8_8_8, 0, 16, false);
        let f = RtKey { base: 0, pitch: 80, format: regs::color_format::K_2_10_10_10, msaa: 0 };
        let got = resolve(&mut r, &mut regs, f, fmt::K_2_10_10_10, 0, 32, false);
        for (i, g) in got.iter().enumerate() {
            let (x, y) = (i as u32 % 80, i as u32 / 80);
            assert_eq!(*g, word(x, y), "round trip at ({x}, {y})");
        }
        heap::physical().free(dest);
        heap::physical().free(verts);
    }
}
