//! EDRAM overlaps between render target images. Each image is one (base,
//! pitch, format, MSAA) view of EDRAM; when a pass binds a target whose tiles
//! another target wrote more recently, the newer content is brought in:
//! copied tile by tile for the same storage format and MSAA (any base and
//! pitch), otherwise transferred through an EDRAM-layout buffer as the raw
//! EDRAM words (`Transfer`: the source stores its samples' words, the
//! destination loads its own samples from the same words), which is the
//! hardware's bit reinterpretation across formats, sample counts and
//! colour/depth.

use super::*;

/// EDRAM size in tiles and bytes per tile (80x16 32-bit samples).
pub const EDRAM_TILES: u32 = 2048;
const TILE_BYTES: u64 = 5120;

/// Push constants of the transfer shaders (`host_shaders::EDRAM_COMMON`).
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct TargetParams {
    pub base: u32,
    pub tiles_per_row: u32,
    pub msaa: u32,
    pub format: u32,
    pub lo: u32,
    pub hi: u32,
    pub y0: u32,
    pub width: u32,
    pub rows: u32,
    pub samples: u32,
    pub mode: u32,
    pub _pad: u32,
}

impl TargetParams {
    fn bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self as *const _ as *const u8, std::mem::size_of::<Self>()) }
    }
}

/// The pixel rows [y0, y1) of `key` holding EDRAM tiles [lo, hi), clipped
/// to `height`.
pub fn tile_rows(key: &RtKey, lo: u32, hi: u32, height: u32) -> (u32, u32) {
    let (per_row, _, tile_h) = tile_geometry(key);
    let y0 = (lo.saturating_sub(key.base) / per_row) * tile_h;
    let y1 = (hi.saturating_sub(key.base).div_ceil(per_row) * tile_h).min(height);
    (y0.min(y1), y1)
}

/// EDRAM transfers between targets of different formats or sample counts.
pub struct Transfer {
    /// The EDRAM image: 2048 tiles of 5120 bytes, device-local.
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    store_set_layout: vk::DescriptorSetLayout,
    store_layout: vk::PipelineLayout,
    /// Colour 1x, colour MSAA, depth 1x, depth MSAA.
    store: [(vk::Pipeline, vk::ShaderModule); 4],
    load_set_layout: vk::DescriptorSetLayout,
    load_layout: vk::PipelineLayout,
    load_pool: vk::DescriptorPool,
    load_set: vk::DescriptorSet,
    load_module: vk::ShaderModule,
    /// By destination host format and sample count.
    load: HashMap<(vk::Format, u32), vk::Pipeline>,
}

