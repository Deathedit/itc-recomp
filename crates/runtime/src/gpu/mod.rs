//! The Xenos GPU's front end: the ring D3D fills (VdInitializeRingBuffer),
//! the command processor thread that consumes it, the 60 Hz vblank
//! interrupt, and swaps handed to the window.

pub mod cache;
pub mod cp;
pub mod draw;
pub mod regs;
pub mod resolve;
pub mod shader;
pub mod texture;
pub mod tiling;
pub mod vd;
pub mod vk;
pub mod watch;
pub mod window;

use crate::kernel::thread;
use crate::memory::{self, GPU_MMIO_BASE};
use abi::PpcContext;
use cp::{Cp, Frame, Host, Presented, reg};
use crate::d3d::direct;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

static RING: AtomicU32 = AtomicU32::new(0); // physical
static RING_DWORDS: AtomicU32 = AtomicU32::new(0);
static RPTR_WRITEBACK: AtomicU32 = AtomicU32::new(0); // physical
static CALLBACK: AtomicU32 = AtomicU32::new(0);
static CALLBACK_DATA: AtomicU32 = AtomicU32::new(0);
static STARTED: AtomicBool = AtomicBool::new(false);
pub static VBLANKS: AtomicU64 = AtomicU64::new(0);
static FRAMES: AtomicU64 = AtomicU64::new(0);
static DRAWS: AtomicU64 = AtomicU64::new(0);
static PACKETS: AtomicU64 = AtomicU64::new(0);
static INTERRUPTS: AtomicU64 = AtomicU64::new(0);

/// Held while the window or the renderer creates its Vulkan instance and
/// device: doing both at once on two threads crashed in the driver.
pub static VULKAN_INIT: Mutex<()> = Mutex::new(());

/// The renderer's totals (logged at exit).
static SUMMARY: Mutex<String> = Mutex::new(String::new());

/// Who reads presented frames, so the renderer copies a frame to host memory
/// only when someone will read it there.
pub mod consumer {
    use std::sync::atomic::{AtomicU8, Ordering};
    /// Frames are read from host memory (tests, a window that can't import).
    pub const HOST: u8 = 0;
    /// The window imports the renderer's present images (same GPU).
    pub const SHARED: u8 = 1;
    /// Nobody (headless): no copy unless a frame is dumped.
    pub const NONE: u8 = 2;
    static MODE: AtomicU8 = AtomicU8::new(HOST);
    pub fn set(mode: u8) {
        MODE.store(mode, Ordering::Relaxed);
    }
    pub fn get() -> u8 {
        MODE.load(Ordering::Relaxed)
    }
}

/// Whether the next presented frame (`frames() + 1`) will be dumped: it
/// needs its pixels in host memory.
pub fn next_frame_dumped() -> bool {
    dump_wanted(FRAMES.load(Ordering::Acquire) + 1)
}

/// The newest front buffer (the window takes it) and its sequence number.
static LATEST: Mutex<Option<(u64, Presented)>> = Mutex::new(None);

pub fn mmio_read(index: u32) -> u32 {
    unsafe { memory::ld32(GPU_MMIO_BASE + index * 4) }
}

pub fn mmio_write(index: u32, v: u32) {
    unsafe { memory::st32(GPU_MMIO_BASE + index * 4, v) }
}

/// Publishes a frame for the window.
pub fn present(mut frame: Presented) {
    let n = FRAMES.fetch_add(1, Ordering::AcqRel) + 1;
    crate::overlay::on_present(n); // overlay hook: frame times
    if dump_wanted(n) {
        let f = frame.into_frame();
        dump_frame(n, &f);
        frame = Presented::Ready(f);
    }
    *LATEST.lock().unwrap() = Some((n, frame));
}

type DumpConfig = (std::path::PathBuf, u64, std::ops::RangeInclusive<u64>);

/// `ITC_DUMP_FRAMES=dir[:every[:from-to]]`: writes every Nth presented frame
/// (default 30; only frames from..=to if given) as `dir/frame_NNNNN.ppm`, for
/// checking output without a desktop capture.
fn dump_config() -> Option<&'static DumpConfig> {
    static CFG: std::sync::OnceLock<Option<DumpConfig>> = std::sync::OnceLock::new();
    CFG.get_or_init(|| {
        let mut v = std::env::var("ITC_DUMP_FRAMES").ok()?;
        let mut range = 0..=u64::MAX;
        if let Some((d, r)) = v.rsplit_once(':') {
            if let Some((a, b)) = r.split_once('-').and_then(|(a, b)| Some((a.parse().ok()?, b.parse().ok()?))) {
                range = a..=b;
                v = d.to_string();
            }
        }
        let (dir, every) = match v.rsplit_once(':') {
            Some((d, e)) if e.parse::<u64>().is_ok() => (d.to_string(), e.parse().unwrap()),
            _ => (v, 30),
        };
        std::fs::create_dir_all(&dir).ok()?;
        Some((dir.into(), every.max(1), range))
    })
    .as_ref()
}

