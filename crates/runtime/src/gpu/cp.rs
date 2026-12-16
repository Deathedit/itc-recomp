//! The command processor: runs the records D3D hands over (`d3d::direct`) on
//! its own thread. Each changes the state (`State`) and shaders and draws,
//! resolves, swaps, or tells the CPU how far the GPU got. Draws and resolves go to a
//! `Backend` (the Vulkan renderer); without one they are only counted.

use crate::d3d::direct;
use super::draw::{self, DrawPacket};
use super::shader::ShaderState;
use super::state::{Mode, State};
use super::tiling;
use crate::memory::{physical, physical_to_guest};
use std::time::{Duration, Instant};

/// A front buffer to present: linear ARGB.
#[derive(Clone, Debug)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub argb: Vec<u32>,
}

/// Where a swap's front buffer is (32 bpp) in guest physical memory.
#[derive(Clone, Copy, Debug)]
pub struct FrontBuffer {
    pub base: u32,
    pub width: u32,
    pub height: u32,
    /// In texels.
    pub pitch: u32,
    pub tiled: bool,
    pub endian: u32,
}

/// A presented frame: read already, or still being written by the GPU.
pub enum Presented {
    Ready(Frame),
    Gpu(super::vk::present::GpuFrame),
}

impl Presented {
    pub fn into_frame(self) -> Frame {
        match self {
            Presented::Ready(f) => f,
            Presented::Gpu(g) => g.read(),
        }
    }
}

/// Where draws and resolves go (the renderer). All calls come from the
/// command processor's thread, in command order.
pub trait Backend {
    /// A draw in colour/depth mode; whether it was drawn.
    fn draw(&mut self, state: &State, shaders: &ShaderState, packet: &DrawPacket) -> bool;
    /// A resolve (copy mode); whether it was done.
    fn resolve(&mut self, state: &State) -> bool;
    /// Waits until the GPU work so far is done and its memory writes are
    /// visible (swaps, and fences when `write_memory` can't order them).
    fn flush(&mut self);
    /// Submits the work recorded so far without waiting for it.
    fn kick(&mut self) {
        self.flush();
    }
    /// Writes host-order bytes (the GPU endian swap already applied) to guest
    /// physical memory once the GPU work before is done, without making the
    /// CPU wait (a D3D fence). False: not supported, the caller must `flush`
    /// and store on the CPU.
    fn write_memory(&mut self, _physical: u32, _bytes: &[u8]) -> bool {
        false
    }
    /// Submits a front buffer's copy without waiting for the GPU. None: the
    /// caller reads it from guest memory.
    fn present(&mut self, _front: &FrontBuffer) -> Option<super::vk::present::GpuFrame> {
        None
    }
    /// Brings guest memory over [start, end) (physical) up to date with GPU
    /// work the backend kept to itself; readable after the next `flush`.
    fn make_visible(&mut self, _start: u32, _end: u32) {}
    /// Serves guest threads waiting for such memory (called often).
    fn serve_requests(&mut self) {}
    /// Called at each swap after `flush` (per-frame summaries).
    fn end_frame(&mut self, _frame: u64) {}
    /// Batches submitted that the GPU hasn't finished (timelines and logs).
    fn gpu_pending(&self) -> u64 {
        0
    }
    /// Totals for the logs.
    fn summary(&self) -> String {
        String::new()
    }
}

/// What the command processor needs from its surroundings.
pub trait Host {
    /// The graphics interrupt (source 1: a callback's) on `cpu`.
    fn interrupt(&mut self, source: u32, cpu: u32);
    /// A swap: the front buffer, untiled.
    fn swap(&mut self, frame: Presented);
}

pub struct Cp {
    pub state: State,
    /// Records run.
    pub records: u64,
    pub draws: u64,
    pub draws_this_frame: u64,
    pub frames: u64,
    pub resolves: u64,
    pub draws_drawn: u64,
    pub shaders: ShaderState,
    pub backend: Option<Box<dyn Backend>>,
    draws_logged: u32,
    /// A wait for memory gives up after this long (tests); None waits forever.
    pub wait_limit: Option<Duration>,
    /// Fence writes recorded into the GPU's command stream.
    pub gpu_fences: u64,
    /// Per-frame CP timing: the running batch's start, busy time
    /// and time spent waiting for memory this frame.
    batch_start: Option<Instant>,
    /// When the last batch ended (`ITC_CP_TIMELINE`: the wait before the next).
    batch_end: Option<Instant>,
    busy: Duration,
    waited: Duration,
    /// The last frame's busy time (ms).
    pub last_busy_ms: f64,
}