impl Transfer {
    pub fn new(gpu: &Gpu) -> Result<Transfer> {
        unsafe {
            let d = &gpu.device;
            let (buffer, memory) = gpu.device_buffer(EDRAM_TILES as u64 * TILE_BYTES, vk::BufferUsageFlags::STORAGE_BUFFER)?;
            let b = |i: u32, ty: vk::DescriptorType, stage: vk::ShaderStageFlags| {
                vk::DescriptorSetLayoutBinding::default().binding(i).descriptor_type(ty).descriptor_count(1).stage_flags(stage)
            };
            let cs = vk::ShaderStageFlags::COMPUTE;
            let sb = [b(0, vk::DescriptorType::STORAGE_BUFFER, cs), b(1, vk::DescriptorType::SAMPLED_IMAGE, cs), b(2, vk::DescriptorType::SAMPLED_IMAGE, cs)];
            let store_set_layout = d.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&sb), None)?;
            let push = |stage| [vk::PushConstantRange { stage_flags: stage, offset: 0, size: std::mem::size_of::<TargetParams>() as u32 }];
            let store_push = push(cs);
            let store_layout =
                d.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&[store_set_layout]).push_constant_ranges(&store_push), None)?;
            let mut store = [(vk::Pipeline::null(), vk::ShaderModule::null()); 4];
            for (i, s) in store.iter_mut().enumerate() {
                let module = gpu.shader_module(&host_shaders::edram_store_cs(i >= 2, i & 1 != 0)?)?;
                let stage = vk::PipelineShaderStageCreateInfo::default().stage(cs).module(module).name(c"main");
                let p = d
                    .create_compute_pipelines(vk::PipelineCache::null(), &[vk::ComputePipelineCreateInfo::default().stage(stage).layout(store_layout)], None)
                    .map_err(|(_, e)| anyhow!("EDRAM store pipeline: {e}"))?[0];
                *s = (p, module);
            }
            let gfx = vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT;
            let lb = [b(0, vk::DescriptorType::STORAGE_BUFFER, vk::ShaderStageFlags::FRAGMENT)];
            let load_set_layout = d.create_descriptor_set_layout(&vk::DescriptorSetLayoutCreateInfo::default().bindings(&lb), None)?;
            let load_push = push(gfx);
            let load_layout =
                d.create_pipeline_layout(&vk::PipelineLayoutCreateInfo::default().set_layouts(&[load_set_layout]).push_constant_ranges(&load_push), None)?;
            let sizes = [vk::DescriptorPoolSize { ty: vk::DescriptorType::STORAGE_BUFFER, descriptor_count: 1 }];
            let load_pool = d.create_descriptor_pool(&vk::DescriptorPoolCreateInfo::default().max_sets(1).pool_sizes(&sizes), None)?;
            let load_set = d.allocate_descriptor_sets(&vk::DescriptorSetAllocateInfo::default().descriptor_pool(load_pool).set_layouts(&[load_set_layout]))?[0];
            let info = [vk::DescriptorBufferInfo { buffer, offset: 0, range: vk::WHOLE_SIZE }];
            d.update_descriptor_sets(
                &[vk::WriteDescriptorSet::default().dst_set(load_set).dst_binding(0).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&info)],
                &[],
            );
            let load_module = gpu.shader_module(&host_shaders::edram_load()?)?;
            Ok(Transfer {
                buffer,
                memory,
                store_set_layout,
                store_layout,
                store,
                load_set_layout,
                load_layout,
                load_pool,
                load_set,
                load_module,
                load: HashMap::default(),
            })
        }
    }

    /// The load pipeline drawing into a target of `format` with `samples`.
    fn load_pipeline(&mut self, gpu: &Gpu, format: vk::Format, samples: u32) -> Result<vk::Pipeline> {
        if let Some(p) = self.load.get(&(format, samples)) {
            return Ok(*p);
        }
        let depth = matches!(format, vk::Format::D24_UNORM_S8_UINT | vk::Format::D32_SFLOAT_S8_UINT);
        let stages = [
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::VERTEX).module(self.load_module).name(c"vs"),
            vk::PipelineShaderStageCreateInfo::default().stage(vk::ShaderStageFlags::FRAGMENT).module(self.load_module).name(if depth {
                c"fs_depth"
            } else {
                c"fs_color"
            }),
        ];
        let vertex_input = vk::PipelineVertexInputStateCreateInfo::default();
        let ia = vk::PipelineInputAssemblyStateCreateInfo::default().topology(vk::PrimitiveTopology::TRIANGLE_LIST);
        let vp = vk::PipelineViewportStateCreateInfo::default().viewport_count(1).scissor_count(1);
        let rs = vk::PipelineRasterizationStateCreateInfo::default().polygon_mode(vk::PolygonMode::FILL).cull_mode(vk::CullModeFlags::NONE).line_width(1.0);
        let ms = vk::PipelineMultisampleStateCreateInfo::default()
            .rasterization_samples(vk::SampleCountFlags::from_raw(samples))
            .sample_shading_enable(samples > 1)
            .min_sample_shading(1.0);
        let stencil = vk::StencilOpState {
            fail_op: vk::StencilOp::REPLACE,
            pass_op: vk::StencilOp::REPLACE,
            depth_fail_op: vk::StencilOp::REPLACE,
            compare_op: vk::CompareOp::ALWAYS,
            compare_mask: 0xFF,
            write_mask: 0xFF,
            reference: 0,
        };
        let ds = vk::PipelineDepthStencilStateCreateInfo::default()
            .depth_test_enable(depth)
            .depth_compare_op(vk::CompareOp::ALWAYS)
            .stencil_test_enable(depth)
            .front(stencil)
            .back(stencil);
        let att = [vk::PipelineColorBlendAttachmentState::default().color_write_mask(vk::ColorComponentFlags::RGBA)];
        let cb = vk::PipelineColorBlendStateCreateInfo::default().attachments(if depth { &[] } else { &att });
        let dynamic = [
            vk::DynamicState::VIEWPORT,
            vk::DynamicState::SCISSOR,
            vk::DynamicState::DEPTH_WRITE_ENABLE,
            vk::DynamicState::STENCIL_WRITE_MASK,
            vk::DynamicState::STENCIL_REFERENCE,
        ];
        let dy = vk::PipelineDynamicStateCreateInfo::default().dynamic_states(&dynamic);
        let colors = [format];
        let mut rendering = if depth {
            vk::PipelineRenderingCreateInfo::default().depth_attachment_format(format).stencil_attachment_format(format)
        } else {
            vk::PipelineRenderingCreateInfo::default().color_attachment_formats(&colors)
        };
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
            .layout(self.load_layout)
            .push_next(&mut rendering);
        let p =
            unsafe { gpu.device.create_graphics_pipelines(vk::PipelineCache::null(), &[info], None) }.map_err(|(_, e)| anyhow!("EDRAM load pipeline: {e}"))?[0];
        self.load.insert((format, samples), p);
        Ok(p)
    }

    pub fn destroy(&mut self, d: &ash::Device) {
        unsafe {
            for (_, p) in self.load.drain() {
                d.destroy_pipeline(p, None);
            }
            for (p, m) in self.store {
                d.destroy_pipeline(p, None);
                d.destroy_shader_module(m, None);
            }
            d.destroy_shader_module(self.load_module, None);
            d.destroy_descriptor_pool(self.load_pool, None);
            d.destroy_pipeline_layout(self.load_layout, None);
            d.destroy_descriptor_set_layout(self.load_set_layout, None);
            d.destroy_pipeline_layout(self.store_layout, None);
            d.destroy_descriptor_set_layout(self.store_set_layout, None);
            d.destroy_buffer(self.buffer, None);
            d.free_memory(self.memory, None);
        }
    }
}

