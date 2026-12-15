//! `ITC_GPU_PASSES=N`: GPU time per kind of work (each render pass by its
//! target, resolves, texture loads, copies), averaged per frame and logged
//! every N frames. A timestamp at each mark measures, at the bottom of the
//! pipe, when everything recorded before it is done, so the time between two
//! marks goes to the first one's label.
//! With `ITC_GPU_DRAWS=1` too, each draw is a mark labelled by its vertex
//! and pixel shaders, so the table lists the shader pairs that cost the
//! most GPU time (consecutive draws with one pair share a mark).

use ash::vk;
use std::collections::HashMap;

/// What the GPU does from a mark to the next.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Label {
    /// The batch's start, up to the first mark.
    Start,
    /// A render pass, by its first colour target (EDRAM pitch, format,
    /// samples) or depth target.
    Pass { color: bool, pitch: u32, format: u32, msaa: u32 },
    /// A resolve, by its source target (EDRAM pitch, format, samples) and
    /// size in game pixels.
    Resolve { pitch: u32, format: u32, msaa: u32, w: u32, h: u32 },
    Clear,
    TextureLoad,
    TextureUntile,
    Scaled,
    Edram,
    Present,
    Lazy,
    Readback,
    /// Draws with these vertex and pixel shaders (`ITC_GPU_DRAWS`).
    Draw { vs: u64, ps: u64 },
}

impl std::fmt::Display for Label {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Label::Pass { color, pitch, format, msaa } => {
                write!(f, "pass {} pitch {pitch} format {format:#x} {}x", if *color { "colour" } else { "depth" }, 1 << msaa)
            }
            Label::Resolve { pitch, format, msaa, w, h } => {
                write!(f, "resolve from pitch {pitch} format {format:#x} {}x, {w}x{h}", 1 << msaa)
            }
            Label::Draw { vs, ps } => write!(f, "draw vs {vs:016x} ps {ps:016x}"),
            l => write!(f, "{l:?}"),
        }
    }
}

/// Queries per batch (more with a mark per draw), and batches in flight
/// the pool covers.
const PER_BATCH: u32 = 512;
const PER_BATCH_DRAWS: u32 = 8192;
const BATCHES: u64 = 64;

/// `ITC_GPU_DRAWS=1`: a mark per draw (with `ITC_GPU_PASSES`).
pub fn draws() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| every().is_some() && std::env::var("ITC_GPU_DRAWS").is_ok_and(|v| v == "1"))
}

pub struct PassTimer {
    pool: vk::QueryPool,
    per_batch: u32,
    period_ns: f64,
    mask: u64,
    every: u64,
    /// The recording batch: its value and labels so far.
    current: Option<(u64, Vec<Label>)>,
    pending: Vec<(u64, Vec<Label>)>,
    dropped: u64,
    total: HashMap<Label, (f64, u64)>,
    frames: u64,
    /// GPU idle between batches: the last batch's end timestamp, time and gaps.
    last_end: u64,
    idle_ns: f64,
    gaps: u64,
    batches: u64,
}

pub fn every() -> Option<u64> {
    static N: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("ITC_GPU_PASSES").ok().and_then(|v| v.parse().ok()).filter(|&n| n > 0))
}

impl PassTimer {
    pub fn new(instance: &ash::Instance, physical: vk::PhysicalDevice, family: u32, device: &ash::Device) -> Option<PassTimer> {
        let every = every()?;
        unsafe {
            let props = instance.get_physical_device_properties(physical);
            let bits = instance.get_physical_device_queue_family_properties(physical).get(family as usize)?.timestamp_valid_bits;
            if bits == 0 || props.limits.timestamp_period <= 0.0 {
                tracing::warn!("[vk] ITC_GPU_PASSES: no timestamps on this queue");
                return None;
            }
            let per_batch = if draws() { PER_BATCH_DRAWS } else { PER_BATCH };
            let pool = device
                .create_query_pool(&vk::QueryPoolCreateInfo::default().query_type(vk::QueryType::TIMESTAMP).query_count(per_batch * BATCHES as u32), None)
                .ok()?;
            tracing::info!("[vk] GPU time per pass, logged every {every} frames");
            Some(PassTimer {
                pool,
                per_batch,
                period_ns: props.limits.timestamp_period as f64,
                mask: if bits >= 64 { u64::MAX } else { (1u64 << bits) - 1 },
                every,
                current: None,
                pending: Vec::new(),
                dropped: 0,
                total: HashMap::new(),
                frames: 0,
                last_end: 0,
                idle_ns: 0.0,
                gaps: 0,
                batches: 0,
            })
        }
    }

