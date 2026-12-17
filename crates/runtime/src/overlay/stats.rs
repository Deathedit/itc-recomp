//! What the stats panel shows, and where it comes from:
//! - frame times: the interval between the game's swaps (`gpu::present`);
//! - CPU: the process's user + system time over wall time and cores
//!   (`/proc/self/stat` on Linux, `GetProcessTimes` on Windows);
//! - GPU: busy time from timestamp queries around the renderer's command
//!   buffers (`GpuTimer`) over wall time;
//! - RAM: resident set (`/proc/self/statm`; Windows `GetProcessMemoryInfo`
//!   working set) over physical memory (`/proc/meminfo`; Windows
//!   `GlobalMemoryStatusEx`);
//! - VRAM: VK_EXT_memory_budget's usage of the largest device-local heap
//!   over its size (the heap size alone without the extension);
//! - draws, resolves, pipelines and textures cached: the renderer's
//!   counters at the end of each frame (the `[vk] frame N` line);
//! - game speed: game time stepped over wall time (`framerate::game_speed`).
//! Text values are averaged over 500 ms; the graph has a bar per frame.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Instant;

/// The frame rate the game is limited to (30, the Frame limit or the Menu
/// limit); below it the game still runs at normal speed down to 30.
pub fn target_fps() -> f32 {
    crate::game::framerate::rate() as f32
}
pub const GRAPH_BARS: usize = 55;
const HISTORY: usize = 300;

static FRAMES: Mutex<Frames> = Mutex::new(Frames { last: None, times: VecDeque::new(), count: 0 });

struct Frames {
    last: Option<Instant>,
    /// Frame times, ms (newest last).
    times: VecDeque<f32>,
    count: u64,
}

// Renderer counters (written by the renderer's end-of-frame hook).
static R_FRAMES: AtomicU64 = AtomicU64::new(0);
static R_DRAWS: AtomicU64 = AtomicU64::new(0);
static R_RESOLVES: AtomicU64 = AtomicU64::new(0);
static R_PIPELINES: AtomicU64 = AtomicU64::new(0);
static R_TEXTURES: AtomicU64 = AtomicU64::new(0);
static GPU_BUSY_NS: AtomicU64 = AtomicU64::new(0);
static VRAM_USED: AtomicU64 = AtomicU64::new(0);
static VRAM_TOTAL: AtomicU64 = AtomicU64::new(0);
/// The renderer device's Vulkan version (major << 16 | minor), 0 unknown.
static VK_VERSION: AtomicU32 = AtomicU32::new(0);
/// The size of the last frame the renderer presented (width << 32 | height):
/// the internal resolution, before the window scales it. 0 unknown.
static RENDER_SIZE: AtomicU64 = AtomicU64::new(0);

/// A game swap (CP thread).
pub fn frame_presented() {
    let now = Instant::now();
    let mut f = FRAMES.lock().unwrap();
    if let Some(last) = f.last {
        let ms = (now - last).as_secs_f32() * 1000.0;
        if f.times.len() == HISTORY {
            f.times.pop_front();
        }
        f.times.push_back(ms);
    }
    f.last = Some(now);
    f.count += 1;
}

/// The renderer's end of frame: this frame's draws and resolves, the
/// pipeline and texture caches' sizes.
pub fn renderer_frame(draws: u64, resolves: u64, pipelines: usize, textures: usize) {
    R_DRAWS.fetch_add(draws, Ordering::Relaxed);
    R_RESOLVES.fetch_add(resolves, Ordering::Relaxed);
    R_PIPELINES.store(pipelines as u64, Ordering::Relaxed);
    R_TEXTURES.store(textures as u64, Ordering::Relaxed);
    R_FRAMES.fetch_add(1, Ordering::Release);
}

pub fn add_gpu_busy(ns: u64) {
    GPU_BUSY_NS.fetch_add(ns, Ordering::Relaxed);
}

pub fn set_vram(used: u64, total: u64) {
    VRAM_USED.store(used, Ordering::Relaxed);
    VRAM_TOTAL.store(total, Ordering::Relaxed);
}

