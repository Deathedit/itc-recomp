//! The Vulkan renderer: the command processor's `Backend`. It owns its own
//! device (the window keeps its own for presentation, so the window thread
//! never waits for rendering). EDRAM render targets are images keyed by
//! (EDRAM base, pitch, format, MSAA), drawn with dynamic rendering at 1x;
//! resolves read the image back and the CPU converts, tiles and stores it in
//! guest memory, where XE_SWAP's untile and the texture cache find it.
//!
//! Work is recorded into one command buffer and submitted (and waited for)
//! at `flush`: before every fence the CPU can see and at swaps. After a
//! flush the GPU is idle, so the upload ring and descriptor pool restart.

mod device;
pub mod host_shaders;
pub mod spirv;

use super::cp::Backend;
use super::draw::{self, Topology};
use super::regs::{self, BlendControl, ColorControl, ColorInfo, DepthControl, DepthInfo, ScModeCntl, SurfaceInfo};
use super::resolve;
use super::shader::{ShaderState, TranslationCache};
use super::texture::{self, HostFormat, TextureFetch};
use anyhow::{Context, Result, anyhow};
use ash::vk;
use device::Gpu;
use std::collections::HashMap;
use std::sync::Arc;

const RING_SIZE: u64 = 64 << 20;
const READBACK_SIZE: u64 = 64 << 20;
const MAX_SETS: u32 = 2048;
const TEX_BINDINGS: u32 = 96;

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
}

struct Texture {
    image: vk::Image,
    memory: vk::DeviceMemory,
    views: HashMap<u32, vk::ImageView>,
    host: HostFormat,
    hash: u64,
    checked_frame: u64,
    checked_gen: u64,
    _range: (u32, u32),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct TexKey {
    base: u32,
    format: u32,
    width: u32,
    height: u32,
    pitch: u32,
    tiled: bool,
    endian: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct SamplerKey {
    clamp: [u32; 3],
    mag: u32,
    min: u32,
    aniso: u32,
    border: u32,
}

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
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct PassKey {
    colors: [Option<RtKey>; 4],
    depth: Option<RtKey>,
}

/// A resolve waiting for the GPU: the source region in the readback buffer.
struct Readback {
    resolve: resolve::Resolve,
    offset: u64,
    width: u32,
    height: u32,
    format: vk::Format,
}

#[derive(Default, Clone, Copy)]
struct Stats {
    drawn: u64,
    skipped_shader: u64,
    skipped_other: u64,
    noop: u64,
    pipelines: u64,
    textures_uploaded: u64,
    resolves: u64,
    submits: u64,
    /// Microseconds in draws, texture checks/uploads, submits (waits), resolves.
    us_draw: u64,
    us_texture: u64,
    us_submit: u64,
    us_resolve: u64,
    /// Submits forced by a texture read of a pending resolve's output.
    texture_waits: u64,
    /// Textures hashed (checked against guest memory).
    textures_hashed: u64,
}

/// Linear allocator in a persistently mapped host-visible buffer.
struct Ring {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    ptr: *mut u8,
    size: u64,
    head: u64,
}

impl Ring {
    fn alloc(&mut self, size: u64, align: u64) -> Option<u64> {
        let start = self.head.next_multiple_of(align);
        if start + size > self.size {
            return None;
        }
        self.head = start + size;
        Some(start)
    }
    fn write(&mut self, offset: u64, data: &[u8]) {
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), self.ptr.add(offset as usize), data.len()) };
    }
}

/// The resolve compute pipeline (imported physical memory only).
struct ResolveCompute {
    set_layout: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    module: vk::ShaderModule,
    pool: vk::DescriptorPool,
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
    _pad: [u32; 2],
}

pub struct Renderer {
    gpu: Gpu,
    resolve_cs: Option<ResolveCompute>,
    /// Guest ranges compute resolves write in the current batch.
    pending: Vec<(u32, u32)>,
    /// Guest physical memory as a buffer (imported, or a host-visible mirror).
    physical: vk::Buffer,
    physical_memory: vk::DeviceMemory,
    imported: bool,
    mirror: *mut u8,
    cmd_pool: vk::CommandPool,
    cmd: vk::CommandBuffer,
    fence: vk::Fence,
    recording: bool,
    ring: Ring,
    readback: Ring,
    ubo_align: u64,
    static_pool: vk::DescriptorPool,
    pool: vk::DescriptorPool,
    sets_used: u32,
    set0_layout: vk::DescriptorSetLayout,
    set1_layout: vk::DescriptorSetLayout,
    layout: vk::PipelineLayout,
    set0: vk::DescriptorSet,
    gs: vk::ShaderModule,
    /// ITC_TEST_SHADERS: clear VS/PS, textured VS/PS.
    test_modules: Option<[vk::ShaderModule; 4]>,
    translations: TranslationCache,
    modules: HashMap<(ShaderId, bool), vk::ShaderModule>,
    infos: HashMap<ShaderId, xenos::ShaderInfo>,
    pipelines: HashMap<PipelineKey, vk::Pipeline>,
    rts: HashMap<RtKey, RenderTarget>,
    pass: Option<PassKey>,
    textures: HashMap<TexKey, Texture>,
    samplers: HashMap<SamplerKey, vk::Sampler>,
    dummy: [(vk::Image, vk::DeviceMemory, vk::ImageView); 3],
    dummy_sampler: vk::Sampler,
    dummies_ready: bool,
    last_set1: Option<(Vec<(vk::ImageView, vk::Sampler)>, vk::DescriptorSet)>,
    readbacks: Vec<Readback>,
    /// Resolve destinations by guest physical address: (end, frame).
    /// Resolve destinations this frame: (start, end, generation). Textures
    /// overlapping one newer than their last check are checked again.
    resolved: Vec<(u32, u32, u64)>,
    resolve_gen: u64,
    frame: u64,
    stats: Stats,
    frame_stats: Stats,
    logged: std::collections::HashSet<String>,
    test_color: Option<[f32; 4]>,
}

// The raw pointers are mappings owned by the renderer, used on its thread only.
unsafe impl Send for Renderer {}

fn color_vk_format(f: u32) -> vk::Format {
    use regs::color_format::*;
    match f {
        K_8_8_8_8 | K_8_8_8_8_GAMMA => vk::Format::R8G8B8A8_UNORM,
        K_2_10_10_10 | K_2_10_10_10_AS_10_10_10_10 => vk::Format::A2B10G10R10_UNORM_PACK32,
        K_2_10_10_10_FLOAT | K_2_10_10_10_FLOAT_AS_16_16_16_16 | K_16_16_16_16_FLOAT => vk::Format::R16G16B16A16_SFLOAT,
        K_16_16 => vk::Format::R16G16_SNORM,
        K_16_16_16_16 => vk::Format::R16G16B16A16_SNORM,
        K_16_16_FLOAT => vk::Format::R16G16_SFLOAT,
        K_32_FLOAT => vk::Format::R32_SFLOAT,
        K_32_32_FLOAT => vk::Format::R32G32_SFLOAT,
        _ => vk::Format::R8G8B8A8_UNORM,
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
    }
}

