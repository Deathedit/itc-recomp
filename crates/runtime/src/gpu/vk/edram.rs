//! EDRAM overlaps between render target images. Each image is one (base,
//! pitch, format, MSAA) view of EDRAM; when a pass binds a target whose tiles
//! another target wrote more recently, the newer content is copied in tile
//! by tile (same storage format and MSAA: any base and pitch). Other
//! overlaps (a different format or sample count) would need a bit-level
//! conversion and are only logged.

use super::*;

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
        if *OFF.get_or_init(|| std::env::var("ITC_NO_EDRAM_SYNC").is_ok_and(|v| v != "0")) {
            return Ok(());
        }
        let t0 = std::time::Instant::now();
        let r = self.rt_sync_inner(key, rows);
        self.sync_ns += t0.elapsed().as_nanos() as u64;
        self.sync_calls += 1;
        r
    }

    fn rt_sync_inner(&mut self, key: RtKey, rows: u32) -> Result<()> {
        let Some(me) = self.rts.get(&key) else { return Ok(()) };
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
            if !same {
                self.overlaps_unconverted += 1;
                *self.overlap_pairs.entry((key, other)).or_default() += 1;
                // The first few pairs (most are reuses the game clears anyway); the totals are in the summary.
                if self.unconverted_pairs.len() < 8 && self.unconverted_pairs.insert((key, other)) {
                    tracing::warn!("[vk] EDRAM overlap not converted: {key:X?} uses tiles last written as {other:X?} (different format or MSAA)");
                }
                continue;
            }
            let (a, b) = tile_range(&other, src_rows);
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
        self.write_seq += 1;
        let seq = self.write_seq;
        if let Some(rt) = self.rts.get_mut(&key) {
            rt.edram.seq = seq;
            rt.edram.rows = rt.edram.rows.max(rows.min(rt.height));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