/// A frame the renderer presented, at `width` x `height`.
pub fn set_render_size(width: u32, height: u32) {
    RENDER_SIZE.store((width as u64) << 32 | height as u64, Ordering::Relaxed);
}

pub fn set_vulkan_version(api: u32) {
    VK_VERSION.store(ash::vk::api_version_major(api) << 16 | ash::vk::api_version_minor(api), Ordering::Relaxed);
}

/// The 500 ms averages the panel shows.
#[derive(Clone, Debug, Default)]
pub struct View {
    pub fps: f32,
    pub ms: f32,
    pub low1: f32,
    pub cpu: f32,
    pub gpu: f32,
    pub ram: (u64, u64),
    pub vram: (u64, u64),
    pub draws: u64,
    pub resolves: u64,
    pub pipelines: u64,
    pub textures: u64,
    pub vulkan: Option<(u32, u32)>,
    /// The internal resolution (the presented frame's size), if known.
    pub render_size: Option<(u32, u32)>,
    /// Game time over wall time (1.0: normal speed; below 30 frames/s less).
    pub speed: f32,
}

pub struct Sampler {
    at: Option<Instant>,
    frames: u64,
    cpu: u64,
    gpu_ns: u64,
    r_frames: u64,
    r_draws: u64,
    r_resolves: u64,
    pub view: View,
}

impl Default for Sampler {
    fn default() -> Sampler {
        Sampler { at: None, frames: 0, cpu: 0, gpu_ns: 0, r_frames: 0, r_draws: 0, r_resolves: 0, view: View::default() }
    }
}

impl Sampler {
    /// Refreshes the view when 500 ms have passed (or on first use).
    pub fn tick(&mut self) -> &View {
        let now = Instant::now();
        if self.at.is_some_and(|t| (now - t).as_millis() < 500) {
            return &self.view;
        }
        let dt = self.at.map_or(0.0, |t| (now - t).as_secs_f64());
        let (frames, times): (u64, Vec<f32>) = {
            let f = FRAMES.lock().unwrap();
            (f.count, f.times.iter().copied().collect())
        };
        let cpu = process_cpu_ns();
        let gpu_ns = GPU_BUSY_NS.load(Ordering::Relaxed);
        let r_frames = R_FRAMES.load(Ordering::Acquire);
        let r_draws = R_DRAWS.load(Ordering::Relaxed);
        let r_resolves = R_RESOLVES.load(Ordering::Relaxed);
        let v = &mut self.view;
        if dt > 0.0 {
            let n = frames - self.frames;
            v.fps = (n as f64 / dt) as f32;
            v.ms = if n > 0 { (dt * 1000.0 / n as f64) as f32 } else { 0.0 };
            let cores = std::thread::available_parallelism().map_or(1, |n| n.get()) as f64;
            v.cpu = ((cpu.saturating_sub(self.cpu)) as f64 / (dt * 1e9 * cores) * 100.0).clamp(0.0, 100.0) as f32;
            v.gpu = ((gpu_ns.saturating_sub(self.gpu_ns)) as f64 / (dt * 1e9) * 100.0).clamp(0.0, 100.0) as f32;
            v.speed = crate::game::framerate::game_speed();
            let rf = r_frames - self.r_frames;
            if rf > 0 {
                v.draws = (r_draws - self.r_draws) / rf;
                v.resolves = (r_resolves - self.r_resolves) / rf;
            }
        }
        // 1% low: the 99th percentile frame time over the history.
        if !times.is_empty() {
            let mut t = times;
            t.sort_by(|a, b| a.total_cmp(b));
            let p99 = t[((t.len() as f32 * 0.99) as usize).min(t.len() - 1)];
            v.low1 = if p99 > 0.0 { 1000.0 / p99 } else { 0.0 };
        }
        v.pipelines = R_PIPELINES.load(Ordering::Relaxed);
        v.textures = R_TEXTURES.load(Ordering::Relaxed);
        v.ram = memory();
        v.vram = (VRAM_USED.load(Ordering::Relaxed), VRAM_TOTAL.load(Ordering::Relaxed));
        let vk = VK_VERSION.load(Ordering::Relaxed);
        v.vulkan = (vk != 0).then_some((vk >> 16, vk & 0xFFFF));
        let rs = RENDER_SIZE.load(Ordering::Relaxed);
        v.render_size = (rs != 0).then_some(((rs >> 32) as u32, rs as u32));
        self.at = Some(now);
        self.frames = frames;
        self.cpu = cpu;
        self.gpu_ns = gpu_ns;
        self.r_frames = r_frames;
        self.r_draws = r_draws;
        self.r_resolves = r_resolves;
        &self.view
    }
}

