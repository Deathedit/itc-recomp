//! Vertex data kept in video memory. Shaders read vertices from guest memory
//! by physical address, across PCIe: every draw of every pass fetches the
//! same car and track again (a race frame at 3x: 40-75 MB). Most of it never
//! changes, so the pages draws read are copied to the device-local shadow of
//! guest memory (the one resolves write, same offsets), and a draw whose
//! vertex ranges are all current there binds the shadow instead.
//!
//! - **CPU writes.** Copied pages are write-protected (`watch`); a written
//!   page is stale, and its draws read guest memory for `COOL_DOWN` frames
//!   before it's copied again (data rewritten every frame gains nothing).
//! - **GPU writes.** Resolves and fences mark their pages the same way. The
//!   copies of a batch run ahead of all its other work, so a page written
//!   earlier in the same batch waits for the next one.
//! - **Resolved textures.** Pages of a range the shadow alone holds
//!   (`lazy`), or that this frame's resolves wrote, are never copied over.
//! - D3D's own ring (changes every frame) is always read from guest memory.
//!
//! The GPU makes the copies (`vertex_uploads`, a command buffer in front of
//! the batch's own): no render pass is broken up and the CPU doesn't wait.
//!
//! `ITC_VERTEX_CACHE=1` turns it on, `=0` off (`DEFAULT` otherwise).
//! `ITC_VERTEX_CACHE_CHECK=1` (diagnostic, slow) compares guest memory with
//! what was copied at every use, and logs draws that read past the end of
//! their vertex buffer.

use super::*;

/// A page found written is read from guest memory for this many frames.
const COOL_DOWN: u64 = 300;
const PAGE: u32 = watch::PAGE;
const PAGES: usize = device::PHYSICAL_SIZE as usize / PAGE as usize;

/// Without `ITC_VERTEX_CACHE`. Only checked on Windows so far: `true` once
/// Linux has been too (docs/plans/windows-linux-check.md).
const DEFAULT: bool = false;

pub(super) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ITC_VERTEX_CACHE").map_or(DEFAULT, |v| v != "0"))
}

pub(super) fn checking() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ITC_VERTEX_CACHE_CHECK").is_ok_and(|v| v != "0"))
}

/// Nothing a range's answer depends on has changed while this is the same:
/// the batch, the CPU's writes to watched pages, and resolves.
type Stamp = (u64, u64, u64);

#[derive(Default)]
pub(super) struct Counts {
    /// Draws that read the shadow, and guest memory.
    cached: u64,
    direct: u64,
    /// Why, by the first range that wasn't current.
    ring: u64,
    cooling: u64,
    resolved: u64,
    this_batch: u64,
    /// Pages copied, and found written since.
    copied: u64,
    written: u64,
    mismatched: u64,
    past_end: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Answer {
    Current,
    Ring,
    Cooling,
    Resolved,
    ThisBatch,
}

pub(super) struct VertexCache {
    /// Descriptor set 0 with the shadow as physical memory.
    pub(super) set: vk::DescriptorSet,
    /// Per page: the write generation its copy was taken at (0: none).
    copied: Vec<u32>,
    /// Per page: the frame it may be copied again.
    cool: Vec<u64>,
    /// Ranges (first and last page) looked up since the stamp changed.
    memo: HashMap<(u32, u32), Answer>,
    stamp: Stamp,
    /// The write generation when the batch being recorded began.
    batch_generation: u32,
    regions: Vec<vk::BufferCopy>,
    /// ITC_VERTEX_CACHE_CHECK: the pages' bytes when they were copied.
    check: HashMap<u32, Box<[u8]>>,
    pub(super) counts: Counts,
}

fn guest(page: u32) -> &'static [u8] {
    let g = crate::memory::physical_to_guest(page * PAGE);
    unsafe { std::slice::from_raw_parts(crate::memory::host(g) as *const u8, PAGE as usize) }
}

/// Adds [page, page + 1) to copies made in page order.
fn push_page(regions: &mut Vec<vk::BufferCopy>, page: u32) {
    let (at, n) = (page as u64 * PAGE as u64, PAGE as u64);
    match regions.last_mut() {
        Some(r) if r.src_offset + r.size == at => r.size += n,
        _ => regions.push(vk::BufferCopy { src_offset: at, dst_offset: at, size: n }),
    }
}

impl VertexCache {
    pub(super) fn new(set: vk::DescriptorSet) -> VertexCache {
        VertexCache {
            set,
            copied: vec![0; PAGES],
            cool: vec![0; PAGES],
            memo: HashMap::default(),
            stamp: (0, 0, 0),
            batch_generation: 0,
            regions: Vec::new(),
            check: HashMap::default(),
            counts: Counts::default(),
        }
    }