/// What the renderer knows about a target's use of EDRAM.
#[derive(Clone, Copy, Default)]
pub struct Use {
    /// Write sequence number of its last draw or clear (0 = never).
    pub seq: u64,
    /// Pixel rows it has written (from 0).
    pub rows: u32,
}

/// Samples per pixel horizontally and vertically.
fn samples(key: &RtKey) -> (u32, u32) {
    (if key.msaa >= 2 { 2 } else { 1 }, if key.msaa >= 1 { 2 } else { 1 })
}

/// A target's tile geometry: tiles per row, tile width and height in pixels.
pub fn tile_geometry(key: &RtKey) -> (u32, u32, u32) {
    let (sx, sy) = samples(key);
    let wide = !key.is_depth() && regs::color_format::is_64bpp(key.format & 0xFF);
    // 64 bpp: each 80-sample column takes two 40-sample tiles (as rt_size).
    let tiles_per_row = ((key.pitch * sx).div_ceil(80) * if wide { 2 } else { 1 }).max(1);
    let tile_w = if wide { 40 } else { 80 };
    (tiles_per_row, tile_w / sx, 16 / sy)
}

/// EDRAM tiles [start, end) holding pixel rows 0..rows.
pub fn tile_range(key: &RtKey, rows: u32) -> (u32, u32) {
    let (per_row, _, tile_h) = tile_geometry(key);
    (key.base, key.base + rows.div_ceil(tile_h) * per_row)
}

