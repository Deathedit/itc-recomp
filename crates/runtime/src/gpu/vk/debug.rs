//! `ITC_DUMP_RESOLVES=dir[:frame]`: a trace of one frame's draws and
//! resolves (render targets, textures, constants) in `itc.log`, and the
//! source region of every resolve in that frame written to `dir` as a PFM
//! (float RGB, values as the render target holds them) plus a PPM (clamped
//! to 0..1). Debug only: each dump waits for the GPU.

use super::*;
use std::io::Write;

pub struct DumpConfig {
    pub dir: std::path::PathBuf,
    pub frame: u64,
    /// `dir:frame-last` traces a range of frames.
    pub last: u64,
}

pub fn config() -> Option<DumpConfig> {
    let v = std::env::var("ITC_DUMP_RESOLVES").ok()?;
    let range = |f: &str| -> Option<(u64, u64)> {
        match f.split_once('-') {
            Some((a, b)) => Some((a.parse().ok()?, b.parse().ok()?)),
            None => f.parse().ok().map(|a| (a, a)),
        }
    };
    let (dir, (frame, last)) = match v.rsplit_once(':') {
        Some((d, f)) if range(f).is_some() => (d.to_string(), range(f).unwrap()),
        _ => (v, (1800, 1800)),
    };
    std::fs::create_dir_all(&dir).ok()?;
    Some(DumpConfig { dir: dir.into(), frame, last })
}

impl Renderer {
    /// Whether this frame is (one of) the ones being traced.
    pub(super) fn tracing(&self) -> bool {
        self.dump.as_ref().is_some_and(|d| (d.frame..=d.last).contains(&(self.frame + 1)))
    }

    pub(super) fn trace_draw(&mut self, regs: &[u32], shaders: &ShaderState, pass: &PassKey, uses: &[xenos::TextureUse], prim: u32, count: usize) {
        self.trace_seq += 1;
        let mut line = format!(
            "[trace] #{} draw vs {:016x} ps {:016x} prim {prim} n {count} vte {:03x}",
            self.trace_seq,
            shaders.vs.as_ref().map_or(0, |m| m.hash),
            shaders.ps.as_ref().map_or(0, |m| m.hash),
            regs[regs::PA_CL_VTE_CNTL as usize]
        );
        for (i, c) in pass.colors.iter().enumerate() {
            if let Some(k) = c {
                let ci = ColorInfo::decode(regs[regs::COLOR_INFO[i] as usize]);
                line += &format!(
                    " | rt{i} base {} pitch {} fmt {} bias {} msaa {} mask {:x} blend {:08x}",
                    k.base,
                    k.pitch,
                    ci.format,
                    ci.exp_bias,
                    k.msaa,
                    (regs[regs::RB_COLOR_MASK as usize] >> (4 * i)) & 0xF,
                    regs[regs::BLENDCONTROL[i] as usize]
                );
            }
        }
        if let Some(d) = pass.depth {
            line += &format!(" | depth base {} fmt {}", d.base, d.format & 0xFF);
        }
        for u in uses {
            let base = (regs::SHADER_CONSTANT_FETCH_00_0 + u.slot as u32 * 6) as usize;
            let d = &regs[base..base + 6];
            let t = TextureFetch::decode(d);
            let exp_adjust = ((d[3] >> 13) & 0x3F) as i32;
            let exp_adjust = (exp_adjust << 26) >> 26;
            line += &format!(
                " | t{} fmt {} {}x{} @{:08x} signs {:02x} exp {} swz {:03x} filt {}/{}/{} clamp {:?} border {}",
                u.slot,
                t.format,
                t.width,
                t.height,
                t.base,
                t.signs,
                exp_adjust,
                t.swizzle,
                t.mag_filter,
                t.min_filter,
                t.mip_filter,
                t.clamp,
                t.border_color
            );
        }
        let c = |i: u32| [0, 1, 2, 3].map(|j| f32::from_bits(regs[(0x4400 + i * 4 + j) as usize]));
        line += &format!(" | ps c0 {:?} c1 {:?} c2 {:?} c3 {:?}", c(0), c(1), c(2), c(3));
        if prim == regs::prim::RECTANGLE_LIST {
            // Full-screen passes: every non-zero pixel shader constant, and the bool constants.
            for i in 4..256 {
                let v = c(i);
                if v.iter().any(|&x| x != 0.0) {
                    line += &format!(" c{i} {v:?}");
                }
            }
            line += &format!(" bools {:08x?}", &regs[0x4900..0x4908]);
            // The D3D rectangle's vertices (vertex fetch 95, 10 dwords each).
            let (a, e, sz) = regs::vertex_fetch(regs, 95);
            if a != 0 {
                let g = crate::memory::physical_to_guest(crate::memory::physical(a));
                let v: Vec<f32> = (0..(sz / 4).min(30)).map(|i| f32::from_bits(super::super::tiling::gpu_load(g + i * 4, e))).collect();
                line += &format!(" verts {v:?}");
            }
        }
        tracing::info!("{line}");
    }