/// The newest `n` frame times (ms), oldest first.
pub fn graph(n: usize) -> Vec<f32> {
    let f = FRAMES.lock().unwrap();
    let skip = f.times.len().saturating_sub(n);
    f.times.iter().skip(skip).copied().collect()
}

/// User + system CPU time of the whole process, ns.
#[cfg(target_os = "linux")]
pub fn process_cpu_ns() -> u64 {
    let Ok(s) = std::fs::read_to_string("/proc/self/stat") else { return 0 };
    // Fields after the parenthesised command name: utime is the 14th
    // field overall, stime the 15th.
    let Some(rest) = s.rfind(')').map(|i| &s[i + 2..]) else { return 0 };
    let f: Vec<&str> = rest.split_whitespace().collect();
    let ticks = f.get(11).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0) + f.get(12).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
    ticks * 1_000_000_000 / hz
}

#[cfg(windows)]
pub fn process_cpu_ns() -> u64 {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
    let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut c, mut e, mut k, mut u) = (z, z, z, z);
    let ok = unsafe { GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) };
    if ok == 0 {
        return 0;
    }
    let t = |f: FILETIME| (f.dwHighDateTime as u64) << 32 | f.dwLowDateTime as u64;
    (t(k) + t(u)) * 100 // 100 ns units
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn process_cpu_ns() -> u64 {
    0
}

/// (process resident bytes, physical memory bytes).
#[cfg(target_os = "linux")]
pub fn memory() -> (u64, u64) {
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(1) as u64;
    let rss = std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| s.split_whitespace().nth(1).and_then(|v| v.parse::<u64>().ok()))
        .map_or(0, |p| p * page);
    let total = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|s| s.lines().find(|l| l.starts_with("MemTotal:")).and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok()))
        .map_or(0, |kb| kb * 1024);
    (rss, total)
}

#[cfg(windows)]
pub fn memory() -> (u64, u64) {
    use windows_sys::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut pmc: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    let rss = if unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb) } != 0 { pmc.WorkingSetSize as u64 } else { 0 };
    let mut ms: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    let total = if unsafe { GlobalMemoryStatusEx(&mut ms) } != 0 { ms.ullTotalPhys } else { 0 };
    (rss, total)
}

#[cfg(not(any(target_os = "linux", windows)))]
pub fn memory() -> (u64, u64) {
    (0, 0)
}

/// "1.9 / 16 GB".
pub fn gb_pair(used: u64, total: u64) -> String {
    let g = |b: u64| b as f64 / (1u64 << 30) as f64;
    let t = g(total);
    if t >= 10.0 { format!("{:.1} / {:.0} GB", g(used), t) } else { format!("{:.1} / {:.1} GB", g(used), t) }
}

/// 1342 -> "1,342".
pub fn thousands(v: u64) -> String {
    let s = v.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_and_probes() {
        assert_eq!(thousands(1342), "1,342");
        assert_eq!(thousands(850), "850");
        assert_eq!(thousands(1_000_000), "1,000,000");
        assert_eq!(gb_pair(2040 << 20, 16 << 30), "2.0 / 16 GB");
        assert_eq!(gb_pair(1126 << 20, 8 << 30), "1.1 / 8.0 GB");
        let (rss, total) = memory();
        assert!(rss > 0 && total > rss, "{rss} {total}");
        let a = process_cpu_ns();
        let mut x = 0u64;
        for i in 0..20_000_000u64 {
            x = x.wrapping_add(i * i);
        }
        std::hint::black_box(x);
        assert!(process_cpu_ns() >= a);
    }
}