fn dump_wanted(n: u64) -> bool {
    dump_config().is_some_and(|(_, every, range)| n % every == 0 && range.contains(&n))
}

fn dump_frame(n: u64, frame: &Frame) {
    let Some((dir, ..)) = dump_config() else { return };
    // Overlay hook: the dump carries the overlay when something shows.
    let composited = crate::overlay::composite_for_dump(frame);
    let frame = composited.as_ref().unwrap_or(frame);
    let mut out = format!("P6\n{} {}\n255\n", frame.width, frame.height).into_bytes();
    for &p in &frame.argb {
        out.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, p as u8]);
    }
    let path = dir.join(format!("frame_{n:05}.ppm"));
    match std::fs::write(&path, out) {
        Ok(()) => tracing::info!("[gpu] wrote {}", path.display()),
        Err(e) => tracing::warn!("[gpu] {}: {e}", path.display()),
    }
}

/// The newest frame if it's newer than `seen`, as presented (the window
/// may show a GPU frame without reading it back).
pub fn take_presented(seen: u64) -> Option<(u64, Presented)> {
    let mut l = LATEST.lock().unwrap();
    match l.as_ref() {
        Some((n, _)) if *n > seen => l.take(),
        _ => None,
    }
}

/// Ring dwords the command processor has executed and submitted since the start
/// (the ring position is this modulo the ring size).
static CONSUMED: AtomicU64 = AtomicU64::new(0);

/// How far D3D's records (`d3d::direct`) were executed and submitted.
static RECORDS_DONE: AtomicU32 = AtomicU32::new(0);

/// What the command processor thread is doing (for the log).
static CP_STATE: AtomicU32 = AtomicU32::new(0);

/// The consumed count once the CP, at `consumed` now, reaches ring position `pos`.
fn consumed_at(consumed: u64, pos: u32, dwords: u32) -> u64 {
    let now = (consumed % dwords as u64) as u32;
    consumed + ((pos + dwords - now) % dwords) as u64
}

/// Waits until the command processor has read everything in the ring (the
/// commands and what they read on the CPU: textures, indices, shaders) and
/// submitted it; the GPU may still be drawing. False after `limit`.
pub fn wait_consumed(limit: Duration) -> bool {
    let dwords = RING_DWORDS.load(Ordering::Acquire);
    if dwords == 0 {
        return true;
    }
    // At or past the write pointer as it is now: other threads' commands may
    // follow, and the CP reads them in the same batch.
    let target = consumed_at(CONSUMED.load(Ordering::Acquire), mmio_read(reg::CP_RB_WPTR) % dwords, dwords);
    let start = Instant::now();
    let mut spins = 0u32;
    let native = direct::mode() == direct::Mode::On;
    let handed = direct::handed();
    let behind = || if native { (handed.wrapping_sub(RECORDS_DONE.load(Ordering::Acquire)) as i32) > 0 } else { CONSUMED.load(Ordering::Acquire) < target };
    while behind() {
        spins += 1;
        if spins < 2000 {
            std::hint::spin_loop();
        } else {
            std::thread::yield_now();
            if start.elapsed() > limit {
                tracing::warn!(
                    "[gpu] not read in {limit:?}: waiting for {target:#x}, read {:#x}, write pointer now {:#x} of {dwords:#x}, CP {}",
                    CONSUMED.load(Ordering::Acquire),
                    mmio_read(reg::CP_RB_WPTR),
                    ["idle", "serving requests", "executing", "submitting"][CP_STATE.load(Ordering::Relaxed) as usize],
                );
                return false;
            }
        }
    }
    true
}

pub fn frames() -> u64 {
    FRAMES.load(Ordering::Acquire)
}

