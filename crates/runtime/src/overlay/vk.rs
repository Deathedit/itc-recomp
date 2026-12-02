//! The overlay's Vulkan side.
//!
//! - `OverlayRenderer`: a render pass over the swapchain image after the
//!   game's frame is blitted (load, draw, then the final layout), one
//!   pipeline (WGSL through naga), the RGBA8 atlas (dirty rows copied from
//!   a staging buffer), a host-visible vertex buffer of quads. Premultiplied
//!   "over" blending, nearest sampling. Nothing is recorded when the
//!   overlay has nothing to show.
//! - `GpuTimer`: timestamps around the renderer's command buffers; the busy
//!   time feeds the stats panel's GPU %.
//! - `renderer_frame`: the renderer's per-frame counters, VRAM
//!   (VK_EXT_memory_budget) and the device's Vulkan version.

use super::draw::{ATLAS, Atlas, DrawList};
use anyhow::{Result, anyhow};
use ash::vk;
use std::collections::VecDeque;

const SHADER: &str = r#"
struct Pc { size: vec2<f32>, inv_atlas: f32, pad: f32 };
var<immediate> pc: Pc;

struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
};

@vertex
fn vs(@location(0) pos: vec2<f32>, @location(1) uv: vec2<f32>, @location(2) color: vec4<f32>) -> VOut {
    var o: VOut;
    o.pos = vec4<f32>(pos / pc.size * 2.0 - vec2<f32>(1.0, 1.0), 0.0, 1.0);
    o.uv = uv * pc.inv_atlas;
    o.color = color;
    return o;
}

@group(0) @binding(0) var atlas: texture_2d<f32>;
@group(0) @binding(1) var samp: sampler;

@fragment
fn fs(i: VOut) -> @location(0) vec4<f32> {
    return textureSample(atlas, samp, i.uv) * i.color;
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct Vertex {
    pos: [f32; 2],
    uv: [f32; 2],
    color: [u8; 4],
}

fn compile() -> Result<Vec<u32>> {
    let module = naga::front::wgsl::parse_str(SHADER).map_err(|e| anyhow!("overlay WGSL: {}", e.emit_to_string(SHADER)))?;
    let info = naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::all())
        .validate(&module)
        .map_err(|e| anyhow!("overlay WGSL: {}", e.emit_to_string(SHADER)))?;
    let opts = naga::back::spv::Options { lang_version: (1, 0), flags: naga::back::spv::WriterFlags::empty(), ..Default::default() };
    naga::back::spv::write_vec(&module, &info, &opts, None).map_err(|e| anyhow!("overlay SPIR-V: {e}"))
}

struct Buffer {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    ptr: *mut u8,
    size: u64,
}

pub(crate) fn memory_type(props: &vk::PhysicalDeviceMemoryProperties, bits: u32, flags: vk::MemoryPropertyFlags) -> Result<u32> {
    (0..props.memory_type_count)
        .find(|&i| bits & (1 << i) != 0 && props.memory_types[i as usize].property_flags.contains(flags))
        .ok_or_else(|| anyhow!("no memory type {flags:?}"))
}

pub struct OverlayRenderer {
    device: ash::Device,
    props: vk::PhysicalDeviceMemoryProperties,
    format: vk::Format,
    final_layout: vk::ImageLayout,
    render_pass: vk::RenderPass,
    set_layout: vk::DescriptorSetLayout,
    pipeline_layout: vk::PipelineLayout,
    pipeline: vk::Pipeline,
    pool: vk::DescriptorPool,
    set: vk::DescriptorSet,
    sampler: vk::Sampler,
    atlas_image: vk::Image,
    atlas_memory: vk::DeviceMemory,
    atlas_view: vk::ImageView,
    /// The atlas generation on the GPU (0: never uploaded).
    uploaded: u64,
    staging: Buffer,
    vertices: Option<Buffer>,
    indices: Option<Buffer>,
    targets: Vec<(vk::ImageView, vk::Framebuffer)>,
    extent: vk::Extent2D,
    /// Microseconds spent building + recording, over the last frames (for the docs' cost figure).
    pub last_us: u64,
}