    pub(super) fn trace_resolve(&mut self, r: &resolve::Resolve, src: RtKey, src_bias: i32, image: vk::Image, format: vk::Format, size: (u32, u32)) {
        self.trace_seq += 1;
        let seq = self.trace_seq;
        let (x0, y0, x1, y1) = r.rect;
        tracing::info!(
            "[trace] #{seq} resolve src base {} pitch {} fmt {:#x} bias {src_bias} msaa {} rect {:?} off {:?} -> dest {:08x} pitch {} h {} fmt {} bias {} swap {} linear {} endian {} cmd {} sel {} clear {}{}",
            src.base,
            src.pitch,
            src.format,
            src.msaa,
            r.rect,
            r.window_offset,
            r.dest_base,
            r.dest_pitch,
            r.dest_height,
            r.dest.format,
            r.dest.exp_bias,
            r.dest.swap,
            r.dest.linear,
            r.dest.endian,
            r.control.command,
            r.control.src_select,
            r.control.color_clear,
            r.control.depth_clear
        );
        // `ITC_DUMP_NO_IMAGES=1`: the trace lines only.
        if src.is_depth() || std::env::var("ITC_DUMP_NO_IMAGES").is_ok_and(|v| v != "0") {
            return;
        }
        let (sx, sy) = (x0, y0);
        let w = ((x1 - x0).max(0) as u32).min(size.0.saturating_sub(sx.max(0) as u32));
        let h = ((y1 - y0).max(0) as u32).min(size.1.saturating_sub(sy.max(0) as u32));
        if w == 0 || h == 0 || sx < 0 || sy < 0 {
            return;
        }
        match self.read_image(image, format, sx, sy, w, h) {
            Ok(px) => {
                let name = format!("{seq:03}_fmt{}_{}x{}", src.format, w, h);
                let mut stats = format!("[trace] #{seq} source {w}x{h}");
                for c in 0..4 {
                    let (mut lo, mut hi, mut sum) = (f32::MAX, f32::MIN, 0f64);
                    for p in &px {
                        lo = lo.min(p[c]);
                        hi = hi.max(p[c]);
                        sum += p[c] as f64;
                    }
                    stats += &format!(" {}: {lo:.4}..{hi:.4} mean {:.4}", ["r", "g", "b", "a"][c], sum / px.len() as f64);
                }
                tracing::info!("{stats}");
                let dir = self.dump.as_ref().unwrap().dir.clone();
                let _ = write_pfm(&dir.join(format!("{name}.pfm")), w, h, &px);
                let _ = write_ppm(&dir.join(format!("{name}.ppm")), w, h, &px);
            }
            Err(e) => tracing::warn!("[trace] read back failed: {e:#}"),
        }
    }

    /// Reads a region of a render target image back (waits for the GPU).
    fn read_image(&mut self, image: vk::Image, format: vk::Format, x: i32, y: i32, w: u32, h: u32) -> Result<Vec<[f32; 4]>> {
        let bpp = format_bytes(format) as u64;
        let size = w as u64 * h as u64 * bpp;
        let (buf, mem, ptr) = self.gpu.host_buffer(size, vk::BufferUsageFlags::TRANSFER_DST, true)?;
        self.begin()?;
        self.end_pass();
        self.barrier();
        // Multisampled: averaged into a single-sample image first.
        let samples = self.rts.values().find(|rt| rt.image == image).map_or(1, |rt| rt.samples);
        let mut temp = None;
        let (src, sx, sy) = if samples > 1 {
            let (img, mem, view) = self.gpu.image_aspect(
                format,
                w,
                h,
                1,
                vk::ImageUsageFlags::TRANSFER_SRC | vk::ImageUsageFlags::TRANSFER_DST,
                vk::ImageAspectFlags::COLOR,
                vk::ImageCreateFlags::empty(),
            )?;
            self.to_general(img, vk::ImageAspectFlags::COLOR, 1);
            let layers = vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1);
            let region = vk::ImageResolve::default()
                .src_subresource(layers)
                .dst_subresource(layers)
                .src_offset(vk::Offset3D { x, y, z: 0 })
                .extent(vk::Extent3D { width: w, height: h, depth: 1 });
            unsafe { self.gpu.device.cmd_resolve_image(self.cmd, image, vk::ImageLayout::GENERAL, img, vk::ImageLayout::GENERAL, &[region]) };
            self.barrier();
            temp = Some((img, mem, view));
            (img, 0, 0)
        } else {
            (image, x, y)
        };
        let region = vk::BufferImageCopy::default()
            .image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1))
            .image_offset(vk::Offset3D { x: sx, y: sy, z: 0 })
            .image_extent(vk::Extent3D { width: w, height: h, depth: 1 });
        unsafe { self.gpu.device.cmd_copy_image_to_buffer(self.cmd, src, vk::ImageLayout::GENERAL, buf, &[region]) };
        self.barrier();
        self.submit(true)?;
        if let Some((img, mem, view)) = temp {
            unsafe {
                self.gpu.device.destroy_image_view(view, None);
                self.gpu.device.destroy_image(img, None);
                self.gpu.device.free_memory(mem, None);
            }
        }
        let data = unsafe { std::slice::from_raw_parts(ptr, size as usize) };
        let px = data.chunks_exact(bpp as usize).map(|b| decode_texel(format, b)).collect();
        unsafe {
            self.gpu.device.destroy_buffer(buf, None);
            self.gpu.device.free_memory(mem, None);
        }
        // The caller goes on recording.
        self.begin()?;
        Ok(px)
    }
}

fn write_pfm(path: &std::path::Path, w: u32, h: u32, px: &[[f32; 4]]) -> std::io::Result<()> {
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    write!(f, "PF\n{w} {h}\n-1.0\n")?;
    // PFM rows go bottom to top.
    for y in (0..h as usize).rev() {
        for p in &px[y * w as usize..(y + 1) * w as usize] {
            for c in &p[..3] {
                f.write_all(&c.to_le_bytes())?;
            }
        }
    }
    Ok(())
}

fn write_ppm(path: &std::path::Path, w: u32, h: u32, px: &[[f32; 4]]) -> std::io::Result<()> {
    let mut f = std::io::BufWriter::new(std::fs::File::create(path)?);
    write!(f, "P6\n{w} {h}\n255\n")?;
    for p in px {
        f.write_all(&[0, 1, 2].map(|c| (p[c].clamp(0.0, 1.0) * 255.0 + 0.5) as u8))?;
    }
    Ok(())
}