/// Calls the graphics interrupt callback(source, data) "on" `cpu`: the
/// PCR's processor number selects D3D's per-CPU state.
pub fn dispatch_interrupt(ctx: &mut PpcContext, source: u32, cpu: u32) {
    let cb = CALLBACK.load(Ordering::Acquire);
    if cb == 0 {
        return;
    }
    INTERRUPTS.fetch_add(1, Ordering::Relaxed);
    unsafe { memory::st8(ctx.r[13] as u32 + 0x10C, cpu as u8) };
    let data = CALLBACK_DATA.load(Ordering::Acquire);
    let saved_lr = ctx.lr;
    thread::call_guest(ctx, cb, &[source as u64, data as u64]);
    ctx.lr = saved_lr;
}

struct GuestHost<'a> {
    ctx: &'a mut PpcContext,
}

impl Host for GuestHost<'_> {
    fn interrupt(&mut self, source: u32, cpu: u32) {
        dispatch_interrupt(self.ctx, source, cpu);
    }
    fn swap(&mut self, frame: Presented) {
        present(frame);
    }
    fn mmio_write(&mut self, index: u32, value: u32) {
        mmio_write(index, value);
    }
    fn vblanks(&self) -> u64 {
        VBLANKS.load(Ordering::Relaxed)
    }
}

fn command_processor(ctx: &mut PpcContext) {
    let mut cp = Cp::new();
    if std::env::var("ITC_NO_RENDERER").is_ok() {
        tracing::info!("[gpu] ITC_NO_RENDERER: draws are skipped");
    } else {
        match vk::create() {
            Ok(r) => cp.backend = Some(r),
            Err(e) => tracing::warn!("[gpu] no renderer, draws are skipped: {e:#}"),
        }
    }
    let native = direct::mode() == direct::Mode::On;
    let mut read = 0u32;
    let mut last = Instant::now();
    let (mut last_frames, mut last_draws) = (0u64, 0u64);
    loop {
        if let Some(b) = cp.backend.as_mut() {
            CP_STATE.store(1, Ordering::Relaxed);
            b.serve_requests();
            CP_STATE.store(0, Ordering::Relaxed);
        }
        let ring = RING.load(Ordering::Acquire);
        let dwords = RING_DWORDS.load(Ordering::Acquire);
        let write = if dwords != 0 { mmio_read(reg::CP_RB_WPTR) % dwords } else { 0 };
        if native {
            // Nothing in D3D's ring is read: the setup it writes there has no
            // meaning for the renderer.
            let handed = direct::handed();
            if handed == RECORDS_DONE.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_micros(100));
            } else {
                let mut host = GuestHost { ctx: &mut *ctx };
                CP_STATE.store(2, Ordering::Relaxed);
                cp.execute_records(&mut host);
                CP_STATE.store(3, Ordering::Relaxed);
                cp.kick();
                RECORDS_DONE.store(direct::read_to(), Ordering::Release);
                CP_STATE.store(0, Ordering::Relaxed);
                DRAWS.store(cp.draws, Ordering::Relaxed);
                PACKETS.store(cp.packets, Ordering::Relaxed);
            }
        } else if dwords == 0 || write == read {
            std::thread::sleep(Duration::from_micros(100));
        } else {
            let mut host = GuestHost { ctx: &mut *ctx };
            CP_STATE.store(2, Ordering::Relaxed);
            let from = read;
            read = cp.execute_ring(&mut host, ring, dwords, read, write);
            cp.write_register(&mut host, reg::CP_RB_RPTR, read);
            // The write-back reaches memory once the GPU has done the work
            // read so far (D3D may then reuse what it referenced); then the
            // batch is submitted without waiting.
            cp.write_rptr_writeback(RPTR_WRITEBACK.load(Ordering::Acquire), read);
            CP_STATE.store(3, Ordering::Relaxed);
            cp.kick();
            CONSUMED.fetch_add(((read + dwords - from) % dwords) as u64, Ordering::Release);
            CP_STATE.store(0, Ordering::Relaxed);
            DRAWS.store(cp.draws, Ordering::Relaxed);
            PACKETS.store(cp.packets, Ordering::Relaxed);
        }
        if last.elapsed() >= Duration::from_secs(5) {
            let s = last.elapsed().as_secs_f64();
            let f = frames();
            tracing::info!(
                "[gpu] {:.1} frames/s, {} draws/frame, {} packets, {} resolves, {} vblanks, {} interrupts",
                (f - last_frames) as f64 / s,
                if f > last_frames { (cp.draws - last_draws) / (f - last_frames) } else { 0 },
                cp.packets,
                cp.resolves,
                VBLANKS.load(Ordering::Relaxed),
                INTERRUPTS.load(Ordering::Relaxed)
            );
            last = Instant::now();
            last_frames = f;
            last_draws = cp.draws;
            if let Some(b) = cp.backend.as_ref() {
                let line = b.summary();
                tracing::info!("[gpu] renderer: {line}");
                *SUMMARY.lock().unwrap() = line;
            }
        }
    }
}