impl Default for Cp {
    fn default() -> Self {
        Cp::new()
    }
}

/// A GPU (physical) address with its endian bits (0-1), as a guest address.
fn mem_addr(a: u32) -> (u32, u32) {
    (physical_to_guest(physical(a & !3)), a & 3)
}

impl Cp {
    pub fn new() -> Cp {
        Cp {
            state: State::new(),
            records: 0,
            draws: 0,
            draws_this_frame: 0,
            frames: 0,
            resolves: 0,
            draws_drawn: 0,
            shaders: ShaderState::default(),
            backend: None,
            draws_logged: 0,
            wait_limit: None,
            gpu_fences: 0,
            batch_start: None,
            batch_end: None,
            busy: Duration::ZERO,
            waited: Duration::ZERO,
            last_busy_ms: 0.0,
        }
    }

    fn load_mem(a: u32) -> u32 {
        let (g, e) = mem_addr(a);
        tiling::gpu_load(g, e)
    }

    /// Stores dwords (one endian mode, from `a`'s low bits) once the GPU
    /// work before them is done: recorded into the GPU's command stream when
    /// the renderer can, otherwise after a flush, on the CPU.
    fn fence_store(&mut self, a: u32, values: &[u32]) {
        let e = a & 3;
        let p = physical(a & !3);
        if let Some(b) = self.backend.as_mut() {
            let bytes: Vec<u8> = values.iter().flat_map(|&v| tiling::gpu_swap(v, e).to_le_bytes()).collect();
            if b.write_memory(p, &bytes) {
                self.gpu_fences += 1;
                return;
            }
            b.flush();
        }
        for (i, &v) in values.iter().enumerate() {
            tiling::gpu_store(physical_to_guest(p + i as u32 * 4), e, v);
        }
    }

    /// Submits recorded GPU work without waiting (the CP is idle or about
    /// to wait for memory the GPU may write).
    pub fn kick(&mut self) {
        if let Some(b) = self.backend.as_mut() {
            b.kick();
        }
    }

    /// GPU work before this point done (a fence the CPU can see is next).
    pub fn sync(&mut self) {
        if let Some(b) = self.backend.as_mut() {
            b.flush();
        }
    }

    /// Runs the records D3D handed over (`direct::hand_over`).
    pub fn execute_records(&mut self, host: &mut dyn Host) {
        let t0 = Instant::now();
        self.batch_start = Some(t0);
        let waited = self.batch_end.map_or(0.0, |e| (t0 - e).as_secs_f64() * 1000.0);
        let pending0 = self.backend.as_ref().map_or(0, |b| b.gpu_pending());
        let (records0, draws0, frame0) = (self.records, self.draws, self.frames);
        while let Some((pos, rec)) = direct::next() {
            match slow_record_ms() {
                Some(ms) => {
                    let t = Instant::now();
                    self.execute(host, rec);
                    let e = t.elapsed().as_secs_f64() * 1000.0;
                    if e >= ms {
                        tracing::info!("[gpu] slow record: {} dwords took {e:.2} ms in frame {}", rec.len(), self.frames + 1);
                    }
                }
                None => self.execute(host, rec),
            }
            direct::done(pos, rec.len());
        }
        if let Some(s) = self.batch_start.take() {
            self.busy += s.elapsed();
        }
        if timeline_frames().is_some_and(|r| r.contains(&self.frames)) {
            tracing::info!(
                "[gpu] timeline: waited {:.2} ms (GPU {} batches behind), {} records, {} draws, {:.2} ms{}",
                waited,
                pending0,
                self.records - records0,
                self.draws - draws0,
                t0.elapsed().as_secs_f64() * 1000.0,
                if self.frames != frame0 { " (swap)" } else { "" }
            );
        }
        self.batch_end = Some(Instant::now());
    }

    fn interrupt(&mut self, host: &mut dyn Host, processors: u32) {
        self.sync();
        for cpu in 0..6 {
            if processors & (1 << cpu) != 0 {
                host.interrupt(1, cpu);
            }
        }
    }