    /// A new batch starts (nothing is recorded in it yet).
    pub(super) fn begin_batch(&mut self) {
        self.batch_generation = watch::snapshot();
    }

    pub(super) fn line(&self) -> String {
        let c = &self.counts;
        let mut s = format!(
            "vertex cache: {} draws from video memory, {} from guest memory (D3D's ring {}, written lately {}, resolved {}, written this batch {}); {:.1} MB copied, {} pages written since",
            c.cached,
            c.direct,
            c.ring,
            c.cooling,
            c.resolved,
            c.this_batch,
            c.copied as f64 * PAGE as f64 / 1e6,
            c.written
        );
        if checking() {
            s += &format!("; check: {} pages differ, {} draws read past their buffer", c.mismatched, c.past_end);
        }
        s
    }
}

impl Renderer {
    /// Set 0 for a draw that reads these vertex ranges (physical address,
    /// bytes): over the shadow if it's current for all of them, else over
    /// guest memory. `begin` has been called.
    pub(super) fn vertex_set(&mut self, ranges: impl Iterator<Item = (u32, u32)>) -> vk::DescriptorSet {
        if self.vertex_cache.is_none() || !watch::enabled() {
            return self.set0;
        }
        let stamp = (self.submitted, watch::FAULTS.load(Ordering::SeqCst), self.resolve_gen);
        let c = self.vertex_cache.as_mut().unwrap();
        if c.stamp != stamp {
            c.stamp = stamp;
            c.memo.clear();
        }
        let mut all = Answer::Current;
        for (start, size) in ranges {
            if size == 0 {
                continue;
            }
            let a = self.vertex_range(start & 0x1FFF_FFFF, size);
            if a != Answer::Current && all == Answer::Current {
                // The others are still looked up: they may be copied now.
                all = a;
            }
        }
        let c = self.vertex_cache.as_mut().unwrap();
        if all == Answer::Current {
            c.counts.cached += 1;
            return c.set;
        }
        c.counts.direct += 1;
        match all {
            Answer::Ring => c.counts.ring += 1,
            Answer::Cooling => c.counts.cooling += 1,
            Answer::Resolved => c.counts.resolved += 1,
            _ => c.counts.this_batch += 1,
        }
        self.set0
    }

    /// Whether the shadow is current over a range once this batch's copies
    /// are made; queues those of the pages that need one.
    fn vertex_range(&mut self, start: u32, size: u32) -> Answer {
        if start < index_cache::RING_END {
            return Answer::Ring;
        }
        let end = start.saturating_add(size).min(device::PHYSICAL_SIZE as u32);
        let key = (start / PAGE, end.div_ceil(PAGE));
        if let Some(&a) = self.vertex_cache.as_ref().unwrap().memo.get(&key) {
            return a;
        }
        let a = self.vertex_pages(key.0, key.1);
        self.vertex_cache.as_mut().unwrap().memo.insert(key, a);
        a
    }

    fn vertex_pages(&mut self, first: u32, last: u32) -> Answer {
        let (start, end) = (first * PAGE, last * PAGE);
        if self.lazy_overlaps(start, end) || self.shadow_valid.iter().any(|&(s, e)| s < end && start < e) {
            return Answer::Resolved;
        }
        // Copies from the shadow to guest memory recorded in this batch
        // (`materialize` marks nothing written).
        let batch = self.submitted + 1;
        let arriving = self.pending.iter().any(|&(s, e, v)| v == batch && s < end && start < e);
        let frame = self.frame;
        // ITC_VERTEX_CACHE_CHECK: writes from here on are the next lookup's.
        let now = watch::snapshot();
        let c = self.vertex_cache.as_mut().unwrap();
        let (mut stale, mut cooling) = (false, false);
        for p in first..last {
            let i = p as usize;
            if c.copied[i] != 0 && watch::last_written(p) >= c.copied[i] {
                c.copied[i] = 0;
                c.cool[i] = frame + COOL_DOWN;
                c.counts.written += 1;
            }
            stale |= c.copied[i] == 0;
            cooling |= frame < c.cool[i];
        }
        if cooling {
            return Answer::Cooling;
        }
        if !stale {
            if checking() {
                self.vertex_check(first, last, now);
            }
            return Answer::Current;
        }
        // The copies run before the batch's other work: what that wrote to
        // guest memory isn't there yet.
        if arriving || watch::written_since(start, end, c.batch_generation) {
            return Answer::ThisBatch;
        }
        // Snapshot and protect before reading (watch.rs); the GPU reads
        // when the batch runs.
        let generation = watch::snapshot();
        watch::protect(start, end);
        for p in first..last {
            if c.copied[p as usize] == 0 {
                c.copied[p as usize] = generation;
                c.counts.copied += 1;
                push_page(&mut c.regions, p);
                if checking() {
                    c.check.insert(p, guest(p).into());
                }
            }
        }
        Answer::Current
    }