/// Interrupt source 0 on CPU 2 at 60 Hz, as Xenia raises it.
///
/// The game paces itself on these: D3D's presentation interval 2 (the swap
/// waits on the GPU until 822A0688, run from this interrupt, sees two
/// vblanks since the last flip) and its own wait for two vblank callbacks
/// (8258DAA8). Its simulation steps a fixed amount per frame, so
/// `ITC_VBLANK_HZ=120` (a debug knob) gives 60 frames/s *and* runs the game
/// twice as fast (notes, "Frame rate").
fn vblank(ctx: &mut PpcContext) {
    let fixed: Option<u64> = std::env::var("ITC_VBLANK_HZ").ok().and_then(|v| v.parse().ok()).filter(|&h| h > 0);
    if let Some(hz) = fixed {
        let base = crate::game::framerate::vblank_hz();
        tracing::warn!("[gpu] ITC_VBLANK_HZ={hz}: vblanks at {hz} Hz; the game steps per frame, so it runs {:.2}x speed", hz as f64 / base as f64);
    }
    // The rate can change while the game runs (the overlay's Frame limit).
    let period = || Duration::from_nanos(1_000_000_000 / fixed.unwrap_or_else(crate::game::framerate::vblank_hz));
    let mut next = Instant::now() + period();
    loop {
        let period = period();
        let now = Instant::now();
        if next > now {
            std::thread::sleep(next - now);
        }
        next += period;
        VBLANKS.fetch_add(1, Ordering::Relaxed);
        mmio_write(0x1951, 1); // interrupt status: vblank
        dispatch_interrupt(ctx, 0, 2);
    }
}

fn start_once() {
    if STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    // Registers Xenia answers with fixed values.
    mmio_write(0x0F00, 0x0810_0748); // RB_EDRAM_TIMING
    mmio_write(0x0F01, 0x0000_200E); // RB_BC_CONTROL
    mmio_write(0x194C, 0x0000_02D0); // D1MODE_V_COUNTER
    mmio_write(0x1951, 0x0000_0001); // interrupt status
    mmio_write(0x1961, 0x0500_02D0); // D1MODE_VIEWPORT_SIZE
    thread::spawn_host_guest("gpu-cp", command_processor);
    thread::spawn_host_guest("gpu-vblank", vblank);
}

pub fn initialize_ring(physical: u32, size_log2: u32) {
    let dwords = (1u32 << (size_log2 + 3)) / 4;
    RING.store(memory::physical(physical), Ordering::Release);
    RING_DWORDS.store(dwords, Ordering::Release);
    tracing::info!("[gpu] ring buffer at {physical:08X}, {} bytes", dwords * 4);
    start_once();
}

pub fn enable_rptr_writeback(physical: u32, block_log2: u32) {
    RPTR_WRITEBACK.store(memory::physical(physical), Ordering::Release);
    tracing::info!("[gpu] read pointer write-back at {physical:08X} (block 2^{block_log2})");
}

pub fn set_interrupt_callback(callback: u32, data: u32) {
    CALLBACK_DATA.store(data, Ordering::Release);
    CALLBACK.store(callback, Ordering::Release);
    tracing::info!("[gpu] interrupt callback {callback:08X} (data {data:08X})");
}

pub fn log_totals() {
    tracing::info!(
        "[gpu] totals: {} frames, {} draws skipped, {} packets, {} vblanks, {} interrupts",
        frames(),
        DRAWS.load(Ordering::Relaxed),
        PACKETS.load(Ordering::Relaxed),
        VBLANKS.load(Ordering::Relaxed),
        INTERRUPTS.load(Ordering::Relaxed)
    );
    let s = SUMMARY.lock().unwrap();
    if !s.is_empty() {
        tracing::info!("[gpu] renderer totals: {s}");
    }
}