impl OverlayRenderer {
    /// For images of `format` that are in TRANSFER_DST_OPTIMAL when
    /// `record` runs and should end in `final_layout`.
    pub fn new(instance: &ash::Instance, physical: vk::PhysicalDevice, device: &ash::Device, format: vk::Format, final_layout: vk::ImageLayout) -> Result<OverlayRenderer> {
        unsafe {
            let d = device;
            let props = instance.get_physical_device_memory_properties(physical);
            let render_pass = Self::make_render_pass(d, format, final_layout)?;
            let bindings = [
                vk::DescriptorSetLayoutBinding::default()
                    .binding(0)
                    .descriptor_type(vk::DescriptorType::SAMPLED_IMAGE)
                    .descriptor_count(1)
                    .stage_flags(vk::ShaderStageFlags::FRAGMENT),
                vk::DescriptorSetLayoutBinding::default().binding(1).descriptor_type(vk::DescriptorType::SAMPLER).descriptor_count(1).stage_flags(vk::ShaderStageFlags::FRAGMENT),
            ];
            let set_layout = d.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&bindings), None)?;
            let ranges = [vk::PushConstantRange::default().stage_flags(vk::ShaderStageFlags::VERTEX).size(16)];
            let layouts = [set_layout];
            let pipeline_layout = d.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&layouts).push_constant_ranges(&ranges), None)?;
            let spirv = compile()?;
            let module = d.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&spirv), None)?;
            let pipeline = Self::make_pipeline(d, module, pipeline_layout, render_pass);
            d.destroy_shader_module(module, None);
            let pipeline = pipeline?;
            let sizes = [
                vk::DescriptorPoolSize { ty: vk::DescriptorType::SAMPLED_IMAGE, descriptor_count: 1 },
                vk::DescriptorPoolSize { ty: vk::DescriptorType::SAMPLER, descriptor_count: 1 },
            ];
            let pool = d.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(1).pool_sizes(&sizes), None)?;
            let set = d.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(pool).set_layouts(&layouts))?[0];
            let sampler = d.create_sampler(
                &vk::SamplerCreateInfo::default()
                    .mag_filter(vk::Filter::NEAREST)
                    .min_filter(vk::Filter::NEAREST)
                    .mipmap_mode(vk::SamplerMipmapMode::NEAREST)
                    .address_mode_u(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_v(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .address_mode_w(vk::SamplerAddressMode::CLAMP_TO_EDGE)
                    .max_lod(0.0),
                None,
            )?;
            let atlas_image = d.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(vk::Format::R8G8B8A8_UNORM)
                    .extent(vk::Extent3D { width: ATLAS, height: ATLAS, depth: 1 })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED),
                None,
            )?;
            let req = d.get_image_memory_requirements(atlas_image);
            let atlas_memory = d.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(memory_type(&props, req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)?),
                None,
            )?;
            d.bind_image_memory(atlas_image, atlas_memory, 0)?;
            let atlas_view = d.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(atlas_image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(vk::Format::R8G8B8A8_UNORM)
                    .subresource_range(vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1)),
                None,
            )?;
            let image_info = [vk::DescriptorImageInfo::default().image_view(atlas_view).image_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)];
            let sampler_info = [vk::DescriptorImageInfo::default().sampler(sampler)];
            d.update_descriptor_sets(
                &[
                    vk::WriteDescriptorSet::default().dst_set(set).dst_binding(0).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&image_info),
                    vk::WriteDescriptorSet::default().dst_set(set).dst_binding(1).descriptor_type(vk::DescriptorType::SAMPLER).image_info(&sampler_info),
                ],
                &[],
            );
            let staging = Self::make_buffer(d, &props, (ATLAS * ATLAS * 4) as u64, vk::BufferUsageFlags::TRANSFER_SRC)?;
            Ok(OverlayRenderer {
                device: d.clone(),
                props,
                format,
                final_layout,
                render_pass,
                set_layout,
                pipeline_layout,
                pipeline,
                pool,
                set,
                sampler,
                atlas_image,
                atlas_memory,
                atlas_view,
                uploaded: 0,
                staging,
                vertices: None,
                indices: None,
                targets: Vec::new(),
                extent: vk::Extent2D::default(),
                last_us: 0,
            })
        }
    }

    unsafe fn make_render_pass(d: &ash::Device, format: vk::Format, final_layout: vk::ImageLayout) -> Result<vk::RenderPass> {
        let att = [vk::AttachmentDescription::default()
            .format(format)
            .samples(vk::SampleCountFlags::TYPE_1)
            .load_op(vk::AttachmentLoadOp::LOAD)
            .store_op(vk::AttachmentStoreOp::STORE)
            .stencil_load_op(vk::AttachmentLoadOp::DONT_CARE)
            .stencil_store_op(vk::AttachmentStoreOp::DONT_CARE)
            .initial_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .final_layout(final_layout)];
        let refs = [vk::AttachmentReference::default().attachment(0).layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)];
        let sub = [vk::SubpassDescription::default().pipeline_bind_point(vk::PipelineBindPoint::GRAPHICS).color_attachments(&refs)];
        let deps = [
            // The blit (and the atlas upload) before the overlay.
            vk::SubpassDependency::default()
                .src_subpass(vk::SUBPASS_EXTERNAL)
                .dst_subpass(0)
                .src_stage_mask(vk::PipelineStageFlags::TRANSFER)
                .dst_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT | vk::PipelineStageFlags::FRAGMENT_SHADER)
                .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                .dst_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_READ | vk::AccessFlags::COLOR_ATTACHMENT_WRITE | vk::AccessFlags::SHADER_READ),
            // Then present (or a copy out, for tests).
            vk::SubpassDependency::default()
                .src_subpass(0)
                .dst_subpass(vk::SUBPASS_EXTERNAL)
                .src_stage_mask(vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT)
                .dst_stage_mask(vk::PipelineStageFlags::TRANSFER | vk::PipelineStageFlags::BOTTOM_OF_PIPE)
                .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                .dst_access_mask(vk::AccessFlags::TRANSFER_READ),
        ];
        Ok(unsafe { d.create_render_pass(&vk::RenderPassCreateInfo::default().attachments(&att).subpasses(&sub).dependencies(&deps), None)? })
    }

    unsafe fn make_pipeline(d: &ash::Device, module: vk::ShaderModule, layout: vk::PipelineLayout, rp: vk::RenderPass) -> Result<vk::Pipeline> {
        let stages = [
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(module).name(c"vs"),
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(module).name(c"fs"),
        ];
        let vb = [vk::VertexInputBindingDescription::default().binding(0).stride(std::mem::size_of::<Vertex>() as u32).input_rate(vk::VertexInputRate::VERTEX)];
        let va = [
            vk::VertexInputAttributeDescription::default().location(0).binding(0).format(vk::Format::R32G32_SFLOAT).offset(0),
            vk::VertexInputAttributeDescription::default().location(1).binding(0).format(vk::Format::R32G32_SFLOAT).offset(8),
            vk::VertexInputAttributeDescription::default().location(2).binding(0).format(vk::Format::R8G8B8A8_UNORM).offset(16),
        ];
        let vi = vk::PipelineVertexInputStateCreateInfo::default().vertex_binding_descriptions(&vb).vertex_attribute_descriptions(&va);
        let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let vp = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
        let rs = vk::PipelineRasterizationStateCreateInfo::default().polygon_mode(vk::PolygonMode::FILL).cull_mode(vk::CullModeFlags::NONE).line_width(1.0);
        let ms = vk::PipelineMultisampleStateCreateInfo::default().rasterization_samples(vk::SampleCountFlags::TYPE_1);
        let blend = [vk::PipelineColorBlendAttachmentState::default()
            .blend_enable(true)
            .src_color_blend_factor(vk::BlendFactor::ONE)
            .dst_color_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .color_blend_op(vk::BlendOp::ADD)
            .src_alpha_blend_factor(vk::BlendFactor::ONE)
            .dst_alpha_blend_factor(vk::BlendFactor::ONE_MINUS_SRC_ALPHA)
            .alpha_blend_op(vk::BlendOp::ADD)
            .color_write_mask(vk::ColorComponentFlags::RGBA)];
        let cb = vk::PipelineColorBlendStateCreateInfo::default().attachments(&blend);
        let dyn_states = [vk::DynamicState::VIEWPORT, vk::DynamicState::SCISSOR];
        let ds = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dyn_states);
        let info = vk::GraphicsPipelineCreateInfo::default()
            .stages(&stages)
            .vertex_input_state(&vi)
            .input_assembly_state(&ia)
            .viewport_state(&vp)
            .rasterization_state(&rs)
            .multisample_state(&ms)
            .color_blend_state(&cb)
            .dynamic_state(&ds)
            .layout(layout)
            .render_pass(rp);
        unsafe { d.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None) }.map(|p| p[0]).map_err(|(_, e)| anyhow!("overlay pipeline: {e}"))
    }

    unsafe fn make_buffer(d: &ash::Device, props: &vk::PhysicalDeviceMemoryProperties, size: u64, usage: vk::BufferUsageFlags) -> Result<Buffer> {
        unsafe {
            let buffer = d.create_buffer(&vk::BufferCreateInfo::default().size(size).usage(usage), None)?;
            let req = d.get_buffer_memory_requirements(buffer);
            let memory = d.allocate_memory(
                &vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(memory_type(
                    props,
                    req.memory_type_bits,
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                )?),
                None,
            )?;
            d.bind_buffer_memory(buffer, memory, 0)?;
            let ptr = d.map_memory(memory, 0, size, vk::MemoryMapFlags::empty())? as *mut u8;
            Ok(Buffer { buffer, memory, ptr, size })
        }
    }

    unsafe fn free_buffer(&self, b: Buffer) {
        unsafe {
            self.device.unmap_memory(b.memory);
            self.device.destroy_buffer(b.buffer, None);
            self.device.free_memory(b.memory, None);
        }
    }

    /// The images `record` draws into (the swapchain's), after every
    /// swapchain (re)creation. The caller has waited for the device.
    pub fn set_targets(&mut self, images: &[vk::Image], format: vk::Format, extent: vk::Extent2D) -> Result<()> {
        unsafe {
            for (v, f) in self.targets.drain(..) {
                self.device.destroy_framebuffer(f, None);
                self.device.destroy_image_view(v, None);
            }
            if format != self.format {
                self.device.destroy_render_pass(self.render_pass, None);
                self.render_pass = Self::make_render_pass(&self.device, format, self.final_layout)?;
                self.device.destroy_pipeline(self.pipeline, None);
                let spirv = compile()?;
                let module = self.device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(&spirv), None)?;
                let p = Self::make_pipeline(&self.device, module, self.pipeline_layout, self.render_pass);
                self.device.destroy_shader_module(module, None);
                self.pipeline = p?;
                self.format = format;
            }
            for &image in images {
                let view = self.device.create_image_view(
                    &vk::ImageViewCreateInfo::default()
                        .image(image)
                        .view_type(vk::ImageViewType::TYPE_2D)
                        .format(format)
                        .subresource_range(vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1)),
                    None,
                )?;
                let views = [view];
                let fb = self.device.create_framebuffer(
                    &vk::FramebufferCreateInfo::default().render_pass(self.render_pass).attachments(&views).width(extent.width).height(extent.height).layers(1),
                    None,
                )?;
                self.targets.push((view, fb));
            }
            self.extent = extent;
        }
        Ok(())
    }

    /// Records the overlay over target `index` (in TRANSFER_DST_OPTIMAL),
    /// leaving it in the final layout. False (nothing recorded, the image
    /// untouched) when the overlay shows nothing.
    pub fn record(&mut self, cmd: vk::CommandBuffer, index: usize) -> bool {
        if index >= self.targets.len() || self.extent.width == 0 {
            return false;
        }
        let t0 = std::time::Instant::now();
        let extent = self.extent;
        let mut quads = 0;
        let r = super::with_draw(extent.width, extent.height, |list, atlas| {
            quads = list.quads.len();
            self.record_list(cmd, index, list, atlas)
        });
        self.last_us = t0.elapsed().as_micros() as u64;
        if r.is_some() {
            super::cost("build + record", t0.elapsed().as_secs_f64() * 1e6, quads);
        }
        match r {
            Some(Ok(())) => true,
            Some(Err(e)) => {
                tracing::warn!("[overlay] {e:#}");
                false
            }
            None => false,
        }
    }

    fn ensure_vertices(&mut self, quads: usize) -> Result<()> {
        if self.vertices.as_ref().is_some_and(|b| b.size >= (quads * 4 * std::mem::size_of::<Vertex>()) as u64) {
            return Ok(());
        }
        let cap = quads.next_power_of_two().max(1024);
        unsafe {
            // The caller (the window) waited for its last submit.
            if let Some(b) = self.vertices.take() {
                self.free_buffer(b);
            }
            if let Some(b) = self.indices.take() {
                self.free_buffer(b);
            }
            let v = Self::make_buffer(&self.device, &self.props, (cap * 4 * std::mem::size_of::<Vertex>()) as u64, vk::BufferUsageFlags::VERTEX_BUFFER)?;
            let i = Self::make_buffer(&self.device, &self.props, (cap * 6 * 4) as u64, vk::BufferUsageFlags::INDEX_BUFFER)?;
            let idx = std::slice::from_raw_parts_mut(i.ptr as *mut u32, cap * 6);
            for q in 0..cap as u32 {
                idx[q as usize * 6..q as usize * 6 + 6].copy_from_slice(&[q * 4, q * 4 + 1, q * 4 + 2, q * 4 + 2, q * 4 + 1, q * 4 + 3]);
            }
            self.vertices = Some(v);
            self.indices = Some(i);
        }
        Ok(())
    }

    pub(crate) fn record_list(&mut self, cmd: vk::CommandBuffer, index: usize, list: &DrawList, atlas: &mut Atlas) -> Result<()> {
        let d = self.device.clone();
        self.ensure_vertices(list.quads.len())?;
        unsafe {
            let range = vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1);
            // The atlas: whole on a new generation, else the dirty rows.
            let rows = if self.uploaded != atlas.generation { Some((0, ATLAS)) } else { atlas.dirty };
            if let Some((y0, y1)) = rows {
                let (o, n) = ((y0 * ATLAS * 4) as usize, ((y1 - y0) * ATLAS * 4) as usize);
                std::ptr::copy_nonoverlapping(atlas.pixels[o..o + n].as_ptr(), self.staging.ptr.add(o), n);
                let old = if self.uploaded == 0 { vk::ImageLayout::UNDEFINED } else { vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL };
                let to_dst = vk::ImageMemoryBarrier::default()
                    .image(self.atlas_image)
                    .old_layout(old)
                    .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .src_access_mask(vk::AccessFlags::SHADER_READ)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .subresource_range(range);
                d.cmd_pipeline_barrier(cmd, vk::PipelineStageFlags::FRAGMENT_SHADER, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[], &[to_dst]);
                let copy = vk::BufferImageCopy::default()
                    .buffer_offset(o as u64)
                    .image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1))
                    .image_offset(vk::Offset3D { x: 0, y: y0 as i32, z: 0 })
                    .image_extent(vk::Extent3D { width: ATLAS, height: y1 - y0, depth: 1 });
                d.cmd_copy_buffer_to_image(cmd, self.staging.buffer, self.atlas_image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &[copy]);
                let to_read = vk::ImageMemoryBarrier::default()
                    .image(self.atlas_image)
                    .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
                    .dst_access_mask(vk::AccessFlags::SHADER_READ)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .subresource_range(range);
                d.cmd_pipeline_barrier(cmd, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::FRAGMENT_SHADER, vk::DependencyFlags::empty(), &[], &[], &[to_read]);
                self.uploaded = atlas.generation;
                atlas.dirty = None;
            }
            // Vertices.
            let vb = self.vertices.as_ref().unwrap();
            let verts = std::slice::from_raw_parts_mut(vb.ptr as *mut Vertex, list.quads.len() * 4);
            for (i, q) in list.quads.iter().enumerate() {
                verts[i * 4] = Vertex { pos: [q.x0, q.y0], uv: [q.u0, q.v0], color: q.left };
                verts[i * 4 + 1] = Vertex { pos: [q.x1, q.y0], uv: [q.u1, q.v0], color: q.right };
                verts[i * 4 + 2] = Vertex { pos: [q.x0, q.y1], uv: [q.u0, q.v1], color: q.left };
                verts[i * 4 + 3] = Vertex { pos: [q.x1, q.y1], uv: [q.u1, q.v1], color: q.right };
            }
            let extent = self.extent;
            d.cmd_begin_render_pass(
                cmd,
                &vk::RenderPassBeginInfo::default()
                    .render_pass(self.render_pass)
                    .framebuffer(self.targets[index].1)
                    .render_area(vk::Rect2D { offset: vk::Offset2D::default(), extent }),
                vk::SubpassContents::INLINE,
            );
            d.cmd_bind_pipeline(cmd, vk::PipelineBindPoint::GRAPHICS, self.pipeline);
            d.cmd_set_viewport(cmd, 0, &[vk::Viewport { x: 0.0, y: 0.0, width: extent.width as f32, height: extent.height as f32, min_depth: 0.0, max_depth: 1.0 }]);
            d.cmd_set_scissor(cmd, 0, &[vk::Rect2D { offset: vk::Offset2D::default(), extent }]);
            d.cmd_bind_descriptor_sets(cmd, vk::PipelineBindPoint::GRAPHICS, self.pipeline_layout, 0, &[self.set], &[]);
            let pc: [f32; 4] = [extent.width as f32, extent.height as f32, 1.0 / ATLAS as f32, 0.0];
            let bytes = std::slice::from_raw_parts(pc.as_ptr() as *const u8, 16);
            d.cmd_push_constants(cmd, self.pipeline_layout, vk::ShaderStageFlags::VERTEX, 0, bytes);
            d.cmd_bind_vertex_buffers(cmd, 0, &[vb.buffer], &[0]);
            d.cmd_bind_index_buffer(cmd, self.indices.as_ref().unwrap().buffer, 0, vk::IndexType::UINT32);
            d.cmd_draw_indexed(cmd, list.quads.len() as u32 * 6, 1, 0, 0, 0);
            d.cmd_end_render_pass(cmd);
        }
        Ok(())
    }

    /// Frees everything (the caller has waited for the device).
    pub fn destroy(mut self) {
        unsafe {
            let d = self.device.clone();
            for (v, f) in self.targets.drain(..) {
                d.destroy_framebuffer(f, None);
                d.destroy_image_view(v, None);
            }
            if let Some(b) = self.vertices.take() {
                self.free_buffer(b);
            }
            if let Some(b) = self.indices.take() {
                self.free_buffer(b);
            }
            let staging = std::mem::replace(&mut self.staging, Buffer { buffer: vk::Buffer::null(), memory: vk::DeviceMemory::null(), ptr: std::ptr::null_mut(), size: 0 });
            self.free_buffer(staging);
            d.destroy_image_view(self.atlas_view, None);
            d.destroy_image(self.atlas_image, None);
            d.free_memory(self.atlas_memory, None);
            d.destroy_sampler(self.sampler, None);
            d.destroy_descriptor_pool(self.pool, None);
            d.destroy_pipeline(self.pipeline, None);
            d.destroy_pipeline_layout(self.pipeline_layout, None);
            d.destroy_descriptor_set_layout(self.set_layout, None);
            d.destroy_render_pass(self.render_pass, None);
        }
    }
}

