//! Graphics pipeline libraries (`VK_EXT_graphics_pipeline_library`).
//!
//! A pipeline is linked from four parts, each cached by what it depends
//! on: vertex input (the topology), pre-rasterization (the vertex shader),
//! fragment shader (the pixel shader and sample count) and fragment output
//! (target formats, write masks, blend). A new render state or target
//! format then costs a small output part and a fast link (no link-time
//! optimisation), not a whole pipeline compile, and the parts with the
//! shaders in them are compiled once per shader. The parts are shared
//! with the startup workers (`prebuild`, `pack`), so what they build draws
//! use. Fast-linked pipelines cost the GPU about a tenth more, so each one
//! is linked again with link-time optimisation on a thread of its own
//! (`Optimizer`) and swapped in when ready (`ITC_PIPELINE_OPTIMIZE=0` off);
//! the startup prebuild links optimised straight away.
//! The pack also builds a generic pre-rasterization part for each of its
//! vertex shaders (`xenos::generic`: fetch layout from push constants). A
//! patched vertex shader without a part of its own is drawn with its
//! generic one at first (`link_generic`), and its own part is compiled by
//! the optimised link that replaces that pipeline.
//! Without the extension (or `ITC_PIPELINE_LIBRARIES=0`) pipelines are
//! created whole (`create_graphics_pipeline`), from the same state helpers.

use super::{BlendControl, PipelineKey, ShaderId, blend_factor, blend_op};
use crate::gpu::draw::Topology;
use crate::gpu::fx::HashMap;
use anyhow::{Result, anyhow};
use ash::vk;
use std::sync::Mutex;

/// Dynamic state of the pre-rasterization part.
pub(super) const PRE_RASTER_DYNAMIC: [vk::DynamicState; 5] =
    [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR, vk::DynamicState::CULL_MODE, vk::DynamicState::FRONT_FACE, vk::DynamicState::DEPTH_BIAS];

/// Dynamic state of the fragment shader part (depth and stencil).
pub(super) const FRAGMENT_DYNAMIC: [vk::DynamicState; 8] = [
    vk::DynamicState::STENCIL_COMPARE_MASK,
    vk::DynamicState::STENCIL_WRITE_MASK,
    vk::DynamicState::STENCIL_REFERENCE,
    vk::DynamicState::DEPTH_TEST_ENABLE,
    vk::DynamicState::DEPTH_WRITE_ENABLE,
    vk::DynamicState::DEPTH_COMPARE_OP,
    vk::DynamicState::STENCIL_TEST_ENABLE,
    vk::DynamicState::STENCIL_OP,
];

/// Dynamic state of the fragment output part.
pub(super) const OUTPUT_DYNAMIC: [vk::DynamicState; 1] = [vk::DynamicState::BLEND_CONSTANTS];

/// The Vulkan topology and primitive restart for a draw topology.
pub(super) fn topology(t: Topology) -> (vk::PrimitiveTopology, bool) {
    match t {
        Topology::PointList => (vk::PrimitiveTopology::POINT_LIST, false),
        Topology::LineList => (vk::PrimitiveTopology::LINE_LIST, false),
        Topology::LineStrip => (vk::PrimitiveTopology::LINE_STRIP, true),
        Topology::TriangleList | Topology::RectList => (vk::PrimitiveTopology::TRIANGLE_LIST, false),
        Topology::TriangleStrip => (vk::PrimitiveTopology::TRIANGLE_STRIP, true),
    }
}

/// The four colour attachments' write masks and blend state.
pub(super) fn blend_attachments(key: &PipelineKey) -> [vk::PipelineColorBlendAttachmentState; 4] {
    std::array::from_fn(|i| {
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
}

/// The rasterization state (everything else in it is dynamic).
pub(super) fn rasterization() -> vk::PipelineRasterizationStateCreateInfo<'static> {
    vk::PipelineRasterizationStateCreateInfo::default().polygon_mode(vk::PolygonMode::FILL).line_width(1.0).depth_bias_enable(true)
}

/// The fragment output part's key: `PipelineKey` without the shaders and
/// topology.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct OutputKey {
    colors: [vk::Format; 4],
    masks: [u32; 4],
    blend: [u32; 4],
    depth: vk::Format,
    samples: u32,
}