/// Copy regions moving `src`'s tiles [lo, hi) to the same EDRAM tiles in
/// `dst` (same tile size): one region per tile, clipped to both images.
pub fn tile_copies(src: &RtKey, dst: &RtKey, lo: u32, hi: u32, src_size: (u32, u32), dst_size: (u32, u32)) -> Vec<vk::ImageCopy> {
    let (sp, tw, th) = tile_geometry(src);
    let (dp, _, _) = tile_geometry(dst);
    let mut out = Vec::new();
    for t in lo..hi {
        let (s, d) = (t - src.base, t - dst.base);
        let (sx, sy) = ((s % sp) * tw, (s / sp) * th);
        let (dx, dy) = ((d % dp) * tw, (d / dp) * th);
        let w = tw.min(src_size.0.saturating_sub(sx)).min(dst_size.0.saturating_sub(dx));
        let h = th.min(src_size.1.saturating_sub(sy)).min(dst_size.1.saturating_sub(dy));
        if w == 0 || h == 0 {
            continue;
        }
        // Extend the previous region along the row when both sides continue it.
        if let Some(p) = out.last_mut() {
            let p: &mut vk::ImageCopy = p;
            if p.src_offset.y == sy as i32
                && p.dst_offset.y == dy as i32
                && p.extent.height == h
                && p.src_offset.x + p.extent.width as i32 == sx as i32
                && p.dst_offset.x + p.extent.width as i32 == dx as i32
            {
                p.extent.width += w;
                continue;
            }
        }
        let layers = vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::empty()).layer_count(1);
        out.push(
            vk::ImageCopy::default()
                .src_subresource(layers)
                .dst_subresource(layers)
                .src_offset(vk::Offset3D { x: sx as i32, y: sy as i32, z: 0 })
                .dst_offset(vk::Offset3D { x: dx as i32, y: dy as i32, z: 0 })
                .extent(vk::Extent3D { width: w, height: h, depth: 1 }),
        );
    }
    // Then stack rows that continue each other vertically (same pitch: one rectangle).
    let mut merged: Vec<vk::ImageCopy> = Vec::with_capacity(out.len());
    for r in out {
        if let Some(p) = merged.last_mut() {
            if p.src_offset.x == r.src_offset.x
                && p.dst_offset.x == r.dst_offset.x
                && p.extent.width == r.extent.width
                && p.src_offset.y + p.extent.height as i32 == r.src_offset.y
                && p.dst_offset.y + p.extent.height as i32 == r.dst_offset.y
            {
                p.extent.height += r.extent.height;
                continue;
            }
        }
        merged.push(r);
    }
    merged
}

impl Renderer {
    /// Records the tracked pass's draws as writes to its targets.
    pub(super) fn flush_tracked_pass(&mut self) {
        if let Some(pass) = self.tracked_pass.take() {
            let rows = std::mem::take(&mut self.tracked_rows);
            for k in pass.colors.into_iter().flatten().chain(pass.depth) {
                self.rt_written(k, rows);
            }
        }
    }

    /// Records a draw or clear into `key` covering rows 0..rows.
    pub(super) fn rt_written(&mut self, key: RtKey, rows: u32) {
        self.write_seq += 1;
        let seq = self.write_seq;
        if let Some(rt) = self.rts.get_mut(&key) {
            rt.edram.seq = seq;
            rt.edram.rows = rt.edram.rows.max(rows.min(rt.height));
        }
    }

    /// Before `key` is used (drawn into, resolved from) over rows 0..rows:
    /// brings in what newer overlapping targets left in its tiles.
    pub(super) fn rt_sync(&mut self, key: RtKey, rows: u32) -> Result<()> {
        static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if crate::d3d::mirror() || *OFF.get_or_init(|| std::env::var("ITC_NO_EDRAM_SYNC").is_ok_and(|v| v != "0")) {
            return Ok(());
        }
        let t0 = std::time::Instant::now();
        let r = self.rt_sync_inner(key, rows);
        let ns = t0.elapsed().as_nanos() as u64;
        self.sync_ns += ns;
        self.frame_stats.ns_sync += ns;
        self.sync_calls += 1;
        r
    }