// ---- ITC_DUMP_WINDOW ----

/// `ITC_DUMP_WINDOW=dir[:every]`: copies every Nth presented swapchain
/// image (game frame + overlay, as on screen) to `dir/window_NNNNN.ppm`.
pub struct WindowDump {
    dir: std::path::PathBuf,
    every: u64,
    count: u64,
    buffer: Option<(Buffer, vk::Extent2D)>,
    pending: Option<(u64, vk::Extent2D, vk::Format)>,
}

impl WindowDump {
    pub fn from_env() -> Option<WindowDump> {
        let v = std::env::var("ITC_DUMP_WINDOW").ok()?;
        let (dir, every) = match v.rsplit_once(':') {
            Some((d, e)) if e.parse::<u64>().is_ok() => (d.to_string(), e.parse().unwrap()),
            _ => (v, 30),
        };
        std::fs::create_dir_all(&dir).ok()?;
        Some(WindowDump { dir: dir.into(), every: every.max(1), count: 0, buffer: None, pending: None })
    }

    /// After the image reached PRESENT_SRC: on every Nth frame, a copy out.
    pub fn record(&mut self, instance: &ash::Instance, physical: vk::PhysicalDevice, d: &ash::Device, cmd: vk::CommandBuffer, image: vk::Image, extent: vk::Extent2D, format: vk::Format) {
        self.count += 1;
        if self.count % self.every != 0 {
            return;
        }
        unsafe {
            if self.buffer.as_ref().is_none_or(|(_, e)| *e != extent) {
                if let Some((b, _)) = self.buffer.take() {
                    d.unmap_memory(b.memory);
                    d.destroy_buffer(b.buffer, None);
                    d.free_memory(b.memory, None);
                }
                let props = instance.get_physical_device_memory_properties(physical);
                match OverlayRenderer::make_buffer(d, &props, (extent.width * extent.height * 4) as u64, vk::BufferUsageFlags::TRANSFER_DST) {
                    Ok(b) => self.buffer = Some((b, extent)),
                    Err(e) => {
                        tracing::warn!("[overlay] ITC_DUMP_WINDOW: {e:#}");
                        return;
                    }
                }
            }
            let range = vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1);
            let b = |old, new, src, dst| {
                vk::ImageMemoryBarrier::default()
                    .image(image)
                    .old_layout(old)
                    .new_layout(new)
                    .src_access_mask(src)
                    .dst_access_mask(dst)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .subresource_range(range)
            };
            let pre = b(vk::ImageLayout::PRESENT_SRC_KHR, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::AccessFlags::COLOR_ATTACHMENT_WRITE | vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::TRANSFER_READ);
            d.cmd_pipeline_barrier(cmd, vk::PipelineStageFlags::ALL_COMMANDS, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[], &[pre]);
            let buf = self.buffer.as_ref().unwrap().0.buffer;
            d.cmd_copy_image_to_buffer(
                cmd,
                image,
                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                buf,
                &[vk::BufferImageCopy::default()
                    .image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1))
                    .image_extent(vk::Extent3D { width: extent.width, height: extent.height, depth: 1 })],
            );
            let post = b(vk::ImageLayout::TRANSFER_SRC_OPTIMAL, vk::ImageLayout::PRESENT_SRC_KHR, vk::AccessFlags::TRANSFER_READ, vk::AccessFlags::empty());
            d.cmd_pipeline_barrier(cmd, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::BOTTOM_OF_PIPE, vk::DependencyFlags::empty(), &[], &[], &[post]);
        }
        self.pending = Some((self.count, extent, format));
    }

    /// After the submit's fence: writes the pending copy.
    pub fn write(&mut self, d: &ash::Device, fence: vk::Fence) {
        let Some((n, e, format)) = self.pending.take() else { return };
        let Some((b, _)) = self.buffer.as_ref() else { return };
        unsafe {
            if d.wait_for_fences(&[fence], true, u64::MAX).is_err() {
                return;
            }
            let px = std::slice::from_raw_parts(b.ptr, (e.width * e.height * 4) as usize);
            let bgr = matches!(format, vk::Format::B8G8R8A8_UNORM | vk::Format::B8G8R8A8_SRGB);
            let mut out = format!("P6\n{} {}\n255\n", e.width, e.height).into_bytes();
            for p in px.chunks_exact(4) {
                if bgr {
                    out.extend_from_slice(&[p[2], p[1], p[0]]);
                } else {
                    out.extend_from_slice(&p[..3]);
                }
            }
            let path = self.dir.join(format!("window_{n:05}.ppm"));
            match std::fs::write(&path, out) {
                Ok(()) => tracing::info!("[overlay] wrote {}", path.display()),
                Err(err) => tracing::warn!("[overlay] {}: {err}", path.display()),
            }
        }
    }

    pub fn destroy(mut self, d: &ash::Device) {
        if let Some((b, _)) = self.buffer.take() {
            unsafe {
                d.unmap_memory(b.memory);
                d.destroy_buffer(b.buffer, None);
                d.free_memory(b.memory, None);
            }
        }
    }
}