    /// Waits until memory (a GPU address) holds `value`.
    fn wait(&mut self, poll: u32, value: u32) {
        let start = Instant::now();
        let mut reported = false;
        let mut kicked = false;
        loop {
            let v = Self::load_mem(poll);
            if v == value {
                break;
            }
            if !kicked {
                // The value may be a fence in work not yet submitted.
                kicked = true;
                self.kick();
            }
            let waited = start.elapsed();
            if !reported && waited > Duration::from_secs(2) {
                reported = true;
                tracing::warn!("[gpu] still waiting for memory {poll:08X}: {v:08X}, not {value:08X}");
            }
            if let Some(b) = self.backend.as_mut() {
                b.serve_requests();
            }
            if self.wait_limit.is_some_and(|l| waited > l) {
                break;
            }
            if waited < Duration::from_millis(2) {
                std::thread::yield_now();
            } else {
                std::thread::sleep(Duration::from_micros(100));
            }
        }
        self.waited += start.elapsed();
    }

    /// Runs one record's parts in order.
    pub fn execute(&mut self, host: &mut dyn Host, rec: &[u32]) {
        self.records += 1;
        let mut at = direct::HEADER;
        while at < rec.len() {
            let (n, part) = (rec[at] >> 16, rec[at] & 0xFFFF);
            let words = &rec[at + 1..][..n as usize];
            match part {
                direct::LOAD => {
                    let p = physical(words[1]);
                    self.shaders.load_from_memory(words[0], physical_to_guest(p), p, words[2]);
                }
                direct::LOAD_WORDS => self.shaders.load_words(0, words),
                direct::LOAD_WORDS_PS => self.shaders.load_words(1, words),
                direct::DRAW_PART => {
                    self.state.index_offset = words[0];
                    self.draw(draw::decode_packet(words[1], &words[2..]));
                }
                direct::FENCE_PART => {
                    for f in words.chunks_exact(2) {
                        self.fence_store(f[0], &[f[1]]);
                    }
                }
                direct::SWAP_PART => self.swap(host, words[0], words[1], words[2]),
                direct::STORE_PART => {
                    self.sync();
                    for f in words.chunks_exact(2) {
                        tiling::gpu_store(physical_to_guest(physical(f[0] & !3)), f[0] & 3, f[1]);
                    }
                }
                direct::WAIT_PART => self.wait(words[0], words[1]),
                direct::INTERRUPT_PART => self.interrupt(host, words[0]),
                register => self.state.set(register, words),
            }
            at += 1 + n as usize;
        }
    }

    fn draw(&mut self, packet: DrawPacket) {
        self.log_draw(&packet);
        if self.state.mode == Mode::Copy {
            self.resolves += 1;
            if let Some(b) = self.backend.as_mut()
                && !b.resolve(&self.state)
            {
                tracing::debug!("[gpu] resolve {} in frame {} not done", self.resolves, self.frames + 1);
            }
            return;
        }
        self.draws += 1;
        self.draws_this_frame += 1;
        if self.state.mode == Mode::None {
            return;
        }
        if let Some(b) = self.backend.as_mut() {
            if b.draw(&self.state, &self.shaders, &packet) {
                self.draws_drawn += 1;
            }
        }
    }

    /// `ITC_LOG_DRAWS=[frame:]N`: the state of the first N draws and
    /// resolves (from presented frame `frame` on).
    fn log_draw(&mut self, packet: &DrawPacket) {
        static LIMIT: std::sync::OnceLock<(u64, u32)> = std::sync::OnceLock::new();
        let (from, limit) = *LIMIT.get_or_init(|| {
            let v = std::env::var("ITC_LOG_DRAWS").unwrap_or_default();
            match v.split_once(':') {
                Some((f, n)) => (f.trim().parse().unwrap_or(0), n.trim().parse().unwrap_or(0)),
                None => (0, v.trim().parse().unwrap_or(0)),
            }
        });
        if self.draws_logged >= limit || self.frames < from {
            return;
        }
        self.draws_logged += 1;
        let constants = &self.state.constants;
        let (a, e, sz) = constants.vertex(0);
        let vf0: Vec<f32> = if a != 0 {
            let gaddr = physical_to_guest(physical(a));
            (0..(sz / 4).min(16)).map(|i| f32::from_bits(tiling::gpu_load(gaddr + i * 4, e))).collect()
        } else {
            Vec::new()
        };
        tracing::info!(
            "[gpu] draw-log {} frame {}: {packet:?} vs {:016x} ps {:016x} {:?} vf0 {a:08X} e{e} {sz}B {vf0:?} c0 {:?} psc0 {:?} fetch0 {:08X?}",
            self.draws_logged,
            self.frames,
            self.shaders.vs.as_ref().map_or(0, |m| m.hash),
            self.shaders.ps.as_ref().map_or(0, |m| m.hash),
            self.state,
            constants.float4(0),
            constants.float4(256),
            constants.texture(0),
        );
    }