    fn base(&self, value: u64) -> u32 {
        (value % BATCHES) as u32 * self.per_batch
    }

    /// At the start of batch `value`'s command buffer (outside any pass).
    pub fn begin(&mut self, d: &ash::Device, cmd: vk::CommandBuffer, value: u64) {
        unsafe { d.cmd_reset_query_pool(cmd, self.pool, self.base(value), self.per_batch) };
        self.current = Some((value, Vec::new()));
        self.mark(d, cmd, Label::Start);
    }

    /// From here on the GPU does `label`'s work.
    pub fn mark(&mut self, d: &ash::Device, cmd: vk::CommandBuffer, label: Label) {
        let per_batch = self.per_batch;
        let Some((value, labels)) = self.current.as_mut() else { return };
        if labels.last() == Some(&label) {
            return;
        }
        if labels.len() as u32 >= per_batch - 1 {
            self.dropped += 1;
            return;
        }
        let q = (*value % BATCHES) as u32 * per_batch + labels.len() as u32;
        unsafe { d.cmd_write_timestamp(cmd, vk::PipelineStageFlags::BOTTOM_OF_PIPE, self.pool, q) };
        labels.push(label);
    }

    /// Before batch `value`'s command buffer ends.
    pub fn end(&mut self, d: &ash::Device, cmd: vk::CommandBuffer) {
        let Some((value, labels)) = self.current.take() else { return };
        let q = self.base(value) + labels.len() as u32;
        unsafe { d.cmd_write_timestamp(cmd, vk::PipelineStageFlags::BOTTOM_OF_PIPE, self.pool, q) };
        self.pending.push((value, labels));
        if self.pending.len() as u64 >= BATCHES - 2 {
            self.pending.remove(0);
            self.dropped += 1;
        }
    }

    /// Reads the batches the GPU has passed (`done` = timeline value).
    pub fn collect(&mut self, d: &ash::Device, done: u64) {
        let (ready, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pending).into_iter().partition(|(v, _)| *v <= done);
        self.pending = rest;
        for (value, labels) in ready {
            let mut ts = vec![0u64; labels.len() + 1];
            if unsafe { d.get_query_pool_results(self.pool, self.base(value), &mut ts, vk::QueryResultFlags::TYPE_64) }.is_err() {
                continue;
            }
            let (first, last) = (ts[0] & self.mask, ts[labels.len()] & self.mask);
            if self.last_end != 0 && first > self.last_end {
                self.idle_ns += (first - self.last_end) as f64 * self.period_ns;
                self.gaps += 1;
            }
            self.last_end = self.last_end.max(last);
            self.batches += 1;
            for (i, l) in labels.iter().enumerate() {
                let (a, b) = (ts[i] & self.mask, ts[i + 1] & self.mask);
                if b >= a {
                    let e = self.total.entry(*l).or_default();
                    e.0 += (b - a) as f64 * self.period_ns;
                    e.1 += 1;
                }
            }
        }
    }

    /// At the end of each presented frame: the table every `every` frames.
    pub fn frame(&mut self, frame: u64) {
        self.frames += 1;
        if self.frames < self.every {
            return;
        }
        let mut rows: Vec<_> = self.total.drain().collect();
        rows.sort_by(|a, b| b.1.0.total_cmp(&a.1.0));
        let n = self.frames as f64;
        let sum: f64 = rows.iter().map(|r| r.1.0).sum();
        let mut out = format!(
            "[vk] GPU per frame, frames {}-{frame}: {:.3} ms busy, {:.3} ms idle between batches ({:.1} batches, {:.1} gaps a frame)",
            frame + 1 - self.frames,
            sum / n / 1e6,
            self.idle_ns / n / 1e6,
            self.batches as f64 / n,
            self.gaps as f64 / n
        );
        (self.idle_ns, self.gaps, self.batches) = (0.0, 0, 0);
        for (l, (ns, count)) in rows.iter().take(24) {
            out += &format!("\n    {:7.3} ms {:5.1}%  x{:<6.1} {l}", ns / n / 1e6, ns / sum * 100.0, *count as f64 / n);
        }
        if self.dropped > 0 {
            out += &format!("\n    ({} marks or batches dropped)", self.dropped);
        }
        tracing::info!("{out}");
        self.frames = 0;
        self.dropped = 0;
    }

    pub fn destroy(self, d: &ash::Device) {
        unsafe { d.destroy_query_pool(self.pool, None) };
    }
}