    fn rt_sync_inner(&mut self, key: RtKey, rows: u32) -> Result<()> {
        let Some(me) = self.rts.get(&key) else {
            return Ok(());
        };
        let (my_seq, my_size) = (me.edram.seq, (me.width, me.height));
        let (lo, hi) = tile_range(&key, rows.min(my_size.1));
        let mut newer: Vec<(u64, RtKey)> = self
            .rts
            .iter()
            .filter(|(k, rt)| **k != key && rt.edram.seq > my_seq)
            .filter(|(k, rt)| {
                let (a, b) = tile_range(k, rt.edram.rows);
                a < hi && lo < b
            })
            .map(|(k, rt)| (rt.edram.seq, *k))
            .collect();
        if newer.is_empty() {
            return Ok(());
        }
        // Oldest first, so the newest content ends on top.
        newer.sort_by_key(|n| n.0);
        for (_, other) in newer {
            let (src_image, src_size, src_rows) = {
                let rt = &self.rts[&other];
                (rt.image, (rt.width, rt.height), rt.edram.rows)
            };
            let same = other.format == key.format && other.msaa == key.msaa;
            let (a, b) = tile_range(&other, src_rows);
            if !same {
                *self.overlap_pairs.entry((key, other)).or_default() += 1;
                if self.transfer.is_some() && self.edram_transfer(other, key, a.max(lo), b.min(hi))? {
                    self.overlaps_converted += 1;
                    continue;
                }
                self.overlaps_unconverted += 1;
                // The first few pairs (most are reuses the game clears anyway); the totals are in the summary.
                if self.unconverted_pairs.len() < 8 && self.unconverted_pairs.insert((key, other)) {
                    tracing::warn!("[vk] EDRAM overlap not converted: {key:X?} uses tiles last written as {other:X?} (different format or MSAA)");
                }
                continue;
            }
            let mut regions = tile_copies(&other, &key, a.max(lo), b.min(hi), src_size, my_size);
            if regions.is_empty() {
                continue;
            }
            let aspect = if key.is_depth() { vk::ImageAspectFlags::DEPTH | vk::ImageAspectFlags::STENCIL } else { vk::ImageAspectFlags::COLOR };
            for r in &mut regions {
                r.src_subresource.aspect_mask = aspect;
                r.dst_subresource.aspect_mask = aspect;
            }
            self.begin()?;
            self.end_pass();
            let dst_image = self.rts[&key].image;
            self.mark(passes::Label::Edram);
            unsafe {
                self.gpu.device.cmd_copy_image(self.cmd, src_image, vk::ImageLayout::GENERAL, dst_image, vk::ImageLayout::GENERAL, &regions)
            };
            self.barrier();
            self.overlaps_copied += 1;
            if !self.logged.contains("edram copy") {
                self.logged.insert("edram copy".into());
                tracing::info!("[vk] EDRAM overlap: {key:X?} takes {} tiles from {other:X?} (first copy)", regions.len());
            }
        }
        // Up to date now (counts as a write so older targets see it too).
        // (Transfers above don't touch the sequence numbers either.)
        self.write_seq += 1;
        let seq = self.write_seq;
        if let Some(rt) = self.rts.get_mut(&key) {
            rt.edram.seq = seq;
            rt.edram.rows = rt.edram.rows.max(rows.min(rt.height));
        }
        Ok(())
    }
}

/// One end of a transfer: a target image's views and size.
#[derive(Clone, Copy)]
pub(super) struct Side {
    view: vk::ImageView,
    depth_view: vk::ImageView,
    stencil_view: vk::ImageView,
    format: vk::Format,
    samples: u32,
    width: u32,
    height: u32,
}

