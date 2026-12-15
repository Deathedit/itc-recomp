//! Resolution scale above 1x, or a 21:9 frame: render targets are `scale`
//! times the game's size (`RenderTarget::scale`, x and y apart). A resolve still writes the 1x texels into
//! the shadow (each the average of its block), so everything that reads
//! guest memory sees what it would at 1x (in a 21:9 frame, the picture
//! squeezed into the game's width). It also writes a **scaled surface**:
//! the same destination at `scale` times its pitch and rows, in its own
//! device-local buffer: linear rows of host-order texels (only the GPU reads
//! it, so not the guest's tiling and endian). Textures that are exactly such
//! a destination (same tiling and endian in the guest) are copied from it at
//! the scaled size, and the swap's front buffer read from it, while the CPU
//! hasn't written its memory since.
//!
//! Most surfaces are read by one texture of their own size. Once that
//! texture is loaded, later resolves write its image directly (the store
//! shader's copy, ~220 MB of reads and writes a race frame at 2.625x2, is
//! skipped): colour resolves write only the image, leaving the buffer
//! **stale** until something else reads it (`repair_scaled` copies the image
//! back, and the surface goes back to resolving into the buffer); depth
//! resolves write both, as the image holds converted depth.
//! `ITC_RESOLVE_IMAGE=0`: always through the buffer; `ITC_RESOLVE_IMAGE_VERIFY`
//! (below) checks that both write the same.

use super::*;

/// A resolve destination at the resolution scale.
pub(super) struct ScaledSurface {
    /// 1x texels per row (the destination pitch) and rows (a multiple of 32).
    pub(super) pitch: u32,
    pub(super) rows: u32,
    pub(super) log_bpp: u32,
    /// The guest destination's tiling and endian (the buffer is linear and
    /// host-order whatever they are).
    pub(super) tiled: bool,
    pub(super) endian: u32,
    pub(super) scale: Scale,
    /// The 1x guest range of the whole surface (physical).
    pub(super) start: u32,
    pub(super) end: u32,
    pub(super) buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    pub(super) size: u64,
    /// `watch` generation of the last resolve: valid while the CPU hasn't
    /// written the range since.
    pub(super) generation: u32,
    /// Bumped by every resolve into it (textures from it reload).
    pub(super) version: u64,
    pub(super) last_frame: u64,
    /// The texture loaded from it last, and its depth conversion (as the
    /// store shader's `convert`).
    consumer: Option<(TexKey, u32)>,
    /// Read by more than one texture, or the buffer was needed while stale:
    /// resolves go to the buffer.
    shared: bool,
    /// The buffer misses resolves that went only into the consumer's image.
    stale: bool,
}

impl ScaledSurface {
    pub(super) fn memory(&self) -> vk::DeviceMemory {
        self.memory
    }

    /// Texels per row of the buffer.
    pub(super) fn host_pitch(&self) -> u32 {
        self.scale.w(self.pitch)
    }
}

/// Surfaces unused for this many frames are freed.
const IDLE_FRAMES: u64 = 600;

impl Renderer {
    /// The scaled surface at `base` if it's current: the CPU hasn't
    /// written its memory since the last resolve into it.
    pub(super) fn scaled_surface(&self, base: u32) -> Option<&ScaledSurface> {
        let s = self.scaled.get(&base)?;
        (!watch::cpu_written_since(s.start, s.end, s.generation)).then_some(s)
    }