// ---- GPU busy time ----

/// Timestamps at the start and end of each of the renderer's command
/// buffers (batch n uses query pair n mod SLOTS), read back without
/// waiting once the timeline passes the batch.
pub struct GpuTimer {
    pool: vk::QueryPool,
    period_ns: f64,
    mask: u64,
    pending: VecDeque<u64>,
    last_end: u64,
    /// GPU busy time so far (the renderer's frame line).
    pub busy_ns: u64,
}

const SLOTS: u64 = 128;

impl GpuTimer {
    pub fn new(instance: &ash::Instance, physical: vk::PhysicalDevice, family: u32, device: &ash::Device) -> Option<GpuTimer> {
        unsafe {
            let props = instance.get_physical_device_properties(physical);
            let bits = instance.get_physical_device_queue_family_properties(physical).get(family as usize)?.timestamp_valid_bits;
            if bits == 0 || props.limits.timestamp_period <= 0.0 {
                return None;
            }
            let pool = device
                .create_query_pool(&vk::QueryPoolCreateInfo::default().query_type(vk::QueryType::TIMESTAMP).query_count(SLOTS as u32 * 2), None)
                .ok()?;
            Some(GpuTimer {
                pool,
                period_ns: props.limits.timestamp_period as f64,
                mask: if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 },
                pending: VecDeque::new(),
                last_end: 0,
                busy_ns: 0,
            })
        }
    }

    /// At the start of batch `value`'s command buffer.
    pub fn begin(&mut self, d: &ash::Device, cmd: vk::CommandBuffer, value: u64) {
        let slot = (value % SLOTS) as u32 * 2;
        unsafe {
            d.cmd_reset_query_pool(cmd, self.pool, slot, 2);
            d.cmd_write_timestamp(cmd, vk::PipelineStageFlags::TOP_OF_PIPE, self.pool, slot);
        }
    }

    /// Before batch `value`'s command buffer ends.
    pub fn end(&mut self, d: &ash::Device, cmd: vk::CommandBuffer, value: u64) {
        let slot = (value % SLOTS) as u32 * 2;
        unsafe { d.cmd_write_timestamp(cmd, vk::PipelineStageFlags::BOTTOM_OF_PIPE, self.pool, slot + 1) };
        if self.pending.len() as u64 >= SLOTS - 1 {
            self.pending.pop_front();
        }
        self.pending.push_back(value);
    }

    /// Reads the batches the GPU has passed (`done` = timeline value).
    pub fn collect(&mut self, d: &ash::Device, done: u64) {
        while self.pending.front().is_some_and(|&v| v <= done) {
            let v = self.pending.pop_front().unwrap();
            let slot = (v % SLOTS) as u32 * 2;
            let mut ts = [0u64; 2];
            if unsafe { d.get_query_pool_results(self.pool, slot, &mut ts, vk::QueryResultFlags::TYPE_64) }.is_err() {
                continue;
            }
            let (a, b) = (ts[0] & self.mask, ts[1] & self.mask);
            if b < a {
                continue;
            }
            // Batches run in order on the queue: count overlap once.
            let start = a.max(self.last_end);
            if b > start {
                let ns = ((b - start) as f64 * self.period_ns) as u64;
                super::stats::add_gpu_busy(ns);
                self.busy_ns += ns;
            }
            self.last_end = self.last_end.max(b);
        }
    }

    pub fn destroy(self, d: &ash::Device) {
        unsafe { d.destroy_query_pool(self.pool, None) };
    }
}