impl RenderTarget {
    pub(super) fn side(&self) -> Side {
        Side {
            view: self.view,
            depth_view: self.depth_view,
            stencil_view: self.stencil_view,
            format: self.format,
            samples: self.samples,
            width: self.width,
            height: self.height,
        }
    }
}

impl Renderer {
    /// Moves `src`'s EDRAM tiles [lo, hi) into `dst` as raw EDRAM words:
    /// stored from `src` into the EDRAM buffer, loaded into `dst`'s samples.
    /// False if there's nothing to move.
    pub(super) fn edram_transfer(&mut self, src: RtKey, dst: RtKey, lo: u32, hi: u32) -> Result<bool> {
        let (s, d) = (self.rts[&src].side(), self.rts[&dst].side());
        self.edram_transfer_sides(src, s, dst, d, lo, hi)
    }

    /// `edram_transfer` between images given directly (the MSAA switch moves
    /// a target into its replacement under the same key).
    pub(super) fn edram_transfer_sides(&mut self, src: RtKey, s: Side, dst: RtKey, t: Side, lo: u32, hi: u32) -> Result<bool> {
        if lo >= hi {
            return Ok(false);
        }
        let (sv, sdv, ssv, s_samples, sw, sh) = (s.view, s.depth_view, s.stencil_view, s.samples, s.width, s.height);
        let (dv, d_format, d_samples, dw, dh) = (t.view, t.format, t.samples, t.width, t.height);
        let (sy0, sy1) = tile_rows(&src, lo, hi, sh);
        let (dy0, dy1) = tile_rows(&dst, lo, hi, dh);
        if sy1 <= sy0 || dy1 <= dy0 {
            return Ok(false);
        }
        self.begin()?;
        self.end_pass();
        let load = {
            let tr = self.transfer.as_mut().unwrap();
            tr.load_pipeline(&self.gpu, d_format, d_samples)?
        };
        let (store_layout, store_set_layout, load_layout, load_set, buffer) = {
            let tr = self.transfer.as_ref().unwrap();
            (tr.store_layout, tr.store_set_layout, tr.load_layout, tr.load_set, tr.buffer)
        };
        let store = self.transfer.as_ref().unwrap().store[(src.is_depth() as usize) * 2 + (s_samples > 1) as usize].0;

        // Store: the source's words for the tiles.
        let set = self.alloc_set(store_set_layout)?;
        let buf = [vk::DescriptorBufferInfo { buffer, offset: 0, range: vk::WHOLE_SIZE }];
        let img = |v: vk::ImageView| [vk::DescriptorImageInfo { sampler: vk::Sampler::null(), image_view: v, image_layout: vk::ImageLayout::GENERAL }];
        let (main_view, stencil_view) = if src.is_depth() { (img(sdv), img(ssv)) } else { (img(sv), img(sv)) };
        let mut writes = vec![
            vk::WriteDescriptorSet::default().dst_set(set).dst_binding(0).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&buf),
            vk::WriteDescriptorSet::default().dst_set(set).dst_binding(1).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&main_view),
        ];
        if src.is_depth() {
            writes.push(
                vk::WriteDescriptorSet::default().dst_set(set).dst_binding(2).descriptor_type(vk::DescriptorType::SAMPLED_IMAGE).image_info(&stencil_view),
            );
        }
        let sp = TargetParams {
            base: src.base,
            tiles_per_row: tile_geometry(&src).0,
            msaa: src.msaa.min(2),
            format: src.format,
            lo,
            hi,
            y0: sy0,
            width: sw,
            rows: sy1 - sy0,
            samples: s_samples,
            ..Default::default()
        };
        self.mark(passes::Label::Edram);
        let d = &self.gpu.device;
        unsafe {
            d.update_descriptor_sets(&writes, &[]);
            d.cmd_bind_pipeline(self.cmd, vk::PipelineBindPoint::COMPUTE, store);
            d.cmd_bind_descriptor_sets(self.cmd, vk::PipelineBindPoint::COMPUTE, store_layout, 0, &[set], &[]);
            d.cmd_push_constants(self.cmd, store_layout, vk::ShaderStageFlags::COMPUTE, 0, sp.bytes());
            d.cmd_dispatch(self.cmd, sw.div_ceil(8), (sy1 - sy0).div_ceil(8), 1 << src.msaa.min(2));
        }
        self.dirty = true;
        self.barrier();

        // Load: the destination's samples from the words.
        let dp = TargetParams {
            base: dst.base,
            tiles_per_row: tile_geometry(&dst).0,
            msaa: dst.msaa.min(2),
            format: dst.format,
            lo,
            hi,
            y0: dy0,
            width: dw,
            rows: dy1 - dy0,
            samples: d_samples,
            ..Default::default()
        };
        let area = vk::Rect2D { offset: vk::Offset2D { x: 0, y: dy0 as i32 }, extent: vk::Extent2D { width: dw, height: dy1 - dy0 } };
        let attachment = vk::RenderingAttachmentInfo::default()
            .image_view(dv)
            .image_layout(vk::ImageLayout::GENERAL)
            .load_op(vk::AttachmentLoadOp::LOAD)
            .store_op(vk::AttachmentStoreOp::STORE);
        let colors = [attachment];
        let mut info = vk::RenderingInfo::default().render_area(area).layer_count(1);
        info = if dst.is_depth() { info.depth_attachment(&attachment).stencil_attachment(&attachment) } else { info.color_attachments(&colors) };
        let gfx = vk::ShaderStageFlags::VERTEX | vk::ShaderStageFlags::FRAGMENT;
        self.mark(passes::Label::Edram);
        let d = &self.gpu.device;
        unsafe {
            d.cmd_begin_rendering(self.cmd, &info);
            d.cmd_bind_pipeline(self.cmd, vk::PipelineBindPoint::GRAPHICS, load);
            d.cmd_bind_descriptor_sets(self.cmd, vk::PipelineBindPoint::GRAPHICS, load_layout, 0, &[load_set], &[]);
            d.cmd_set_viewport(self.cmd, 0, &[vk::Viewport { x: 0.0, y: 0.0, width: dw as f32, height: dh as f32, min_depth: 0.0, max_depth: 1.0 }]);
            d.cmd_set_scissor(self.cmd, 0, &[area]);
            // Depth: the depth with stencil 0, then each set stencil bit.
            for mode in 0..if dst.is_depth() { 9 } else { 1 } {
                let p = TargetParams { mode, ..dp };
                d.cmd_push_constants(self.cmd, load_layout, gfx, 0, p.bytes());
                d.cmd_set_depth_write_enable(self.cmd, mode == 0);
                d.cmd_set_stencil_write_mask(self.cmd, vk::StencilFaceFlags::FRONT_AND_BACK, if mode == 0 { 0xFF } else { 1 << (mode - 1) });
                d.cmd_set_stencil_reference(self.cmd, vk::StencilFaceFlags::FRONT_AND_BACK, if mode == 0 { 0 } else { 0xFF });
                d.cmd_draw(self.cmd, 3, 1, 0, 0);
            }
            d.cmd_end_rendering(self.cmd);
        }
        // Its pipeline, sets and dynamic state replaced the draws'.
        self.last_draw_state = None;
        self.dirty = true;
        self.barrier();
        if !self.logged.contains("edram transfer") {
            self.logged.insert("edram transfer".into());
            tracing::info!("[vk] EDRAM transfer: {dst:X?} takes tiles {lo:#x}..{hi:#x} from {src:X?} (first transfer)");
        }
        Ok(true)
    }
}