    /// The resolve in `p` (already written to the shadow at 1x) again into
    /// its destination's scaled surface. `start..end` is the 1x span it
    /// wrote, `height` the destination's rows.
    pub(super) fn scaled_resolve(&mut self, p: &ResolveParams, start: u32, end: u32, height: u32, src_key: RtKey, depth: bool, samples: u32) -> Result<()> {
        // The untile shader loads 32, 64 and 128-bit texels only.
        if p.log_bpp < 2 || !watch::enabled() {
            return Ok(());
        }
        // The source target's scale (a setting may draw it lower).
        let q = self.rts[&src_key].scale;
        let base = p.dest_word * 4;
        let rows = height.next_multiple_of(32).max(32);
        let tiled = p.tiled != 0;
        let fits = self.scaled.get(&base).is_some_and(|s| s.pitch == p.pitch && s.tiled == tiled && s.log_bpp == p.log_bpp && s.scale == q && s.rows >= rows);
        if !fits {
            self.new_scaled_surface(base, p.pitch, rows, p.log_bpp, tiled, p.endian, q)?;
        }
        let buffer = self.scaled[&base].buffer;
        let mut sp = *p;
        let (sx0, sx1) = q.cols(p.src[0], p.src[0] + p.size[0] as i32);
        sp.src = [sx0, p.src[1] * q.y as i32];
        sp.dst = [q.col(p.dst[0] as i32) as u32, p.dst[1] * q.y];
        sp.size = [(sx1 - sx0) as u32, q.h(p.size[1])];
        sp.pitch = q.w(p.pitch);
        sp.tiled = 0;
        sp.endian = 0;
        sp.dest_word = 0;
        sp.res = 1;
        sp.res_x = 1.0;
        let image = self.resolve_image_target(base, &sp, depth);
        match image {
            Some((_, _, convert)) => {
                sp.convert = convert;
                // Earlier draws sampling the texture.
                self.begin()?;
                self.end_pass();
                self.barrier();
            }
            // The rows the resolve doesn't write come from the buffer.
            None => self.repair_scaled(base)?,
        }
        match (image, verify_mode()) {
            (Some((key, view, convert)), v @ (b'a' | b'b')) => {
                // Same work either way; which write the texture keeps differs.
                let (w, h, host_pitch) = (key.scale.w(key.width), key.scale.h(key.height), self.scaled[&base].host_pitch());
                if v == b'a' {
                    self.dispatch_resolve_to(&sp, buffer, image.map(|i| i.1), src_key, depth, samples)?;
                }
                self.dispatch_resolve(&sp, buffer, src_key, depth, samples)?;
                self.ensure_ring(self.ubo_align + 64)?;
                self.dispatch_store(sp.log_bpp as usize - 2, buffer, view, host_pitch, w, h, convert)?;
                self.barrier();
                if v == b'b' {
                    self.dispatch_resolve_to(&sp, buffer, image.map(|i| i.1), src_key, depth, samples)?;
                }
            }
            _ => self.dispatch_resolve_to(&sp, buffer, image.map(|i| i.1), src_key, depth, samples)?,
        }
        // CPU writes from now on make it stale.
        let g = watch::snapshot();
        watch::protect(start, end);
        self.scaled_version += 1;
        self.tex_memo_resolved(start, end);
        let (version, frame) = (self.scaled_version, self.frame);
        let s = self.scaled.get_mut(&base).unwrap();
        s.generation = g;
        s.endian = p.endian;
        s.version = version;
        s.last_frame = frame;
        if let Some((key, _, _)) = image {
            s.stale |= !depth && verify_mode() == 0;
            if let Some(t) = self.textures.get_mut(&key) {
                t.scaled_version = version;
            }
            self.frame_stats.resolves_to_image += 1;
        }
        Ok(())
    }

    /// The consumer texture's storage view if the resolve `sp` (into the
    /// surface at `base`) can write it instead of the surface: the texture
    /// is current, covers the rectangle and takes the words as they are
    /// (colour) or converted (depth).
    fn resolve_image_target(&self, base: u32, sp: &ResolveParams, depth: bool) -> Option<(TexKey, vk::ImageView, u32)> {
        if !self.resolve_image {
            return None;
        }
        let s = self.scaled.get(&base)?;
        let (key, convert) = s.consumer?;
        let t = self.textures.get(&key)?;
        if s.shared || !t.storage || t.scaled_version != s.version || key.scale != s.scale || (!depth && convert != 0) || (depth && sp.log_bpp != 2) {
            return None;
        }
        let (w, h) = (key.scale.w(key.width), key.scale.h(key.height));
        if sp.dst[0] + sp.size[0] > w || sp.dst[1] + sp.size[1] > h {
            return None;
        }
        Some((key, *t.views.get(&STORAGE_VIEW)?, convert))
    }