/// Bytes per texel of the formats render targets use.
fn format_bytes(f: vk::Format) -> u32 {
    match f {
        vk::Format::R16G16B16A16_SFLOAT | vk::Format::R16G16B16A16_SNORM | vk::Format::R32G32_SFLOAT => 8,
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
        _ => [0.0; 4],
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
        K_16_16_16_16_FLOAT | K_2_10_10_10_FLOAT_AS_16_16_16_16 | K_2_10_10_10_FLOAT => [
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

    unsafe fn with_gpu(gpu: Gpu) -> Result<Renderer> {
        unsafe {
            let d = &gpu.device;
            let (physical, physical_memory, imported, mirror) = gpu.physical_memory_buffer()?;
            let cmd_pool = d.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(gpu.family).flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?;
            let cmd = d.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(cmd_pool).command_buffer_count(1))?[0];
            let fence = d.create_fence(&vk::FenceCreateInfo::default(), None)?;
            let (rb, rm, rp) = gpu.host_buffer(
                RING_SIZE,
                vk::BufferUsageFlags::UNIFORM_BUFFER | vk::BufferUsageFlags::INDEX_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::STORAGE_BUFFER,
                false,
            )?;
            let ring = Ring { buffer: rb, memory: rm, ptr: rp, size: RING_SIZE, head: 0 };
            let (bb, bm, bp) = gpu.host_buffer(READBACK_SIZE, vk::BufferUsageFlags::TRANSFER_DST, true)?;
            let readback = Ring { buffer: bb, memory: bm, ptr: bp, size: READBACK_SIZE, head: 0 };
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
            let set1_layout = d.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&b1), None)?;
            let layouts = [set0_layout, set1_layout];
            let layout = d.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&layouts), None)?;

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
            let pool_sizes = [vk::DescriptorPoolSize { ty: vk::DescriptorType::COMBINED_IMAGE_SAMPLER, descriptor_count: MAX_SETS * TEX_BINDINGS }];
            let pool = d.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(MAX_SETS).pool_sizes(&pool_sizes), None)?;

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
                    .create_compute_pipelines(vk::PipelineCache::null(), &[vk::ComputePipelineCreateInfo::default().stage(stage).layout(layout)], None)
                    .map_err(|(_, e)| anyhow!("resolve compute pipeline: {e}"))?[0];
                let sizes = [
                    vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_BUFFER, descriptor_count: 1024 },
                    vk::DescriptorPoolSize { ty: vk::DescriptorType::SAMPLED_IMAGE, descriptor_count: 1024 },
                    vk::DescriptorPoolSize { ty: vk::DescriptorType::UNIFORM_BUFFER, descriptor_count: 1024 },
                ];
                let pool = d.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(1024).pool_sizes(&sizes), None)?;
                Some(ResolveCompute { set_layout, layout, pipeline, module, pool })
            } else {
                None
            };
            tracing::info!(
                "[vk] renderer on {}: resolves {}; guest physical memory {}",
                gpu.name,
                if resolve_cs.is_some() { "by compute shader into guest memory" } else { "read back and converted on the CPU" },
                if imported { "imported with VK_EXT_external_memory_host (zero copy)" } else { "mirrored in a host-visible buffer (ranges copied per draw)" }
            );
            Ok(Renderer {
                resolve_cs,
                pending: Vec::new(),
                physical,
                physical_memory,
                imported,
                mirror,
                cmd_pool,
                cmd,
                fence,
                recording: false,
                ring,
                readback,
                ubo_align,
                static_pool,
                pool,
                sets_used: 0,
                set0_layout,
                set1_layout,
                layout,
                set0,
                gs,
                test_modules,
                translations: TranslationCache::default(),
                modules: HashMap::new(),
                infos: HashMap::new(),
                pipelines: HashMap::new(),
                rts: HashMap::new(),
                pass: None,
                textures: HashMap::new(),
                samplers: HashMap::new(),
                dummy,
                dummy_sampler,
                dummies_ready: false,
                last_set1: None,
                readbacks: Vec::new(),
                resolved: Vec::new(),
                resolve_gen: 0,
                frame: 0,
                stats: Stats::default(),
                frame_stats: Stats::default(),
                logged: Default::default(),
                test_color: std::env::var("ITC_TEST_COLOR").ok().and_then(|v| {
                    let c: Vec<f32> = v.split(',').filter_map(|s| s.trim().parse().ok()).collect();
                    (c.len() == 4).then(|| [c[0], c[1], c[2], c[3]])
                }),
                gpu,
            })
        }
    }

    fn log_once(&mut self, msg: String) {
        if self.logged.insert(msg.clone()) {
            tracing::warn!("[vk] {msg}");
        }
    }

    fn begin(&mut self) -> Result<()> {
        if self.recording {
            return Ok(());
        }
        unsafe {
            self.gpu.device.reset_command_buffer(self.cmd, vk::CommandBufferResetFlags::empty())?;
            self.gpu
                .device
                .begin_command_buffer(self.cmd, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))?;
        }
        self.recording = true;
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
    fn barrier(&self) {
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

    fn to_general(&self, image: vk::Image, aspect: vk::ImageAspectFlags, layers: u32) {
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

    fn end_pass(&mut self) {
        if self.pass.take().is_some() {
            unsafe { self.gpu.device.cmd_end_rendering(self.cmd) };
            self.barrier();
        }
    }

    /// Submits and waits; then the CPU half of the resolves.
    fn submit(&mut self) -> Result<()> {
        if !self.recording {
            return Ok(());
        }
        self.end_pass();
        let t0 = std::time::Instant::now();
        unsafe {
            let d = &self.gpu.device;
            d.end_command_buffer(self.cmd)?;
            let cmds = [self.cmd];
            d.queue_submit(self.gpu.queue, &[vk::SubmitInfo::default().command_buffers(&cmds)], self.fence)?;
            d.wait_for_fences(&[self.fence], true, u64::MAX)?;
            d.reset_fences(&[self.fence])?;
            d.reset_descriptor_pool(self.pool, vk::DescriptorPoolResetFlags::empty())?;
            if let Some(c) = &self.resolve_cs {
                d.reset_descriptor_pool(c.pool, vk::DescriptorPoolResetFlags::empty())?;
            }
        }
        self.pending.clear();
        self.recording = false;
        self.stats.submits += 1;
        self.frame_stats.submits += 1;
        let us = t0.elapsed().as_micros() as u64;
        self.stats.us_submit += us;
        self.frame_stats.us_submit += us;
        self.ring.head = 0;
        self.sets_used = 0;
        self.last_set1 = None;
        for rb in std::mem::take(&mut self.readbacks) {
            let bpp = format_bytes(rb.format) as usize;
            let base = unsafe { self.readback.ptr.add(rb.offset as usize) };
            let data = unsafe { std::slice::from_raw_parts(base, rb.width as usize * rb.height as usize * bpp) };
            let (x0, y0, _, _) = rb.resolve.rect;
            let (w, h) = (rb.width as i64, rb.height as i64);
            resolve::write_rect(&rb.resolve, |x, y| {
                let (sx, sy) = (x as i64 - x0 as i64, y as i64 - y0 as i64);
                if sx < 0 || sy < 0 || sx >= w || sy >= h {
                    return [0.0; 4];
                }
                let i = (sy * w + sx) as usize * bpp;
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
        let rows = (2048u32.saturating_sub(key.base) / tiles_per_row) * (16 / samples_y);
        (key.pitch.clamp(1, 8192), rows.clamp(16, 4096))
    }

    fn render_target(&mut self, key: RtKey) -> Result<&RenderTarget> {
        if !self.rts.contains_key(&key) {
            let (w, h) = Self::rt_size(&key);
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
            let (image, memory, view) = self.gpu.image_aspect(format, w, h, usage, aspect)?;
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
            tracing::info!("[vk] render target {key:X?}: {format:?} {w}x{h}");
            self.rts.insert(key, RenderTarget { image, memory, view, format, width: w, height: h });
        }
        Ok(&self.rts[&key])
    }

    fn shader_module(&mut self, id: ShaderId, pixel: bool, spirv: &[u32]) -> Result<vk::ShaderModule> {
        if let Some(m) = self.modules.get(&(id, pixel)) {
            return Ok(*m);
        }
        let m = self.gpu.shader_module(spirv)?;
        self.modules.insert((id, pixel), m);
        Ok(m)
    }

    fn pipeline(&mut self, key: PipelineKey, vs: vk::ShaderModule, ps: vk::ShaderModule) -> Result<vk::Pipeline> {
        if let Some(p) = self.pipelines.get(&key) {
            return Ok(*p);
        }
        let mut stages = vec![
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"main"),
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(ps).name(c"main"),
        ];
        if key.topology == Topology::RectList {
            stages.push(vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::GEOMETRY).module(self.gs).name(c"main"));
        }
        let (topology, restart) = match key.topology {
            Topology::PointList => (vk::PrimitiveTopology::POINT_LIST, false),
            Topology::LineList => (vk::PrimitiveTopology::LINE_LIST, false),
            Topology::LineStrip => (vk::PrimitiveTopology::LINE_STRIP, true),
            Topology::TriangleList | Topology::RectList => (vk::PrimitiveTopology::TRIANGLE_LIST, false),
            Topology::TriangleStrip => (vk::PrimitiveTopology::TRIANGLE_STRIP, true),
        };
        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
        let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(topology).primitive_restart_enable(restart);
        let vp = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
        let rs = vk::PipelineRasterizationStateCreateInfo::default().polygon_mode(vk::PolygonMode::FILL).line_width(1.0);
        let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let ds = vk::PipelineDepthStencilStateCreateInfo::default();
        let attachments: Vec<_> = (0..4)
            .map(|i| {
                let b = BlendControl::decode(key.blend[i]);
                let mask = vk::ColorComponentFlags::from_raw(key.masks[i] & 0xF);
                let a = vk::PipelineColorBlendAttachmentState::default().color_write_mask(mask);
                if b.is_disabled() || key.colors[i] == vk::Format::UNDEFINED {
                    a
                } else {
                    a.blend_enable(true)
                        .src_color_blend_factor(blend_factor(b.color_src))
                        .dst_color_blend_factor(blend_factor(b.color_dst))
                        .color_blend_op(blend_op(b.color_op))
                        .src_alpha_blend_factor(blend_factor(b.alpha_src))
                        .dst_alpha_blend_factor(blend_factor(b.alpha_dst))
                        .alpha_blend_op(blend_op(b.alpha_op))
                }
            })
            .collect();
        let cb = vk::PipelineColorBlendStateCreateInfo::default().attachments(&attachments);
        let dynamic = [
            vk::DynamicState::VIEWPORT,
            vk::DynamicState::SCISSOR,
            vk::DynamicState::BLEND_CONSTANTS,
            vk::DynamicState::STENCIL_COMPARE_MASK,
            vk::DynamicState::STENCIL_WRITE_MASK,
            vk::DynamicState::STENCIL_REFERENCE,
            vk::DynamicState::CULL_MODE,
            vk::DynamicState::FRONT_FACE,
            vk::DynamicState::DEPTH_TEST_ENABLE,
            vk::DynamicState::DEPTH_WRITE_ENABLE,
            vk::DynamicState::DEPTH_COMPARE_OP,
            vk::DynamicState::STENCIL_TEST_ENABLE,
            vk::DynamicState::STENCIL_OP,
        ];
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
            .layout(self.layout)
            .push_next(&mut rendering);
        let p = unsafe { self.gpu.device.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None) }
            .map_err(|(_, e)| anyhow!("vkCreateGraphicsPipelines: {e}"))?[0];
        self.stats.pipelines += 1;
        self.frame_stats.pipelines += 1;
        self.pipelines.insert(key, p);
        Ok(p)
    }

    fn begin_pass(&mut self, key: PassKey) -> Result<()> {
        if self.pass == Some(key) {
            return Ok(());
        }
        self.end_pass();
        let mut colors = Vec::new();
        let (mut w, mut h) = (u32::MAX, u32::MAX);
        for c in key.colors {
            let mut a = vk::RenderingAttachmentInfo::default()
                .image_layout(vk::ImageLayout::GENERAL)
                .load_op(vk::AttachmentLoadOp::LOAD)
                .store_op(vk::AttachmentStoreOp::STORE);
            if let Some(k) = c {
                let rt = &self.rts[&k];
                a = a.image_view(rt.view);
                (w, h) = (w.min(rt.width), h.min(rt.height));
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
            (w, h) = (w.min(rt.width), h.min(rt.height));
        }
        let mut info = vk::RenderingInfo::default()
            .render_area(vk::Rect2D { offset: vk::Offset2D::default(), extent: vk::Extent2D { width: w, height: h } })
            .layer_count(1)
            .color_attachments(&colors);
        if key.depth.is_some() {
            info = info.depth_attachment(&depth).stencil_attachment(&depth);
        }
        unsafe { self.gpu.device.cmd_begin_rendering(self.cmd, &info) };
        self.pass = Some(key);
        Ok(())
    }

    fn sampler(&mut self, t: &TextureFetch) -> Result<vk::Sampler> {
        let key = SamplerKey { clamp: t.clamp, mag: t.mag_filter, min: t.min_filter, aniso: t.aniso, border: t.border_color };
        if let Some(s) = self.samplers.get(&key) {
            return Ok(*s);
        }
        let filter = |f: u32| if f == 1 { vk::Filter::LINEAR } else { vk::Filter::NEAREST };
        let mut info = vk::SamplerCreateInfo::default()
            .mag_filter(filter(key.mag))
            .min_filter(filter(key.min))
            .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
            .address_mode_u(address_mode(key.clamp[0]))
            .address_mode_v(address_mode(key.clamp[1]))
            .address_mode_w(address_mode(key.clamp[2]))
            .max_lod(0.25)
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

    /// A pending (not yet written back) resolve overlaps [a, b).
    fn pending_resolve_overlaps(&self, a: u32, b: u32) -> bool {
        self.pending.iter().any(|&(s, e)| s < b && a < e)
            || self.readbacks.iter().any(|r| {
            let s = r.resolve.dest_base & 0x1FFF_FFFF;
            let bpp = resolve::dest_bpp(r.resolve.dest.format).unwrap_or(4);
            let e = s + r.resolve.dest_pitch.max(1) * r.resolve.dest_height.max(1) * bpp;
            s < b && a < e
        })
    }

    /// The image view for texture slot `slot` (2D only for now).
    fn texture(&mut self, regs: &[u32], slot: u32) -> Result<Option<(vk::ImageView, vk::Sampler)>> {
        let base = (regs::SHADER_CONSTANT_FETCH_00_0 + slot * 6) as usize;
        let t = TextureFetch::decode(&regs[base..base + 6]);
        if t.kind != 2 {
            return Ok(None);
        }
        let Some(info) = texture::format_info(t.format) else {
            self.log_once(format!("texture format {} not supported (slot {slot})", t.format));
            return Ok(None);
        };
        if t.dimension > 1 {
            self.log_once(format!("texture dimension {} not supported yet (format {})", t.dimension, t.format));
            return Ok(None);
        }
        let key = TexKey { base: t.base, format: t.format, width: t.width, height: t.height, pitch: t.pitch, tiled: t.tiled, endian: t.endian };
        let size = t.base_size(&info);
        let range = (t.base & 0x1FFF_FFFF, (t.base & 0x1FFF_FFFF) + size);
        let frame = self.frame;
        let resolved_since = |since: u64| self.resolved.iter().any(|&(s, e, g)| g > since && s < range.1 && range.0 < e);
        let needs_check = match self.textures.get(&key) {
            None => true,
            Some(tex) => tex.checked_frame != frame || resolved_since(tex.checked_gen),
        };
        if needs_check {
            if self.pending_resolve_overlaps(range.0, range.1) {
                self.frame_stats.texture_waits += 1;
                self.submit()?;
            }
            self.frame_stats.textures_hashed += 1;
            let guest = crate::memory::physical_to_guest(range.0);
            // Hash the guest bytes in place (unswapped): copies only on a change.
            let hash = texture::hash_bytes(unsafe { crate::memory::slice(guest, size as usize) });
            let stale = self.textures.get(&key).is_none_or(|tex| tex.hash != hash);
            if stale {
                let src = texture::read_swapped(guest, size, t.endian);
                let data = texture::untile_convert(&src, &t, &info, t.width, t.height);
                self.upload_texture(key, &t, info.host, &data, hash, range)?;
            }
            if let Some(tex) = self.textures.get_mut(&key) {
                tex.checked_frame = frame;
                tex.checked_gen = self.resolve_gen;
            }
        }
        let sampler = self.sampler(&t)?;
        let Some(tex) = self.textures.get_mut(&key) else { return Ok(None) };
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
                let v = unsafe {
                    self.gpu.device.create_image_view(
                        &vk::ImageViewCreateInfo::default()
                            .image(tex.image)
                            .view_type(vk::ImageViewType::TYPE_2D)
                            .format(host_vk_format(tex.host))
                            .components(components)
                            .subresource_range(vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1)),
                        None,
                    )?
                };
                tex.views.insert(sw, v);
                v
            }
        };
        Ok(Some((view, sampler)))
    }

    fn upload_texture(&mut self, key: TexKey, t: &TextureFetch, host: HostFormat, data: &[u8], hash: u64, range: (u32, u32)) -> Result<()> {
        self.begin()?;
        let offset = match self.ring.alloc(data.len() as u64, 16) {
            Some(o) => o,
            None => {
                self.submit()?;
                self.begin()?;
                match self.ring.alloc(data.len() as u64, 16) {
                    Some(o) => o,
                    None => return Err(anyhow!("texture of {} bytes doesn't fit the upload ring", data.len())),
                }
            }
        };
        self.ring.write(offset, data);
        self.end_pass();
        if !self.textures.contains_key(&key) {
            let format = host_vk_format(host);
            let (image, memory, view) = self.gpu.image(
                vk::ImageType::TYPE_2D,
                format,
                t.width,
                t.height,
                1,
                1,
                vk::ImageUsageFlags::SAMPLED | vk::ImageUsageFlags::TRANSFER_DST,
                vk::ImageViewType::TYPE_2D,
            )?;
            unsafe { self.gpu.device.destroy_image_view(view, None) };
            self.to_general(image, vk::ImageAspectFlags::COLOR, 1);
            self.textures.insert(key, Texture { image, memory, views: HashMap::new(), host, hash, checked_frame: 0, checked_gen: 0, _range: range });
        }
        let tex = self.textures.get_mut(&key).unwrap();
        tex.hash = hash;
        let image = tex.image;
        let region = vk::BufferImageCopy::default()
            .buffer_offset(offset)
            .image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1))
            .image_extent(vk::Extent3D { width: t.width, height: t.height, depth: 1 });
        unsafe { self.gpu.device.cmd_copy_buffer_to_image(self.cmd, self.ring.buffer, image, vk::ImageLayout::GENERAL, &[region]) };
        self.barrier();
        self.stats.textures_uploaded += 1;
        self.frame_stats.textures_uploaded += 1;
        Ok(())
    }

    fn set1(&mut self, bindings: &[(u32, vk::ImageView, vk::Sampler)]) -> Result<vk::DescriptorSet> {
        let mut list: Vec<(vk::ImageView, vk::Sampler)> = (0..TEX_BINDINGS)
            .map(|i| (self.dummy[(i / 32) as usize].2, self.dummy_sampler))
            .collect();
        for &(b, v, s) in bindings {
            list[b as usize] = (v, s);
        }
        if let Some((l, set)) = &self.last_set1 {
            if *l == list {
                return Ok(*set);
            }
        }
        if self.sets_used >= MAX_SETS {
            return Err(anyhow!("descriptor pool full"));
        }
        let set = unsafe {
            self.gpu
                .device
                .allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(self.pool).set_layouts(&[self.set1_layout]))?[0]
        };
        self.sets_used += 1;
        let infos: Vec<[vk::DescriptorImageInfo; 1]> = list
            .iter()
            .map(|&(v, s)| [vk::DescriptorImageInfo { sampler: s, image_view: v, image_layout: vk::ImageLayout::GENERAL }])
            .collect();
        let writes: Vec<_> = infos
            .iter()
            .enumerate()
            .map(|(i, info)| {
                vk::WriteDescriptorSet::default()
                    .dst_set(set)
                    .dst_binding(i as u32)
                    .descriptor_type(vk::DescriptorType::COMBINED_IMAGE_SAMPLER)
                    .image_info(info)
            })
            .collect();
        unsafe { self.gpu.device.update_descriptor_sets(&writes, &[]) };
        self.last_set1 = Some((list, set));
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

    fn try_draw(&mut self, regs: &[u32], shaders: &ShaderState, packet: &draw::DrawPacket) -> Result<bool> {
        let mode = regs[regs::RB_MODECONTROL as usize] & 7;
        let color_mask = regs[regs::RB_COLOR_MASK as usize];
        let dc = DepthControl::decode(regs[regs::RB_DEPTHCONTROL as usize]);
        let (vs_opts, ps_opts) = regs::shader_options(regs);

        // Shaders.
        let (Some(vs_m), Some(ps_m)) = (shaders.vs.clone(), shaders.ps.clone()) else {
            self.stats.skipped_shader += 1;
            self.frame_stats.skipped_shader += 1;
            return Ok(false);
        };
        let textured_test = packet.initiator.prim_type != regs::prim::RECTANGLE_LIST;
        let (vs_id, ps_id, vs_mod, ps_mod, ps_info) = if let Some([cv, cp, tv, tp]) = self.test_modules {
            if textured_test {
                (ShaderId::TestTextured, ShaderId::TestTextured, tv, tp, None)
            } else {
                (ShaderId::Test, ShaderId::Test, cv, cp, None)
            }
        } else {
            let vs_c = self.translations.get(&vs_m, vs_opts);
            let ps_c = self.translations.get(&ps_m, ps_opts);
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
            (vs_id, ps_id, vs_mod, ps_mod, Some((Arc::clone(&vs_c), Arc::clone(&ps_c))))
        };

        // Render targets.
        let surface = SurfaceInfo::decode(regs[regs::RB_SURFACE_INFO as usize]);
        let mut pass = PassKey { colors: [None; 4], depth: None };
        let mut colors = [vk::Format::UNDEFINED; 4];
        let mut masks = [0u32; 4];
        let mut blend = [0u32; 4];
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
                let key = RtKey { base: ci.base, pitch: surface.pitch, format: ci.format, msaa: surface.msaa };
                colors[i] = self.render_target(key)?.format;
                pass.colors[i] = Some(key);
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

        // Indices.
        let raw = draw::read_indices(packet);
        let indices = draw::prepare_indices(&raw, regs[regs::VGT_INDX_OFFSET as usize], draw::reset_index(regs));
        let Some((topology, indices)) = draw::expand(packet.initiator.prim_type, &indices) else {
            self.log_once(format!("primitive type {:#x} not drawn", packet.initiator.prim_type));
            self.stats.skipped_other += 1;
            self.frame_stats.skipped_other += 1;
            return Ok(false);
        };
        if indices.is_empty() {
            self.stats.skipped_other += 1;
            self.frame_stats.skipped_other += 1;
            return Ok(false);
        }

        self.begin()?;

        // Vertex data (mirror path) and textures.
        let mut tex_bindings = Vec::new();
        let mut stride = 0u32;
        match &ps_info {
            Some((vs_c, ps_c)) => {
                for &v in &vs_c.info.vertex_fetch_constants {
                    let (a, _, s) = regs::vertex_fetch(regs, v as u32);
                    self.mirror_range(a, s);
                }
                let uses: Vec<xenos::TextureUse> = vs_c.info.textures.iter().chain(ps_c.info.textures.iter()).copied().collect();
                for u in uses {
                    let binding = match u.dim {
                        xenos::TextureDim::D1 | xenos::TextureDim::D2 => u.slot as u32,
                        xenos::TextureDim::D3 => xenos::binding::TEX3D + u.slot as u32,
                        xenos::TextureDim::Cube => xenos::binding::TEXCUBE + u.slot as u32,
                    };
                    if binding < 32 {
                        let t0 = std::time::Instant::now();
                        let r = self.texture(regs, u.slot as u32)?;
                        self.frame_stats.us_texture += t0.elapsed().as_micros() as u64;
                        if let Some((v, s)) = r {
                            tex_bindings.push((binding, v, s));
                        }
                    }
                }
            }
            None if textured_test => {
                if let Some((v, s)) = self.texture(regs, 0)? {
                    tex_bindings.push((0, v, s));
                }
            }
            None => {
                let (a, _, s) = regs::vertex_fetch(regs, 0);
                self.mirror_range(a, s);
                let max = raw.iter().copied().max().unwrap_or(0) + 1;
                stride = (s / 4) / max.max(1);
            }
        }
        let set1 = match self.set1(&tex_bindings) {
            Ok(s) => s,
            Err(_) => {
                self.submit()?;
                self.begin()?;
                self.set1(&tex_bindings)?
            }
        };

        // Texture uploads may have submitted (a pending resolve was read).
        self.begin()?;

        // Pipeline.
        let pkey = PipelineKey { vs: vs_id, ps: ps_id, topology, colors, masks, blend, depth: depth_format };
        let pipeline = self.pipeline(pkey, vs_mod, ps_mod)?;

        // Uniforms and indices into the ring.
        let first = pass.colors.iter().flatten().chain(pass.depth.iter()).next().copied().unwrap();
        let (tw, th) = {
            let rt = &self.rts[&first];
            (rt.width, rt.height)
        };
        let (ndc_scale, ndc_offset) = regs::ndc_transform(regs, tw, th);
        let cc = ColorControl::decode(regs[regs::RB_COLORCONTROL as usize]);
        let mut sys = xenos::SystemConstants {
            ndc_scale,
            ndc_offset,
            flags: 0,
            alpha_func: if cc.alpha_test { cc.alpha_func } else { 7 },
            alpha_ref: regs::f(regs, regs::RB_ALPHA_REF),
            point_size: ((regs[regs::PA_SU_POINT_SIZE as usize] & 0xFFFF) as f32 / 8.0).max(1.0),
            target_size: [tw as f32, th as f32],
            _pad: [0.0; 2],
        };
        if self.test_modules.is_some() {
            if textured_test {
                // The unit quad over the window scissor; single-channel textures grey.
                let (_, _, sw, sh, _) = regs::scissor(regs[regs::PA_SC_WINDOW_SCISSOR_TL as usize], regs[regs::PA_SC_WINDOW_SCISSOR_BR as usize]);
                sys.ndc_scale = [2.0 * sw as f32 / tw as f32, 2.0 * sh as f32 / th as f32, 1.0, 1.0];
                sys.ndc_offset = [-1.0, -1.0, 0.0, 0.0];
                let t = TextureFetch::decode(&regs[regs::SHADER_CONSTANT_FETCH_00_0 as usize..][..6]);
                let single = texture::format_info(t.format).is_some_and(|i| matches!(i.host, HostFormat::R8 | HostFormat::R16 | HostFormat::R16f | HostFormat::R32f));
                sys._pad = [if topology == Topology::TriangleStrip { 1.0 } else { 0.0 }, if single { 1.0 } else { 0.0 }];
            } else {
                sys._pad = [stride as f32, if stride >= 7 { 0.0 } else { 1.0 }];
            }
        }
        let words = |r: std::ops::Range<u32>| -> Vec<u8> { regs[r.start as usize..r.end as usize].iter().flat_map(|w| w.to_le_bytes()).collect() };
        let mut floats = words(0x4000..0x4800);
        if let Some(c) = self.test_color.filter(|_| self.test_modules.is_some() && topology == Topology::RectList) {
            // ITC_TEST_COLOR=r,g,b,a: rectangle lists (clears) draw this colour as PS c0.
            sys._pad[1] = 1.0;
            for (i, v) in c.iter().enumerate() {
                floats[256 * 16 + i * 4..256 * 16 + i * 4 + 4].copy_from_slice(&v.to_le_bytes());
            }
        }
        let blocks: [Vec<u8>; 4] = [
            floats,
            words(0x4900..0x4928),
            words(0x4800..0x48C0),
            unsafe {
                std::slice::from_raw_parts(&sys as *const _ as *const u8, std::mem::size_of::<xenos::SystemConstants>()).to_vec()
            },
        ];
        let index_bytes: Vec<u8> = indices.iter().flat_map(|i| i.to_le_bytes()).collect();
        let need = 4 * self.ubo_align + 8192 + 1024 + index_bytes.len() as u64 + 64;
        if self.ring.head + need > self.ring.size {
            self.submit()?;
            self.begin()?;
            return self.try_draw(regs, shaders, packet);
        }
        let mut offsets = [0u32; 4];
        for (i, b) in blocks.iter().enumerate() {
            let o = self.ring.alloc(b.len() as u64, self.ubo_align).unwrap();
            self.ring.write(o, b);
            offsets[i] = o as u32;
        }
        let index_offset = self.ring.alloc(index_bytes.len() as u64, 4).unwrap();
        self.ring.write(index_offset, &index_bytes);

        // Record.
        self.begin_pass(pass)?;
        let d = &self.gpu.device;
        let sc = ScModeCntl::decode(regs[regs::PA_SU_SC_MODE_CNTL as usize]);
        let (sx0, sy0, sx1, sy1, offset_disable) =
            regs::scissor(regs[regs::PA_SC_WINDOW_SCISSOR_TL as usize], regs[regs::PA_SC_WINDOW_SCISSOR_BR as usize]);
        let (mut x0, mut y0, mut x1, mut y1) = (sx0, sy0, sx1, sy1);
        if !offset_disable {
            let (wx, wy) = regs::window_offset(regs[regs::PA_SC_WINDOW_OFFSET as usize]);
            (x0, y0, x1, y1) = (x0 + wx, y0 + wy, x1 + wx, y1 + wy);
        }
        let (ax0, ay0, ax1, ay1, _) =
            regs::scissor(regs[regs::PA_SC_SCREEN_SCISSOR_TL as usize], regs[regs::PA_SC_SCREEN_SCISSOR_BR as usize]);
        let (x0, y0) = (x0.max(ax0).clamp(0, tw as i32), y0.max(ay0).clamp(0, th as i32));
        let (x1, y1) = (x1.min(ax1).clamp(x0, tw as i32), y1.min(ay1).clamp(y0, th as i32));
        let (sref, smask, swmask) = regs::stencil_ref_mask(regs[regs::RB_STENCILREFMASK as usize]);
        let (bref, bmask, bwmask) = regs::stencil_ref_mask(regs[regs::RB_STENCILREFMASK_BF as usize]);
        let cull = if topology == Topology::RectList || sc.poly_mode != 0 {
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
        let sop = |f, fail, pass, zfail| {
            (vk::StencilOp::from_raw(fail as i32), vk::StencilOp::from_raw(pass as i32), vk::StencilOp::from_raw(zfail as i32), vk::CompareOp::from_raw(f as i32))
        };
        let front = sop(dc.stencil_func, dc.stencil_fail, dc.stencil_zpass, dc.stencil_zfail);
        let back = if dc.backface_enable { sop(dc.stencil_func_bf, dc.stencil_fail_bf, dc.stencil_zpass_bf, dc.stencil_zfail_bf) } else { front };
        unsafe {
            d.cmd_bind_pipeline(self.cmd, vk::PipelineBindPoint::GRAPHICS, pipeline);
            d.cmd_bind_descriptor_sets(self.cmd, vk::PipelineBindPoint::GRAPHICS, self.layout, 0, &[self.set0, set1], &offsets);
            d.cmd_bind_index_buffer(self.cmd, self.ring.buffer, index_offset, vk::IndexType::UINT32);
            d.cmd_set_viewport(self.cmd, 0, &[vk::Viewport { x: 0.0, y: 0.0, width: tw as f32, height: th as f32, min_depth: 0.0, max_depth: 1.0 }]);
            d.cmd_set_scissor(
                self.cmd,
                0,
                &[vk::Rect2D { offset: vk::Offset2D { x: x0, y: y0 }, extent: vk::Extent2D { width: (x1 - x0) as u32, height: (y1 - y0) as u32 } }],
            );
            let bc = [0, 1, 2, 3].map(|i| regs::f(regs, regs::RB_BLEND_RED + i));
            d.cmd_set_blend_constants(self.cmd, &bc);
            d.cmd_set_cull_mode(self.cmd, cull);
            d.cmd_set_front_face(self.cmd, if sc.face_cw { vk::FrontFace::CLOCKWISE } else { vk::FrontFace::COUNTER_CLOCKWISE });
            let has_depth = pass.depth.is_some();
            d.cmd_set_depth_test_enable(self.cmd, has_depth && dc.z_enable);
            d.cmd_set_depth_write_enable(self.cmd, has_depth && dc.z_enable && dc.z_write);
            d.cmd_set_depth_compare_op(self.cmd, vk::CompareOp::from_raw(dc.z_func as i32));
            d.cmd_set_stencil_test_enable(self.cmd, has_depth && dc.stencil_enable);
            d.cmd_set_stencil_op(self.cmd, vk::StencilFaceFlags::FRONT, front.0, front.1, front.2, front.3);
            d.cmd_set_stencil_op(self.cmd, vk::StencilFaceFlags::BACK, back.0, back.1, back.2, back.3);
            let (br, bm, bw) = if dc.backface_enable { (bref, bmask, bwmask) } else { (sref, smask, swmask) };
            d.cmd_set_stencil_reference(self.cmd, vk::StencilFaceFlags::FRONT, sref);
            d.cmd_set_stencil_compare_mask(self.cmd, vk::StencilFaceFlags::FRONT, smask);
            d.cmd_set_stencil_write_mask(self.cmd, vk::StencilFaceFlags::FRONT, swmask);
            d.cmd_set_stencil_reference(self.cmd, vk::StencilFaceFlags::BACK, br);
            d.cmd_set_stencil_compare_mask(self.cmd, vk::StencilFaceFlags::BACK, bm);
            d.cmd_set_stencil_write_mask(self.cmd, vk::StencilFaceFlags::BACK, bw);
            d.cmd_draw_indexed(self.cmd, indices.len() as u32, 1, 0, 0, 0);
        }
        self.stats.drawn += 1;
        self.frame_stats.drawn += 1;
        Ok(true)
    }

    fn try_resolve(&mut self, regs: &[u32]) -> Result<bool> {
        let Some(r) = resolve::decode(regs) else { return Ok(false) };
        let surface = SurfaceInfo::decode(regs[regs::RB_SURFACE_INFO as usize]);
        let src_key = if r.control.src_select >= 4 {
            let di = DepthInfo::decode(regs[regs::RB_DEPTH_INFO as usize]);
            RtKey { base: di.base, pitch: surface.pitch, format: 0x100 | di.format, msaa: surface.msaa }
        } else {
            let ci = ColorInfo::decode(regs[regs::COLOR_INFO[r.control.src_select as usize] as usize]);
            RtKey { base: ci.base, pitch: surface.pitch, format: ci.format, msaa: surface.msaa }
        };
        self.begin()?;
        self.end_pass();
        let (image, format, iw, ih) = {
            let rt = self.render_target(src_key)?;
            (rt.image, rt.format, rt.width, rt.height)
        };
        self.stats.resolves += 1;
        self.frame_stats.resolves += 1;
        let (x0, y0, x1, y1) = r.rect;
        let (w, h) = ((x1 - x0).max(0) as u32, (y1 - y0).max(0) as u32);
        let copy = r.control.command != 3 && !src_key.is_depth() && resolve::dest_bpp(r.dest.format).is_some();
        if r.control.command != 3 && src_key.is_depth() {
            self.log_once("depth resolves are not copied yet".into());
        }
        if copy && resolve::dest_bpp(r.dest.format).is_none() {
            self.log_once(format!("resolve destination format {} not supported", r.dest.format));
        }
        let (sx, sy) = (x0 + r.src_offset.0, y0 + r.src_offset.1);
        let log_bpp = host_shaders::resolve_cs_log_bpp(r.dest.format);
        if copy && w > 0 && h > 0 && sx >= 0 && sy >= 0 && self.resolve_cs.is_some() && log_bpp.is_some() {
            // Clipped to the source image and the destination surface.
            let w = w.min(iw.saturating_sub(sx as u32)).min(r.dest_pitch.saturating_sub(x0 as u32));
            let h = h.min(ih.saturating_sub(sy as u32)).min(if r.dest_height != 0 { r.dest_height.saturating_sub(y0 as u32) } else { u32::MAX });
            let log_bpp = log_bpp.unwrap();
            let params = ResolveParams {
                src: [sx, sy],
                dst: [x0 as u32, y0 as u32],
                size: [w, h],
                dest_word: (r.dest_base & 0x1FFF_FFFF) / 4,
                pitch: r.dest_pitch,
                tiled: (!r.dest.linear) as u32,
                endian: r.dest.endian & 3,
                format: r.dest.format,
                swap: r.dest.swap as u32,
                scale: 2f32.powi(r.dest.exp_bias),
                log_bpp,
                _pad: [0; 2],
            };
            let bytes = unsafe { std::slice::from_raw_parts(&params as *const _ as *const u8, std::mem::size_of::<ResolveParams>()) };
            let off = match self.ring.alloc(bytes.len() as u64, self.ubo_align) {
                Some(o) => o,
                None => {
                    self.submit()?;
                    self.begin()?;
                    self.ring.alloc(bytes.len() as u64, self.ubo_align).unwrap()
                }
            };
            self.ring.write(off, bytes);
            let view = self.rts[&src_key].view;
            let c = self.resolve_cs.as_ref().unwrap();
            let d = &self.gpu.device;
            let set = unsafe { d.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(c.pool).set_layouts(&[c.set_layout])) };
            let set = match set {
                Ok(s) => s[0],
                Err(_) => {
                    self.submit()?;
                    self.begin()?;
                    return self.try_resolve(regs);
                }
            };
            let buf = [vk::DescriptorBufferInfo { buffer: self.physical, offset: 0, range: vk::WHOLE_SIZE }];
            let img = [vk::DescriptorImageInfo { sampler: vk::Sampler::null(), image_view: view, image_layout: vk::ImageLayout::GENERAL }];
            let ubo = [vk::DescriptorBufferInfo { buffer: self.ring.buffer, offset: off, range: bytes.len() as u64 }];
            let writes = [
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(0).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&buf),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(1).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&img),
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(2).descriptor_type(vk::DescriptorType::UNIFORM_BUFFER).buffer_info(&ubo),
            ];
            unsafe {
                d.update_descriptor_sets(&writes, &[]);
                d.cmd_bind_pipeline(self.cmd, vk::PipelineBindPoint::COMPUTE, c.pipeline);
                d.cmd_bind_descriptor_sets(self.cmd, vk::PipelineBindPoint::COMPUTE, c.layout, 0, &[set], &[]);
                d.cmd_dispatch(self.cmd, w.div_ceil(8), h.div_ceil(8), 1);
            }
            let start = r.dest_base & 0x1FFF_FFFF;
            let end = start + r.dest_pitch.max(1) * r.dest_height.max(1) * (1 << log_bpp);
            self.pending.push((start, end));
            self.resolve_gen += 1;
            self.resolved.push((start, end, self.resolve_gen));
            self.barrier();
        } else if copy && w > 0 && h > 0 && sx >= 0 && sy >= 0 {
            let w = w.min(iw.saturating_sub(sx as u32));
            let h = h.min(ih.saturating_sub(sy as u32));
            let bpp = format_bytes(format) as u64;
            let size = w as u64 * h as u64 * bpp;
            let offset = match self.readback.alloc(size, 16) {
                Some(o) => o,
                None => {
                    self.submit()?;
                    self.begin()?;
                    self.readback.alloc(size, 16).ok_or_else(|| anyhow!("resolve of {size} bytes doesn't fit the readback buffer"))?
                }
            };
            let region = vk::BufferImageCopy::default()
                .buffer_offset(offset)
                .image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1))
                .image_offset(vk::Offset3D { x: sx, y: sy, z: 0 })
                .image_extent(vk::Extent3D { width: w, height: h, depth: 1 });
            unsafe { self.gpu.device.cmd_copy_image_to_buffer(self.cmd, image, vk::ImageLayout::GENERAL, self.readback.buffer, &[region]) };
            let mut rr = r;
            rr.rect = (x0, y0, x0 + w as i32, y0 + h as i32);
            self.readbacks.push(Readback { resolve: rr, offset, width: w, height: h, format });
            let start = r.dest_base & 0x1FFF_FFFF;
            let bpp = resolve::dest_bpp(r.dest.format).unwrap_or(4);
            self.resolve_gen += 1;
            self.resolved.push((start, start + r.dest_pitch.max(1) * r.dest_height.max(1) * bpp, self.resolve_gen));
            self.barrier();
        }
        // Clears after the copy.
        if r.control.color_clear || r.control.depth_clear {
            let color_key = {
                let ci = ColorInfo::decode(regs[regs::COLOR_INFO[(r.control.src_select & 3) as usize] as usize]);
                RtKey { base: ci.base, pitch: surface.pitch, format: ci.format, msaa: surface.msaa }
            };
            if r.control.color_clear && r.control.src_select < 4 {
                let img = self.render_target(color_key)?.image;
                let c = clear_color(color_key.format, regs[regs::RB_COLOR_CLEAR as usize], regs[regs::RB_COLOR_CLEAR_LO as usize]);
                let range = vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1);
                unsafe { self.gpu.device.cmd_clear_color_image(self.cmd, img, vk::ImageLayout::GENERAL, &c, &[range]) };
            }
            if r.control.depth_clear {
                let di = DepthInfo::decode(regs[regs::RB_DEPTH_INFO as usize]);
                let key = RtKey { base: di.base, pitch: surface.pitch, format: 0x100 | di.format, msaa: surface.msaa };
                let img = self.render_target(key)?.image;
                let v = regs[regs::RB_DEPTH_CLEAR as usize];
                let depth = if di.format == 0 { (v >> 8) as f32 / 16_777_215.0 } else { texture::float24_to_f32(v >> 8) };
                let range = vk::ImageSubresourceRange::default()
                    .aspect_mask(vk::ImageAspectFlags::DEPTH | vk::ImageAspectFlags::STENCIL)
                    .level_count(1)
                    .layer_count(1);
                unsafe {
                    self.gpu.device.cmd_clear_depth_stencil_image(
                        self.cmd,
                        img,
                        vk::ImageLayout::GENERAL,
                        &vk::ClearDepthStencilValue { depth, stencil: v & 0xFF },
                        &[range],
                    )
                };
            }
            self.barrier();
        }
        Ok(true)
    }
}