/// The parts made so far, and what making them needs.
pub(super) struct Libraries {
    device: ash::Device,
    layout: vk::PipelineLayout,
    gs: vk::ShaderModule,
    cache: vk::PipelineCache,
    vertex_input: Mutex<HashMap<Topology, vk::Pipeline>>,
    pre_raster: Mutex<HashMap<(ShaderId, bool), vk::Pipeline>>,
    /// Generic pre-rasterization parts by fetch layout key, options and
    /// rect list.
    generic: Mutex<HashMap<(u64, xenos::Options, bool), vk::Pipeline>>,
    fragment: Mutex<HashMap<(ShaderId, u32), vk::Pipeline>>,
    output: Mutex<HashMap<OutputKey, vk::Pipeline>>,
}

/// Creates one part (`flags`) from `info`, flagged as a library.
unsafe fn create_part(
    device: &ash::Device,
    cache: vk::PipelineCache,
    flags: vk::GraphicsPipelineLibraryFlagsEXT,
    info: vk::GraphicsPipelineCreateInfo,
) -> Result<vk::Pipeline> {
    let mut lib = vk::GraphicsPipelineLibraryCreateInfoEXT::default().flags(flags);
    let info = info.flags(vk::PipelineCreateFlags::LIBRARY_KHR | vk::PipelineCreateFlags::RETAIN_LINK_TIME_OPTIMIZATION_INFO_EXT).push_next(&mut lib);
    let t = std::time::Instant::now();
    let p = unsafe { device.create_graphics_pipelines(cache, &[info], None) }.map_err(|(_, e)| anyhow!("pipeline library {flags:?}: {e}"))?[0];
    tracing::debug!("[vk] pipeline part {flags:?}: {:.2} ms", t.elapsed().as_secs_f64() * 1000.0);
    Ok(p)
}

/// The cached part for `key`, or a new one from `make` (made outside the
/// lock: another thread making the same part at the same time loses its
/// copy).
fn get_or_make<K: std::hash::Hash + Eq + Copy>(
    map: &Mutex<HashMap<K, vk::Pipeline>>,
    device: &ash::Device,
    key: K,
    make: impl FnOnce() -> Result<vk::Pipeline>,
) -> Result<vk::Pipeline> {
    if let Some(p) = map.lock().unwrap().get(&key) {
        return Ok(*p);
    }
    let p = make()?;
    let mut m = map.lock().unwrap();
    if let Some(q) = m.get(&key) {
        unsafe { device.destroy_pipeline(p, None) };
        return Ok(*q);
    }
    m.insert(key, p);
    Ok(p)
}

impl Libraries {
    pub(super) fn new(device: ash::Device, layout: vk::PipelineLayout, gs: vk::ShaderModule, cache: vk::PipelineCache) -> Libraries {
        Libraries {
            device,
            layout,
            gs,
            cache,
            vertex_input: Mutex::default(),
            pre_raster: Mutex::default(),
            generic: Mutex::default(),
            fragment: Mutex::default(),
            output: Mutex::default(),
        }
    }

    fn vertex_input(&self, t: Topology) -> Result<vk::Pipeline> {
        get_or_make(&self.vertex_input, &self.device, t, || {
            let (topology, restart) = topology(t);
            let vi = vk::PipelineVertexInputStateCreateInfo::default();
            let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(topology).primitive_restart_enable(restart);
            let info = vk::GraphicsPipelineCreateInfo::default().vertex_input_state(&vi).input_assembly_state(&ia);
            unsafe { create_part(&self.device, self.cache, vk::GraphicsPipelineLibraryFlagsEXT::VERTEX_INPUT_INTERFACE, info) }
        })
    }

    fn pre_raster(&self, id: ShaderId, rect: bool, vs: vk::ShaderModule) -> Result<vk::Pipeline> {
        get_or_make(&self.pre_raster, &self.device, (id, rect), || self.make_pre_raster(rect, vs))
    }

    /// Whether the vertex shader `id` has its pre-rasterization part.
    pub(super) fn has_pre_raster(&self, id: ShaderId, rect: bool) -> bool {
        self.pre_raster.lock().unwrap().contains_key(&(id, rect))
    }

    /// Builds the generic pre-rasterization part for fetch layout `key`,
    /// `opts` and `rect` lists from its generic translation `vs`.
    pub(super) fn add_generic(&self, key: u64, opts: xenos::Options, rect: bool, vs: vk::ShaderModule) -> Result<()> {
        get_or_make(&self.generic, &self.device, (key, opts, rect), || self.make_pre_raster(rect, vs)).map(|_| ())
    }