    /// ITC_VERTEX_CACHE_CHECK: do the pages still hold what was copied? A
    /// write that lands from generation `now` on (another thread, while this
    /// runs) isn't a miss: the next lookup sees it.
    fn vertex_check(&mut self, first: u32, last: u32, now: u32) {
        let frame = self.frame;
        let c = self.vertex_cache.as_mut().unwrap();
        for p in first..last {
            let same = c.check.get(&p).is_some_and(|b| **b == *guest(p));
            if !same && watch::last_written(p) < now {
                c.counts.mismatched += 1;
                if c.counts.mismatched <= 20 {
                    tracing::warn!("[vk] vertex cache: page {:08X} changed and nobody noticed (frame {frame})", p * PAGE);
                }
                c.check.insert(p, guest(p).into());
            }
        }
    }

    /// ITC_VERTEX_CACHE_CHECK: logs a draw whose vertices, by its indices and
    /// the shader's strides, lie past the end of the buffer (the copies stop
    /// at the end of its last page).
    pub(super) fn vertex_bounds_check(&mut self, st: &State, vs: &super::super::shader::Microcode, packet: &draw::DrawPacket) {
        let Some(layout) = xenos::generic::fetch_layout(&vs.words) else { return };
        let restart = st.restart();
        let Some(max) = draw::read_indices(packet).into_iter().filter(|&i| Some(i) != restart).max() else { return };
        let max = max as i64 + st.index_offset as i32 as i64;
        let mut full = None;
        for f in layout.fetches.iter().map(|f| xenos::ucode::Fetch(*f)) {
            if !f.vf_mini() {
                full = Some(f);
            }
            let Some(full) = full else { continue };
            let (a, _, size) = st.constants.vertex(full.vf_constant() as usize);
            let last = (max * full.vf_stride() as i64 + f.vf_offset() as i64) * 4;
            if last >= size as i64 {
                let c = self.vertex_cache.as_mut().unwrap();
                c.counts.past_end += 1;
                if c.counts.past_end > 20 {
                    return;
                }
                let covered = (a & 0x1FFF_FFFF) as i64 + last < (((a & 0x1FFF_FFFF) + size).next_multiple_of(PAGE)) as i64;
                tracing::warn!(
                    "[vk] vertex cache: vs {:016x} reads past vertex buffer {a:08X} ({size} bytes, stride {}), on its last page: {covered}",
                    vs.hash,
                    full.vf_stride() * 4
                );
                return;
            }
        }
    }

    /// The command buffer with the copies queued since the last batch, to
    /// run in front of the batch being submitted.
    pub(super) fn vertex_uploads(&mut self) -> Result<Option<vk::CommandBuffer>> {
        let Some(c) = self.vertex_cache.as_mut().filter(|c| !c.regions.is_empty()) else { return Ok(None) };
        let regions = std::mem::take(&mut c.regions);
        let shadow = self.resolve_cs.as_ref().unwrap().shadow;
        let cmd = self.take_cmd()?;
        let d = &self.gpu.device;
        let barrier = |from: (vk::PipelineStageFlags, vk::AccessFlags), to: (vk::PipelineStageFlags, vk::AccessFlags)| {
            let mb = [vk::MemoryBarrier::default().src_access_mask(from.1).dst_access_mask(to.1)];
            unsafe { d.cmd_pipeline_barrier(cmd, from.0, to.0, vk::DependencyFlags::empty(), &mb, &[], &[]) };
        };
        let all = vk::PipelineStageFlags::ALL_COMMANDS;
        let transfer = vk::PipelineStageFlags::TRANSFER;
        // After earlier batches' draws have read the pages (and their
        // resolves and fences written guest memory).
        barrier((all, vk::AccessFlags::MEMORY_WRITE), (transfer, vk::AccessFlags::TRANSFER_READ | vk::AccessFlags::TRANSFER_WRITE));
        unsafe { d.cmd_copy_buffer(cmd, self.physical, shadow, &regions) };
        barrier((transfer, vk::AccessFlags::TRANSFER_WRITE), (all, vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE));
        unsafe { d.end_command_buffer(cmd)? };
        Ok(Some(cmd))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_in_a_row_are_one_copy() {
        let mut r = Vec::new();
        for p in [5, 6, 7, 9, 10] {
            push_page(&mut r, p);
        }
        let got: Vec<(u64, u64)> = r.iter().map(|r| (r.src_offset, r.size)).collect();
        assert_eq!(got, [(5 * 4096, 3 * 4096), (9 * 4096, 2 * 4096)]);
        assert!(r.iter().all(|r| r.src_offset == r.dst_offset));
    }
}