impl Backend for Renderer {
    fn draw(&mut self, regs: &[u32], shaders: &ShaderState, packet: &draw::DrawPacket) -> bool {
        let t0 = std::time::Instant::now();
        let r = self.try_draw(regs, shaders, packet);
        self.frame_stats.us_draw += t0.elapsed().as_micros() as u64;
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
        if let Err(e) = self.submit() {
            self.log_once(format!("submit failed: {e:#}"));
            self.recording = false;
            self.readbacks.clear();
            self.ring.head = 0;
            self.readback.head = 0;
        }
    }

    fn end_frame(&mut self, frame: u64) {
        self.frame = frame;
        let s = std::mem::take(&mut self.frame_stats);
        let line = format!(
            "frame {frame}: {} drawn, {} skipped (shader {}, other {}), {} no-op, {} resolves, {} pipelines, {} textures uploaded ({} hashed); {} submits ({} for textures); ms: draws {:.1} (textures {:.1}) resolves {:.1} submits {:.1}",
            s.drawn,
            s.skipped_shader + s.skipped_other,
            s.skipped_shader,
            s.skipped_other,
            s.noop,
            s.resolves,
            s.pipelines,
            s.textures_uploaded,
            s.textures_hashed,
            s.submits,
            s.texture_waits,
            s.us_draw as f64 / 1000.0,
            s.us_texture as f64 / 1000.0,
            s.us_resolve as f64 / 1000.0,
            s.us_submit as f64 / 1000.0,
        );
        if frame <= 5 || frame % 150 == 0 {
            tracing::info!("[vk] {line}");
        } else {
            tracing::debug!("[vk] {line}");
        }
        // Every texture is checked again next frame anyway.
        self.resolved.clear();
    }