/// The renderer's end of frame: counters, and every 500 ms VRAM and the
/// device's Vulkan version.
pub fn renderer_frame(instance: &ash::Instance, physical: vk::PhysicalDevice, draws: u64, resolves: u64, pipelines: usize, textures: usize) {
    super::stats::renderer_frame(draws, resolves, pipelines, textures);
    static LAST: std::sync::Mutex<Option<(std::time::Instant, bool)>> = std::sync::Mutex::new(None);
    let mut last = LAST.lock().unwrap();
    if last.is_some_and(|(t, _)| t.elapsed().as_millis() < 500) {
        return;
    }
    let budget = match *last {
        Some((_, b)) => b,
        None => unsafe {
            super::stats::set_vulkan_version(instance.get_physical_device_properties(physical).api_version);
            instance
                .enumerate_device_extension_properties(physical)
                .map(|e| e.iter().any(|x| x.extension_name_as_c_str() == Ok(ash::ext::memory_budget::NAME)))
                .unwrap_or(false)
        },
    };
    *last = Some((std::time::Instant::now(), budget));
    unsafe {
        let mut b = vk::PhysicalDeviceMemoryBudgetPropertiesEXT::default();
        let mut p2 = vk::PhysicalDeviceMemoryProperties2::default();
        if budget {
            p2 = p2.push_next(&mut b);
        }
        instance.get_physical_device_memory_properties2(physical, &mut p2);
        let mp = p2.memory_properties;
        let heaps = &mp.memory_heaps[..mp.memory_heap_count as usize];
        if let Some((i, h)) = heaps.iter().enumerate().filter(|(_, h)| h.flags.contains(vk::MemoryHeapFlags::DEVICE_LOCAL)).max_by_key(|(_, h)| h.size) {
            let used = if budget { b.heap_usage[i] } else { 0 };
            super::stats::set_vram(used, h.size);
        }
    }
}