    /// The generic pre-rasterization part for fetch layout `key`, if built.
    pub(super) fn generic(&self, key: u64, opts: xenos::Options, rect: bool) -> Option<vk::Pipeline> {
        self.generic.lock().unwrap().get(&(key, opts, rect)).copied()
    }

    fn make_pre_raster(&self, rect: bool, vs: vk::ShaderModule) -> Result<vk::Pipeline> {
        {
            let mut stages = vec![vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(vs).name(c"main")];
            if rect {
                stages.push(vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::GEOMETRY).module(self.gs).name(c"main"));
            }
            let vp = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
            let rs = rasterization();
            let dy = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&PRE_RASTER_DYNAMIC);
            let mut rendering = vk::PipelineRenderingCreateInfo::default();
            let info = vk::GraphicsPipelineCreateInfo::default()
                .stages(&stages)
                .viewport_state(&vp)
                .rasterization_state(&rs)
                .dynamic_state(&dy)
                .layout(self.layout)
                .push_next(&mut rendering);
            unsafe { create_part(&self.device, self.cache, vk::GraphicsPipelineLibraryFlagsEXT::PRE_RASTERIZATION_SHADERS, info) }
        }
    }

    pub(super) fn fragment(&self, id: ShaderId, samples: u32, ps: vk::ShaderModule) -> Result<vk::Pipeline> {
        get_or_make(&self.fragment, &self.device, (id, samples), || {
            let stages = [vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(ps).name(c"main")];
            let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::from_raw(samples.max(1)));
            let ds = vk::PipelineDepthStencilStateCreateInfo::default();
            let dy = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&FRAGMENT_DYNAMIC);
            let mut rendering = vk::PipelineRenderingCreateInfo::default();
            let info = vk::GraphicsPipelineCreateInfo::default()
                .stages(&stages)
                .multisample_state(&ms)
                .depth_stencil_state(&ds)
                .dynamic_state(&dy)
                .layout(self.layout)
                .push_next(&mut rendering);
            unsafe { create_part(&self.device, self.cache, vk::GraphicsPipelineLibraryFlagsEXT::FRAGMENT_SHADER, info) }
        })
    }

    fn output(&self, key: &PipelineKey) -> Result<vk::Pipeline> {
        let k = OutputKey { colors: key.colors, masks: key.masks, blend: key.blend, depth: key.depth, samples: key.samples };
        get_or_make(&self.output, &self.device, k, || {
            let attachments = blend_attachments(key);
            let cb = vk::PipelineColorBlendStateCreateInfo::default().attachments(&attachments);
            let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::from_raw(key.samples.max(1)));
            let dy = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&OUTPUT_DYNAMIC);
            let has_stencil = key.depth != vk::Format::UNDEFINED;
            let mut rendering = vk::PipelineRenderingCreateInfo::default()
                .color_attachment_formats(&key.colors)
                .depth_attachment_format(key.depth)
                .stencil_attachment_format(if has_stencil { key.depth } else { vk::Format::UNDEFINED });
            let info = vk::GraphicsPipelineCreateInfo::default().color_blend_state(&cb).multisample_state(&ms).dynamic_state(&dy).push_next(&mut rendering);
            unsafe { create_part(&self.device, self.cache, vk::GraphicsPipelineLibraryFlagsEXT::FRAGMENT_OUTPUT_INTERFACE, info) }
        })
    }

    /// The pipeline for `key`: its four parts (made if new) linked, fast or
    /// `optimised`.
    pub(super) fn link(&self, key: &PipelineKey, vs: vk::ShaderModule, ps: vk::ShaderModule, optimised: bool) -> Result<vk::Pipeline> {
        let pre = self.pre_raster(key.vs, key.topology == Topology::RectList, vs)?;
        self.link_parts(key, pre, ps, optimised)
    }

    /// The pipeline for `key` with the generic pre-rasterization part
    /// `generic` in place of its vertex shader's, fast-linked.
    pub(super) fn link_generic(&self, key: &PipelineKey, generic: vk::Pipeline, ps: vk::ShaderModule) -> Result<vk::Pipeline> {
        self.link_parts(key, generic, ps, false)
    }

    fn link_parts(&self, key: &PipelineKey, pre: vk::Pipeline, ps: vk::ShaderModule, optimised: bool) -> Result<vk::Pipeline> {
        let parts = [self.vertex_input(key.topology)?, pre, self.fragment(key.ps, key.samples, ps)?, self.output(key)?];
        let mut libs = vk::PipelineLibraryCreateInfoKHR::default().libraries(&parts);
        let flags = if optimised { vk::PipelineCreateFlags::LINK_TIME_OPTIMIZATION_EXT } else { vk::PipelineCreateFlags::empty() };
        let info = vk::GraphicsPipelineCreateInfo::default().flags(flags).layout(self.layout).push_next(&mut libs);
        let t = std::time::Instant::now();
        let p = unsafe { self.device.create_graphics_pipelines(self.cache, &[info], None) }.map_err(|(_, e)| anyhow!("linking a pipeline: {e}"))?[0];
        tracing::debug!("[vk] pipeline {}link: {:.2} ms", if optimised { "optimised " } else { "" }, t.elapsed().as_secs_f64() * 1000.0);
        Ok(p)
    }

    /// Parts made so far (vertex input, pre-rasterization, generic
    /// pre-rasterization, fragment shader, fragment output).
    pub(super) fn counts(&self) -> [usize; 5] {
        [
            self.vertex_input.lock().unwrap().len(),
            self.pre_raster.lock().unwrap().len(),
            self.generic.lock().unwrap().len(),
            self.fragment.lock().unwrap().len(),
            self.output.lock().unwrap().len(),
        ]
    }

    /// Destroys every part (the device is idle; linked pipelines don't need
    /// them).
    pub(super) fn destroy(&self) {
        for p in self.vertex_input.lock().unwrap().drain().map(|(_, p)| p).chain(self.pre_raster.lock().unwrap().drain().map(|(_, p)| p)) {
            unsafe { self.device.destroy_pipeline(p, None) };
        }
        for (_, p) in self.generic.lock().unwrap().drain() {
            unsafe { self.device.destroy_pipeline(p, None) };
        }
        for p in self.fragment.lock().unwrap().drain().map(|(_, p)| p).chain(self.output.lock().unwrap().drain().map(|(_, p)| p)) {
            unsafe { self.device.destroy_pipeline(p, None) };
        }
    }
}