/// CPU model of the transfer shaders' EDRAM addressing (tests): the word
/// index of guest sample g of pixel (x, y) of `key`.
#[cfg(test)]
pub fn model_word(key: &RtKey, x: u32, y: u32, g: u32) -> u32 {
    let (px, py, sx, sy) = match key.msaa {
        0 => (x, y, 0, 0),
        1 => (x, 2 * y, 0, g & 1),
        _ => (2 * x, 2 * y, g & 1, (g >> 1) & 1),
    };
    let (big_x, big_y) = (px + sx, py + sy);
    let wide = !key.is_depth() && regs::color_format::is_64bpp(key.format);
    let tile_w = if wide { 40 } else { 80 };
    let tile = key.base + (big_y / 16) * tile_geometry(key).0 + big_x / tile_w;
    let mut col = big_x % tile_w;
    if key.is_depth() {
        col = (col + 40) % 80;
    }
    (tile % EDRAM_TILES) * 1280 + ((big_y % 16) * tile_w + col) * if wide { 2 } else { 1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shaders' 24-bit unorm depth conversions (`host_shaders::UNORM24`,
    /// mirrored in f32: GPU adds and multiplies round correctly) are exact
    /// inverses for every value, and an ideal D24 store of the decoded depth
    /// (round(d x (2^24 - 1))) gives the value back.
    #[test]
    fn unorm24_round_trips() {
        let to = |d: f32| {
            let c = d.clamp(0.0, 1.0);
            let s = c * 16777216.0;
            let i = s.floor();
            let t = (s - i) - c;
            let v = i as u32;
            (if t >= 0.5 {
                v + 1
            } else if t < -0.5 {
                v - 1
            } else {
                v
            })
            .min(0xFF_FFFF)
        };
        let from = |v: u32| {
            let a = v as f32 * 5.960_464_5e-8;
            a + a * 5.960_464_5e-8
        };
        for v in 0..1u32 << 24 {
            let d = from(v);
            assert_eq!(to(d), v);
            assert_eq!((d as f64 * 16_777_215.0).round() as u32, v);
        }
    }

    #[test]
    fn tiles_and_copies() {
        // 1280 wide 1x 32 bpp: 16 tiles per row, 80x16 pixels each.
        let a = RtKey { base: 0, pitch: 1280, format: 0, msaa: 0 };
        assert_eq!(tile_geometry(&a), (16, 80, 16));
        assert_eq!(tile_range(&a, 720), (0, 45 * 16));
        // 2X MSAA (2 samples vertically) 64 bpp: 40x16-sample tiles = 40x8 pixels, 13 columns of 2.
        let b = RtKey { base: 0, pitch: 1024, format: 7, msaa: 1 };
        assert_eq!(tile_geometry(&b), (26, 40, 8));
        // Same target one tile row further down: rows shift by 16.
        let c = RtKey { base: 16, ..a };
        let r = tile_copies(&a, &c, 16, 48, (1280, 2048), (1280, 2048));
        assert_eq!(r.len(), 1, "two whole tile rows merge into one rectangle");
        assert_eq!((r[0].src_offset.y, r[0].dst_offset.y, r[0].dst_offset.x), (16, 0, 0));
        assert_eq!((r[0].extent.width, r[0].extent.height), (1280, 32));
        // A narrower pitch re-flows the tiles: tile 5 of a 4-tile row is (1, 1).
        let d = RtKey { pitch: 320, ..a };
        let r = tile_copies(&a, &d, 5, 6, (1280, 2048), (320, 2048));
        assert_eq!((r[0].src_offset.x, r[0].src_offset.y, r[0].dst_offset.x, r[0].dst_offset.y), (400, 0, 80, 16));
        // Tiles 2..10 of the wide target: 2, 3 end a 4-tile row of the narrow one, 4..8 fill the next, 8, 9 start the one after.
        let r = tile_copies(&a, &d, 2, 10, (1280, 2048), (320, 2048));
        let rects: Vec<_> = r.iter().map(|r| (r.src_offset.x, r.dst_offset.x, r.dst_offset.y, r.extent.width)).collect();
        assert_eq!(rects, vec![(160, 160, 0, 160), (320, 0, 16, 320), (640, 0, 32, 160)]);
    }
}