    fn summary(&self) -> String {
        self.stats_line()
    }
}

impl Renderer {
    pub fn stats_line(&self) -> String {
        let s = self.stats;
        format!(
            "{} drawn, {} skipped for shaders, {} skipped otherwise, {} no-op, {} resolves, {} pipelines, {} texture uploads, {} submits; {} shaders translated, {} failed",
            s.drawn,
            s.skipped_shader,
            s.skipped_other,
            s.noop,
            s.resolves,
            s.pipelines,
            s.textures_uploaded,
            s.submits,
            self.translations.translated,
            self.translations.failed
        )
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        unsafe {
            let d = &self.gpu.device;
            let _ = d.device_wait_idle();
            for (_, p) in self.pipelines.drain() {
                d.destroy_pipeline(p, None);
            }
            for (_, m) in self.modules.drain() {
                d.destroy_shader_module(m, None);
            }
            for m in self.test_modules.take().into_iter().flatten() {
                d.destroy_shader_module(m, None);
            }
            d.destroy_shader_module(self.gs, None);
            if let Some(c) = self.resolve_cs.take() {
                d.destroy_pipeline(c.pipeline, None);
                d.destroy_shader_module(c.module, None);
                d.destroy_pipeline_layout(c.layout, None);
                d.destroy_descriptor_set_layout(c.set_layout, None);
                d.destroy_descriptor_pool(c.pool, None);
            }
            for (_, rt) in self.rts.drain() {
                d.destroy_image_view(rt.view, None);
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
            for (img, mem, view) in self.dummy {
                d.destroy_image_view(view, None);
                d.destroy_image(img, None);
                d.free_memory(mem, None);
            }
            for (_, s) in self.samplers.drain() {
                d.destroy_sampler(s, None);
            }
            d.destroy_sampler(self.dummy_sampler, None);
            d.destroy_descriptor_pool(self.pool, None);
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
            d.destroy_fence(self.fence, None);
            d.destroy_command_pool(self.cmd_pool, None);
        }
    }
}

pub fn create() -> Result<Box<Renderer>> {
    Renderer::new().map(Box::new).context("creating the Vulkan renderer")
}