/// Whether fast-linked pipelines get an optimised link in the background.
pub(super) fn optimise() -> bool {
    std::env::var("ITC_PIPELINE_OPTIMIZE").map_or(true, |v| v != "0")
}

/// Generic vertex parts (`ITC_GENERIC_FETCH`): None off (`0`), else
/// whether pipelines drawn with them are kept rather than replaced by
/// their own (`keep`, for comparing the two).
pub(super) fn generic_fetch() -> Option<bool> {
    match std::env::var("ITC_GENERIC_FETCH").as_deref() {
        Ok("0") => None,
        Ok("keep") => Some(true),
        _ => Some(false),
    }
}

/// Optimised links on a thread of their own: `request` a pipeline, `take`
/// the ones ready.
pub(super) struct Optimizer {
    send: Option<std::sync::mpsc::Sender<(PipelineKey, vk::ShaderModule, vk::ShaderModule)>>,
    done: std::sync::Arc<Mutex<Vec<(PipelineKey, vk::Pipeline)>>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Optimizer {
    pub(super) fn start(libraries: std::sync::Arc<Libraries>) -> Optimizer {
        let (send, recv) = std::sync::mpsc::channel::<(PipelineKey, vk::ShaderModule, vk::ShaderModule)>();
        let done = std::sync::Arc::new(Mutex::new(Vec::new()));
        let d = done.clone();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let s = stop.clone();
        let thread = std::thread::Builder::new()
            .name("itc-optimise".into())
            .spawn(move || {
                for (key, vs, ps) in recv {
                    if s.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    match libraries.link(&key, vs, ps, true) {
                        Ok(p) => d.lock().unwrap().push((key, p)),
                        Err(e) => tracing::warn!("[vk] optimised link {:?}/{:?}: {e:#}", key.vs, key.ps),
                    }
                }
            })
            .ok();
        Optimizer { send: Some(send), done, stop, thread }
    }

    /// Links `key` optimised (its shader modules live until the renderer
    /// goes, after `finish`).
    pub(super) fn request(&self, key: PipelineKey, vs: vk::ShaderModule, ps: vk::ShaderModule) {
        if let Some(s) = &self.send {
            let _ = s.send((key, vs, ps));
        }
    }

    pub(super) fn take(&self) -> Vec<(PipelineKey, vk::Pipeline)> {
        std::mem::take(&mut *self.done.lock().unwrap())
    }

    /// Stops after the link in progress; the pipelines not taken are
    /// returned for destruction.
    pub(super) fn finish(&mut self) -> Vec<(PipelineKey, vk::Pipeline)> {
        self.send = None;
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        self.take()
    }
}