/// Colour bars over a grid, drawn into a tiled k_8_8_8_8 surface and shown
/// through the same path as the game's frames: a VdSwap packet run by a
/// command processor (a fake XE_SWAP).
pub fn test_pattern() -> Frame {
    struct Collect(Option<Frame>);
    impl Host for Collect {
        fn interrupt(&mut self, _: u32, _: u32) {}
        fn swap(&mut self, frame: Presented) {
            self.0 = Some(frame.into_frame());
        }
    }
    let (w, h) = (1280u32, 720u32);
    let pitch = (w + 31) & !31;
    let surface = crate::heap::physical().alloc(pitch * ((h + 31) & !31) * 4, 0x1000);
    const BARS: [u32; 8] = [0xFFC0C0C0, 0xFFC0C000, 0xFF00C0C0, 0xFF00C000, 0xFFC000C0, 0xFFC00000, 0xFF0000C0, 0xFF101010];
    for y in 0..h {
        for x in 0..w {
            let mut c = BARS[(x * 8 / w) as usize];
            if x % 80 == 0 || y % 80 == 0 {
                c = 0xFFFFFFFF;
            }
            if y >= h * 3 / 4 {
                let v = x * 255 / (w - 1);
                c = 0xFF00_0000 | v << 16 | v << 8 | v;
            }
            tiling::gpu_store(surface + tiling::tiled_offset_2d(x, y, pitch, 2) * 4, 2, c);
        }
    }
    let fetch = [1 << 31 | (pitch / 32) << 22, surface | 2 << 6 | 6, (h - 1) << 13 | (w - 1), 0, 0, 0];
    let packet = crate::heap::physical().alloc(64 * 4, 32);
    vd::write_swap_packet(packet, fetch, w, h);
    let mut cp = Cp::new();
    let mut host = Collect(None);
    cp.execute_indirect(&mut host, memory::physical(packet), 64);
    crate::heap::physical().free(packet);
    crate::heap::physical().free(surface);
    host.0.expect("the fake XE_SWAP presented nothing")
}

#[cfg(test)]
mod tests;

/// FxHash (rustc's hasher) for the renderer's maps: their keys are small
/// plain values looked up thousands of times a frame, where SipHash showed
/// in profiles. Not DoS-resistant, which nothing here needs.
pub mod fx {
    use std::hash::{BuildHasherDefault, Hasher};

    #[derive(Default, Clone, Copy)]
    pub struct FxHasher(u64);

    const K: u64 = 0x517c_c1b7_2722_0a95;

    impl FxHasher {
        #[inline]
        fn add(&mut self, w: u64) {
            self.0 = (self.0.rotate_left(5) ^ w).wrapping_mul(K);
        }
    }

    impl Hasher for FxHasher {
        #[inline]
        fn write(&mut self, bytes: &[u8]) {
            let mut c = bytes.chunks_exact(8);
            for w in &mut c {
                self.add(u64::from_le_bytes(w.try_into().unwrap()));
            }
            let r = c.remainder();
            if !r.is_empty() {
                let mut b = [0u8; 8];
                b[..r.len()].copy_from_slice(r);
                self.add(u64::from_le_bytes(b));
            }
        }
        #[inline]
        fn write_u8(&mut self, i: u8) {
            self.add(i as u64);
        }
        #[inline]
        fn write_u16(&mut self, i: u16) {
            self.add(i as u64);
        }
        #[inline]
        fn write_u32(&mut self, i: u32) {
            self.add(i as u64);
        }
        #[inline]
        fn write_u64(&mut self, i: u64) {
            self.add(i);
        }
        #[inline]
        fn write_usize(&mut self, i: usize) {
            self.add(i as u64);
        }
        #[inline]
        fn finish(&self) -> u64 {
            self.0
        }
    }

    pub type Build = BuildHasherDefault<FxHasher>;
    pub type HashMap<K, V> = std::collections::HashMap<K, V, Build>;
    pub type HashSet<K> = std::collections::HashSet<K, Build>;
}

#[cfg(test)]
mod wait_tests {
    use super::consumed_at;

    #[test]
    fn consumed_target_is_at_or_past_the_write_pointer() {
        // Nothing pending.
        assert_eq!(consumed_at(0x13de1, 0x3de1, 0x4000), 0x13de1);
        // Pending commands, without and with a wrap.
        assert_eq!(consumed_at(0x13000, 0x3de1, 0x4000), 0x13de1);
        assert_eq!(consumed_at(0x13f00, 0x0100, 0x4000), 0x14100);
        // The CP read on into another thread's commands: past the target is done.
        assert!(0x13e4c >= consumed_at(0x13000, 0x3de1, 0x4000));
    }
}