    /// Brings a stale surface's buffer up to date from its consumer's image
    /// (the texture holds every texel of the buffer that was resolved since
    /// it was loaded), and sends its later resolves to the buffer.
    pub(super) fn repair_scaled(&mut self, base: u32) -> Result<()> {
        let Some(s) = self.scaled.get_mut(&base) else { return Ok(()) };
        if !s.stale {
            return Ok(());
        }
        s.stale = false;
        s.shared = true;
        let (buffer, host_pitch, (key, _)) = (s.buffer, s.host_pitch(), s.consumer.unwrap());
        let Some(image) = self.textures.get(&key).map(|t| t.image) else {
            self.log_once(format!("scaled surface {base:08X}: its texture is gone, resolves since are lost"));
            return Ok(());
        };
        tracing::debug!("[vk] scaled surface {base:08X}: read outside its texture, resolves go to the buffer from now on");
        self.begin()?;
        self.end_pass();
        self.barrier();
        self.mark(passes::Label::Scaled);
        let region = vk::BufferImageCopy::default()
            .buffer_row_length(host_pitch)
            .image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1))
            .image_extent(vk::Extent3D { width: key.scale.w(key.width), height: key.scale.h(key.height), depth: 1 });
        unsafe { self.gpu.device.cmd_copy_image_to_buffer(self.cmd, image, vk::ImageLayout::GENERAL, buffer, &[region]) };
        self.barrier();
        Ok(())
    }

    /// Creates (or grows, keeping the rows written so far: the same pitch
    /// keeps every texel's offset) the scaled surface at `base`, and drops
    /// the surfaces another base overlaps.
    fn new_scaled_surface(&mut self, base: u32, pitch: u32, rows: u32, log_bpp: u32, tiled: bool, endian: u32, q: Scale) -> Result<()> {
        let t0 = std::time::Instant::now();
        // Surfaces it overlaps are retired: memoised textures may change.
        self.tex_epoch += 1;
        // The rows kept below come from the buffer.
        self.repair_scaled(base)?;
        let (start, end, _) = resolve::dest_span(base, pitch, rows, tiled, 1 << log_bpp, (0, 0, pitch, rows));
        let overlapping: Vec<u32> = self.scaled.iter().filter(|(b, s)| **b != base && s.start < end && start < s.end).map(|(b, _)| *b).collect();
        let size = q.w(pitch).next_multiple_of(32) as u64 * q.h(rows) as u64 * (1u64 << log_bpp);
        let (buffer, memory) = self.gpu.device_buffer(size, vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST)?;
        self.begin()?;
        self.end_pass();
        let old = self.scaled.remove(&base);
        if let Some(o) = &old
            && o.pitch == pitch
            && o.tiled == tiled
            && o.log_bpp == log_bpp
            && o.scale == q
        {
            let region = [vk::BufferCopy { src_offset: 0, dst_offset: 0, size: o.size.min(size) }];
            self.mark(passes::Label::Scaled);
            unsafe { self.gpu.device.cmd_copy_buffer(self.cmd, o.buffer, buffer, &region) };
            self.barrier();
        }
        let mut dead: Vec<ScaledSurface> = old.into_iter().collect();
        for b in overlapping {
            dead.extend(self.scaled.remove(&b));
        }
        self.retire_scaled(dead);
        self.scaled.insert(
            base,
            ScaledSurface {
                pitch,
                rows,
                log_bpp,
                tiled,
                endian,
                scale: q,
                start,
                end,
                buffer,
                memory,
                size,
                generation: 0,
                version: 0,
                last_frame: self.frame,
                consumer: None,
                shared: false,
                stale: false,
            },
        );
        if !self.logged.contains("scaled surfaces") {
            self.log_once("scaled surfaces".into());
        }
        tracing::debug!("[vk] scaled surface {base:08X}: {pitch}x{rows} at {q}, {} bpp, {} KiB, {:.2} ms", 8 << log_bpp, size >> 10, t0.elapsed().as_secs_f64() * 1e3);
        Ok(())
    }

    /// Frees surfaces once the GPU is done with the batches that may use
    /// them (the next full wait, or the frame boundary's reclaim).
    fn retire_scaled(&mut self, dead: Vec<ScaledSurface>) {
        let value = self.submitted + 1;
        self.scaled_dead.extend(dead.into_iter().map(|s| (value, s.buffer, s.memory)));
    }

    /// At a frame boundary: frees retired surfaces the GPU has finished
    /// with, and surfaces nobody resolved into for a while.
    pub(super) fn reclaim_scaled(&mut self) {
        let frame = self.frame;
        let idle: Vec<u32> = self.scaled.iter().filter(|(_, s)| frame.saturating_sub(s.last_frame) > IDLE_FRAMES).map(|(b, _)| *b).collect();
        let dead: Vec<ScaledSurface> = idle.into_iter().filter_map(|b| self.scaled.remove(&b)).collect();
        self.retire_scaled(dead);
        let done = self.completed();
        let d = &self.gpu.device;
        self.scaled_dead.retain(|&(value, buffer, memory)| {
            if value > done {
                return true;
            }
            unsafe {
                d.destroy_buffer(buffer, None);
                d.free_memory(memory, None);
            }
            false
        });
    }

    /// Every scaled surface and scaled texture, freed (a scale change;
    /// the caller has waited for the GPU).
    pub(super) fn drop_scaled(&mut self) {
        let d = &self.gpu.device;
        for (_, s) in self.scaled.drain() {
            unsafe {
                d.destroy_buffer(s.buffer, None);
                d.free_memory(s.memory, None);
            }
        }
        for (_, buffer, memory) in self.scaled_dead.drain(..) {
            unsafe {
                d.destroy_buffer(buffer, None);
                d.free_memory(memory, None);
            }
        }
        self.tex_epoch += 1;
        let keys: Vec<TexKey> = self.textures.keys().filter(|k| !k.scale.is_one()).copied().collect();
        for k in keys {
            let t = self.textures.remove(&k).unwrap();
            unsafe {
                for v in t.views.values() {
                    d.destroy_image_view(*v, None);
                }
                d.destroy_image(t.image, None);
                d.free_memory(t.memory, None);
            }
        }
        self.retire_set1_cache();
    }

    /// A texture that is exactly a current scaled surface: its key at the
    /// scale, loaded (again, after a resolve) from the surface. None: the
    /// 1x path.
    pub(super) fn scaled_texture(&mut self, t: &TextureFetch, layout: &texture::Layout, key: TexKey, signed: bool) -> Result<Option<TexKey>> {
        let i = layout.info;
        if t.dimension != 1 || t.packed_mips || layout.level_count() != 1 || layout.slices != 1 || layout.cube || layout.volume || i.block_w != 1 || i.block_h != 1 {
            self.scaled_gap(t, layout, "mips, cube, array, volume or blocks");
            return Ok(None);
        }
        let Some(s) = self.scaled_surface(t.base) else {
            self.scaled_gap(t, layout, "at an offset into the surface");
            return Ok(None);
        };
        // The surface's scale (its source target's).
        let q = s.scale;
        if s.pitch != t.pitch || s.tiled != t.tiled || s.endian != t.endian || (1u32 << s.log_bpp) != i.bpb || t.width > s.pitch || t.height > s.rows {
            self.scaled_gap(t, layout, "another pitch, tiling, endian or texel size");
            return Ok(None);
        }
        let (buffer, version, host_pitch) = (s.buffer, s.version, s.host_pitch());
        let mut st = *t;
        st.base = 0;
        st.width = q.w(t.width);
        st.height = q.h(t.height);
        st.pitch = host_pitch;
        st.tiled = false;
        st.endian = 0;
        let Ok(sl) = texture::layout(&st) else { return Ok(None) };
        if !self.gpu_untile_ok_scaled(&sl) {
            return Ok(None);
        }
        let skey = TexKey { scale: q, ..key };
        if self.textures.get(&skey).is_some_and(|tx| tx.scaled_version == version) {
            return Ok(Some(skey));
        }
        // Loaded from the buffer: it must hold what went only into another
        // texture's image.
        self.repair_scaled(t.base)?;
        self.ensure_texture(skey, &st, &sl, signed)?;
        if self.textures[&skey].storage {
            self.store_scaled(skey, &st, &sl, host_pitch, buffer)?;
        } else if sl.info.convert == texture::Convert::Copy {
            self.copy_scaled(skey, &st, host_pitch, buffer)?;
        } else {
            self.untile_scaled(skey, &st, &sl, host_pitch, buffer)?;
        }
        if let Some(tx) = self.textures.get_mut(&skey) {
            tx.scaled_version = version;
        }
        let convert = match sl.info.convert {
            texture::Convert::Depth24Unorm => 1,
            texture::Convert::Depth24Float => 2,
            _ => 0,
        };
        if let Some(s) = self.scaled.get_mut(&t.base) {
            s.shared |= s.consumer.is_some_and(|(k, _)| k != skey);
            s.consumer = Some((skey, convert));
        }
        self.frame_stats.textures_scaled += 1;
        Ok(Some(skey))
    }

    /// `ITC_GAPS=1`: a texture over a scaled surface loading at 1x.
    fn scaled_gap(&mut self, t: &TextureFetch, layout: &texture::Layout, why: &'static str) {
        if !super::gaps_on() {
            return;
        }
        let ranges = layout.ranges();
        let hit = self.scaled.values().find(|s| ranges.iter().any(|&(a, b)| a < s.end && s.start < b)).map(|s| (s.start, s.pitch, s.log_bpp));
        if let Some((start, pitch, log_bpp)) = hit {
            let name = match why {
                "at an offset into the surface" => "texture at an offset into a scaled surface (1x)",
                "mips, cube, array, volume or blocks" => "texture with mips/cube/array/blocks over a scaled surface (1x)",
                _ => "texture over a scaled surface in another layout (1x)",
            };
            self.gap(name, || {
                format!(
                    "texture {:08x} {}x{} pitch {} format {} dim {} levels {} packed {}; surface {start:08x} pitch {pitch} {} bpp",
                    t.base,
                    t.width,
                    t.height,
                    t.pitch,
                    t.format,
                    t.dimension,
                    layout.level_count(),
                    t.packed_mips,
                    8 << log_bpp
                )
            });
        }
    }

    fn gpu_untile_ok_scaled(&self, layout: &texture::Layout) -> bool {
        let i = &layout.info;
        let convert_ok = i.convert == texture::Convert::Copy || matches!(i.convert, texture::Convert::Depth24Unorm | texture::Convert::Depth24Float);
        self.resolve_cs.is_some() && convert_ok && matches!(i.bpb, 4 | 8 | 16)
    }

    /// A single-level 2D texture from the scaled surface's rows, written by
    /// the store shader through an unsigned-integer view of its image (a
    /// buffer-to-image copy ran at 50-100 GB/s here, the shader at several
    /// times that), converting 24-bit depth on the way.
    fn store_scaled(&mut self, key: TexKey, t: &TextureFetch, layout: &texture::Layout, row_texels: u32, src: vk::Buffer) -> Result<()> {
        let i = layout.info;
        let Some(format) = store_format(i.bpb) else { return Err(anyhow!("store: {} bytes a texel", i.bpb)) };
        let convert = match i.convert {
            texture::Convert::Depth24Unorm => 1u32,
            texture::Convert::Depth24Float => 2,
            _ => 0,
        };
        self.ensure_ring(self.ubo_align + 64)?;
        self.begin()?;
        self.end_pass();
        self.mark(passes::Label::Scaled);
        let view = {
            let tex = self.textures.get_mut(&key).unwrap();
            match tex.views.get(&STORAGE_VIEW) {
                Some(v) => *v,
                None => {
                    let mut usage = vk::ImageViewUsageCreateInfo::default().usage(vk::ImageUsageFlags::STORAGE);
                    let v = unsafe {
                        self.gpu.device.create_image_view(
                            &vk::ImageViewCreateInfo::default()
                                .push_next(&mut usage)
                                .image(tex.image)
                                .view_type(vk::ImageViewType::TYPE_2D)
                                .format(format)
                                .subresource_range(vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1)),
                            None,
                        )?
                    };
                    tex.views.insert(STORAGE_VIEW, v);
                    v
                }
            }
        };
        // The resolve into the surface, and earlier draws sampling the texture.
        self.barrier();
        self.dispatch_store((i.bpb / 4).trailing_zeros() as usize, src, view, row_texels, t.width, t.height, convert)?;
        self.barrier();
        self.stats.textures_uploaded += 1;
        self.frame_stats.textures_uploaded += 1;
        self.frame_stats.textures_gpu += 1;
        Ok(())
    }

    /// A single-level 2D texture whose texels are the scaled surface's bytes:
    /// one copy into its image.
    fn copy_scaled(&mut self, key: TexKey, t: &TextureFetch, row_texels: u32, src: vk::Buffer) -> Result<()> {
        self.begin()?;
        self.end_pass();
        self.mark(passes::Label::Scaled);
        self.barrier();
        let image = self.textures[&key].image;
        let region = vk::BufferImageCopy::default()
            .buffer_offset(0)
            .buffer_row_length(row_texels)
            .image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1))
            .image_extent(vk::Extent3D { width: t.width, height: t.height, depth: 1 });
        unsafe { self.gpu.device.cmd_copy_buffer_to_image(self.cmd, src, image, vk::ImageLayout::GENERAL, &[region]) };
        self.barrier();
        self.stats.textures_uploaded += 1;
        self.frame_stats.textures_uploaded += 1;
        self.frame_stats.textures_gpu += 1;
        Ok(())
    }

    /// Untiles a single-level 2D texture from a scaled surface into its
    /// image (converting its texels), in bands of rows that fit the scratch
    /// buffer.
    fn untile_scaled(&mut self, key: TexKey, t: &TextureFetch, layout: &texture::Layout, row_texels: u32, src: vk::Buffer) -> Result<()> {
        let i = layout.info;
        let level = &layout.levels[0];
        let row_bytes = (level.width_blocks as u64 * i.bpb as u64).next_multiple_of(256);
        let band = ((UNTILE_SCRATCH / row_bytes) as u32 / 32 * 32).max(32).min(level.height_blocks.next_multiple_of(32));
        let bands = level.height_blocks.div_ceil(band);
        self.ensure_ring(bands as u64 * (self.ubo_align + 64))?;
        self.begin()?;
        self.end_pass();
        self.barrier();
        let (scratch, pipeline) = {
            let c = self.resolve_cs.as_ref().unwrap();
            (c.scratch, c.untile_pipeline)
        };
        let image = self.textures[&key].image;
        let convert = match i.convert {
            texture::Convert::Depth24Unorm => 1,
            texture::Convert::Depth24Float => 2,
            _ => 0,
        };
        for b in 0..bands {
            let y0 = b * band;
            let h = band.min(level.height_blocks - y0);
            unsafe { self.gpu.device.cmd_bind_pipeline(self.cmd, vk::PipelineBindPoint::COMPUTE, pipeline) };
            self.mark(passes::Label::Scaled);
            self.dispatch_untile_from(
                &UntileParams {
                    src_word: 0,
                    // The surface's rows, not a linear texture's 256-byte aligned pitch.
                    pitch: row_texels,
                    width: level.width_blocks,
                    height: h,
                    off_x: level.offset_x,
                    off_y: level.offset_y + y0,
                    tiled: t.tiled as u32,
                    endian: t.endian,
                    log_bpb: i.bpb.trailing_zeros(),
                    dst_word: 0,
                    row_blocks: level.width_blocks,
                    convert,
                },
                src,
            )?;
            self.barrier();
            let region = vk::BufferImageCopy::default()
                .buffer_offset(0)
                .buffer_row_length(level.width_blocks)
                .buffer_image_height(h)
                .image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1))
                .image_offset(vk::Offset3D { x: 0, y: y0 as i32, z: 0 })
                .image_extent(vk::Extent3D { width: t.width, height: h.min(t.height.saturating_sub(y0)), depth: 1 });
            self.mark(passes::Label::Scaled);
            unsafe { self.gpu.device.cmd_copy_buffer_to_image(self.cmd, scratch, image, vk::ImageLayout::GENERAL, &[region]) };
            self.barrier();
        }
        self.stats.textures_uploaded += 1;
        self.frame_stats.textures_uploaded += 1;
        self.frame_stats.textures_gpu += 1;
        Ok(())
    }

    /// One dispatch of the store shader (`words` index 0, 1, 2 for 1, 2, 4
    /// words a texel): `width` x `height` texels of `src` rows (`pitch`
    /// texels apart) into storage `view`. The caller has the ring space
    /// and puts the barriers around it.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn dispatch_store(&mut self, words: usize, src: vk::Buffer, view: vk::ImageView, pitch: u32, width: u32, height: u32, convert: u32) -> Result<()> {
        let (set_layout, playout, pipeline) = {
            let c = self.resolve_cs.as_ref().unwrap();
            (c.store_set_layout, c.store_layout, c.store_pipelines[words])
        };
        let params = [pitch, width, height, convert];
        let bytes = unsafe { std::slice::from_raw_parts(params.as_ptr() as *const u8, 16) };
        let off = self.ring.alloc(16, self.ubo_align).unwrap();
        self.ring.write(off, bytes);
        let set = self.alloc_set(set_layout)?;
        let srcs = [vk::DescriptorBufferInfo { buffer: src, offset: 0, range: vk::WHOLE_SIZE }];
        let img = [vk::DescriptorImageInfo { sampler: vk::Sampler::null(), image_view: view, image_layout: vk::ImageLayout::GENERAL }];
        let ubo = [vk::DescriptorBufferInfo { buffer: self.ring.buffer, offset: off, range: 16 }];
        let writes = [
            vk::WriteDescriptorSet::default().dst_set(set).dst_binding(0).descriptor_type(vk::DescriptorType::STORAGE_BUFFER).buffer_info(&srcs),
            vk::WriteDescriptorSet::default().dst_set(set).dst_binding(1).descriptor_type(vk::DescriptorType::STORAGE_IMAGE).image_info(&img),
            vk::WriteDescriptorSet::default().dst_set(set).dst_binding(2).descriptor_type(vk::DescriptorType::UNIFORM_BUFFER).buffer_info(&ubo),
        ];
        unsafe {
            let d = &self.gpu.device;
            d.update_descriptor_sets(&writes, &[]);
            d.cmd_bind_pipeline(self.cmd, vk::PipelineBindPoint::COMPUTE, pipeline);
            d.cmd_bind_descriptor_sets(self.cmd, vk::PipelineBindPoint::COMPUTE, playout, 0, &[set], &[]);
            d.cmd_dispatch(self.cmd, width.div_ceil(8), height.div_ceil(8), 1);
        }
        Ok(())
    }
}

/// `ITC_RESOLVE_IMAGE_VERIFY=a|b`: each image resolve also goes through the
/// buffer and the store shader, the store's result last (a) or the image
/// resolve's (b): the same GPU work, so frames match if they write the same.
fn verify_mode() -> u8 {
    static V: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("ITC_RESOLVE_IMAGE_VERIFY").ok().and_then(|v| v.bytes().next()).unwrap_or(0))
}