    fn swap(&mut self, host: &mut dyn Host, front: u32, width: u32, height: u32) {
        self.frames += 1;
        let t0 = Instant::now();
        let f = self.state.constants.texture(0);
        let base = (f[1] >> 12) << 12;
        let base = if base != 0 { base } else { front };
        let tiled = f[0] >> 31 != 0;
        let pitch = ((f[0] >> 22) & 0x1FF) << 5;
        let endian = (f[1] >> 6) & 3;
        let format = f[1] & 0x3F;
        let (fw, fh) = ((f[2] & 0x1FFF) + 1, ((f[2] >> 13) & 0x1FFF) + 1);
        let (w, h) = if f[2] != 0 { (fw, fh) } else { (width, height) };
        let (w, h) = (w.clamp(1, 4096), h.clamp(1, 4096));
        let pitch = if pitch != 0 { pitch } else { (w + 31) & !31 };
        let mut shown = None;
        if let Some(b) = self.backend.as_mut() {
            let p = physical(base);
            shown = b.present(&FrontBuffer { base: p, width: w, height: h, pitch, tiled, endian }).map(Presented::Gpu);
            if shown.is_none() {
                b.make_visible(p, p + pitch * ((h + 31) & !31) * 4);
                b.flush();
            }
            let t1 = Instant::now();
            b.end_frame(self.frames);
            if slow_record_ms().is_some_and(|ms| t0.elapsed().as_secs_f64() * 1000.0 >= ms) {
                tracing::info!("[gpu] slow swap: flush {:.2} ms, end_frame {:.2} ms", (t1 - t0).as_secs_f64() * 1000.0, t1.elapsed().as_secs_f64() * 1000.0);
            }
        }
        if format != 6 && self.frames <= 3 {
            tracing::warn!("[gpu] front buffer format {format} (expected k_8_8_8_8): shown as 32 bpp");
        }
        let shown = shown.unwrap_or_else(|| {
            let argb = tiling::untile_32bpp(physical_to_guest(physical(base)), w, h, pitch, tiled, endian);
            Presented::Ready(Frame { width: w, height: h, argb })
        });
        let now = Instant::now();
        if let Some(s) = self.batch_start.replace(now) {
            self.busy += now - s;
        }
        let busy = self.busy.saturating_sub(self.waited);
        self.last_busy_ms = busy.as_secs_f64() * 1000.0;
        tracing::debug!(
            "[gpu] frame {}: {w}x{h} at {base:08X}, draws: {}; cp ms: busy {:.1} waiting {:.1}",
            self.frames,
            self.draws_this_frame,
            busy.as_secs_f64() * 1000.0,
            self.waited.as_secs_f64() * 1000.0
        );
        self.busy = Duration::ZERO;
        self.waited = Duration::ZERO;
        self.draws_this_frame = 0;
        let t2 = Instant::now();
        host.swap(shown);
        if slow_record_ms().is_some_and(|ms| t2.elapsed().as_secs_f64() * 1000.0 >= ms) {
            tracing::info!("[gpu] slow swap: present {:.2} ms", t2.elapsed().as_secs_f64() * 1000.0);
        }
    }
}

/// ITC_CP_SLOW=ms: logs records that take at least that long.
fn slow_record_ms() -> Option<f64> {
    static F: std::sync::OnceLock<Option<f64>> = std::sync::OnceLock::new();
    *F.get_or_init(|| std::env::var("ITC_CP_SLOW").ok().and_then(|v| v.parse().ok()))
}

/// ITC_CP_TIMELINE=first[-last]: every batch of records of those frames (three
/// from `first` without a last), with its draws and time.
fn timeline_frames() -> Option<std::ops::RangeInclusive<u64>> {
    static F: std::sync::OnceLock<Option<std::ops::RangeInclusive<u64>>> = std::sync::OnceLock::new();
    F.get_or_init(|| {
        let v = std::env::var("ITC_CP_TIMELINE").ok()?;
        let (a, b) = v.split_once('-').unwrap_or((&v, ""));
        let a: u64 = a.parse().ok()?;
        Some(a..=b.parse().unwrap_or(a + 2))
    })
    .clone()
}
