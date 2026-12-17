//! Sound: the XAudio render driver (the XAudio* imports), SDL3 output and
//! the XMA decoder hardware (`xma`).
//!
//! XAudio (XDK 2.0) registers one render driver client: a guest callback
//! (8245FBE0) that mixes the next frame on the guest CPU (XACT's PCM voices,
//! and the XMA voices' decoded output) and hands it back through
//! XAudioSubmitRenderDriverFrame: 256 samples x 6 channels (FL FR C LFE SL
//! SR), planar big-endian floats, 48 kHz. On the console the driver calls it
//! from its DPC every 5.33 ms; here a host thread with a guest context (the
//! pump, "audio") calls it whenever the SDL stream has less than a few
//! frames queued, so the device's clock paces the game's audio.
//!
//! - `ITC_NO_AUDIO=1`: no device; the pump keeps real time and drops frames.
//! - `ITC_DUMP_AUDIO=file.wav`: the mix as a 6-channel float WAV.
//! - `ITC_VOLUME=0..1`: the master volume (on the output).
//! - `ITC_VOLUME_EFFECTS`, `ITC_VOLUME_MUSIC` (0..1): XAudio's two voice
//!   categories as the game reads them (XAudioGetVoiceCategoryVolume): the
//!   game scales its voices by them.

pub mod hal;
pub mod xma;

use xma::{XMACreateContext, XMAReleaseContext};

use crate::imports::ImportList;
use crate::memory::{ld32, st32};
use abi::guest_import;
use std::io::{Seek, SeekFrom, Write};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const SAMPLE_RATE: u32 = 48000;
pub const CHANNELS: usize = 6;
pub const FRAME_SAMPLES: usize = 256;
const FRAME_FLOATS: usize = FRAME_SAMPLES * CHANNELS;
const FRAME_BYTES: usize = FRAME_FLOATS * 4;
const DRIVER_HANDLE: u32 = 0x4155_0000;

struct Stream(*mut sdl3::sys::audio::SDL_AudioStream);
// SDL's audio streams lock themselves; the pointer is only used under OUT.
unsafe impl Send for Stream {}

struct Output {
    stream: Option<Stream>,
    dump: Option<WavDump>,
    /// The gain the last frame ended at (volume changes ramp across a frame).
    gain: f32,
}

static OUT: Mutex<Output> = Mutex::new(Output { stream: None, dump: None, gain: 1.0 });
static ENABLED: AtomicBool = AtomicBool::new(true);
/// Frames to keep queued at the device (its buffer twice over, plus two).
static QUEUED_TARGET: AtomicU32 = AtomicU32::new(6);
static SUBMITTED: AtomicU64 = AtomicU64::new(0);

/// XAudio's voice categories (0 effects, 1 music: the one the system's
/// music player turns down) and the bits changed since the game last asked.
static CATEGORY_VOLUME: Mutex<[f32; 2]> = Mutex::new([1.0, 1.0]);
static CATEGORY_CHANGED: AtomicU32 = AtomicU32::new(0);
static MASTER_VOLUME: Mutex<f32> = Mutex::new(1.0);

/// The master volume (0..1), applied on output (the overlay's setting).
pub fn set_master_volume(v: f32) {
    *MASTER_VOLUME.lock().unwrap() = v.clamp(0.0, 1.0);
}

/// An XAudio voice category's volume (0 effects, 1 music); the game reads
/// it back after the change mask says so.
pub fn set_category_volume(category: usize, v: f32) {
    let mut c = CATEGORY_VOLUME.lock().unwrap();
    if let Some(slot) = c.get_mut(category) {
        if *slot != v.clamp(0.0, 1.0) {
            *slot = v.clamp(0.0, 1.0);
            CATEGORY_CHANGED.fetch_or(1 << category, Ordering::Relaxed);
        }
    }
}

fn env_volume(name: &str) -> Option<f32> {
    std::env::var(name).ok().and_then(|v| v.parse::<f32>().ok()).map(|v| v.clamp(0.0, 1.0))
}

/// Before the game runs (main thread): SDL's audio subsystem, the XMA
/// context array and its registers.
pub fn init() {
    if let Some(v) = env_volume("ITC_VOLUME") {
        *MASTER_VOLUME.lock().unwrap() = v;
    }
    {
        let mut c = CATEGORY_VOLUME.lock().unwrap();
        if let Some(v) = env_volume("ITC_VOLUME_EFFECTS") {
            c[0] = v;
            CATEGORY_CHANGED.fetch_or(1, Ordering::Relaxed);
        }
        if let Some(v) = env_volume("ITC_VOLUME_MUSIC") {
            c[1] = v;
            CATEGORY_CHANGED.fetch_or(2, Ordering::Relaxed);
        }
    }
    if let Ok(path) = std::env::var("ITC_DUMP_AUDIO") {
        match WavDump::create(std::path::Path::new(&path)) {
            Ok(d) => {
                tracing::info!("[audio] ITC_DUMP_AUDIO: the mix to {path} (48 kHz, 6 channels, float)");
                OUT.lock().unwrap().dump = Some(d);
            }
            Err(e) => tracing::warn!("[audio] ITC_DUMP_AUDIO {path}: {e}"),
        }
    }
    if std::env::var("ITC_NO_AUDIO").is_ok_and(|v| v != "0") {
        ENABLED.store(false, Ordering::Relaxed);
        tracing::info!("[audio] ITC_NO_AUDIO: no output device; frames are dropped in real time");
    } else {
        use sdl3::sys::init as sdl_init;
        unsafe {
            // PulseAudio first (PipeWire serves it too); SDL_AUDIO_DRIVER overrides.
            #[cfg(target_os = "linux")]
            sdl3::sys::hints::SDL_SetHintWithPriority(sdl3::sys::hints::SDL_HINT_AUDIO_DRIVER, c"pulseaudio,pipewire,alsa".as_ptr(), sdl3::sys::hints::SDL_HINT_DEFAULT);
            if !sdl_init::SDL_InitSubSystem(sdl_init::SDL_INIT_AUDIO) {
                tracing::warn!("[audio] SDL audio: {}; no output", sdl_error());
                ENABLED.store(false, Ordering::Relaxed);
            }
        }
    }
    xma::init();
}

fn sdl_error() -> String {
    unsafe { std::ffi::CStr::from_ptr(sdl3::sys::error::SDL_GetError()) }.to_string_lossy().into_owned()
}

fn open_device() {
    use sdl3::sys::audio::*;
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let spec = SDL_AudioSpec { format: SDL_AUDIO_F32, channels: CHANNELS as i32, freq: SAMPLE_RATE as i32 };
    let stream = unsafe { SDL_OpenAudioDeviceStream(SDL_AUDIO_DEVICE_DEFAULT_PLAYBACK, &spec, None, std::ptr::null_mut()) };
    if stream.is_null() {
        tracing::warn!("[audio] no output device: {}", sdl_error());
        ENABLED.store(false, Ordering::Relaxed);
        return;
    }
    unsafe { SDL_ResumeAudioStreamDevice(stream) };
    let dev = unsafe { SDL_GetAudioStreamDevice(stream) };
    let mut dspec = SDL_AudioSpec { format: SDL_AUDIO_F32, channels: 0, freq: 0 };
    let mut dframes = 0;
    unsafe { SDL_GetAudioDeviceFormat(dev, &mut dspec, &mut dframes) };
    let secs = if dspec.freq > 0 { dframes as f64 / dspec.freq as f64 } else { 0.01 };
    let mut target = (2.0 * secs * SAMPLE_RATE as f64 / FRAME_SAMPLES as f64).ceil() as u32 + 2;
    if let Some(ms) = std::env::var("ITC_AUDIO_LATENCY").ok().and_then(|v| v.parse::<f64>().ok()) {
        target = ((ms / 1000.0 * SAMPLE_RATE as f64 / FRAME_SAMPLES as f64).ceil() as u32).clamp(1, 375);
    }
    QUEUED_TARGET.store(target, Ordering::Relaxed);
    let name = unsafe { SDL_GetAudioDeviceName(dev) };
    let name = if name.is_null() { "?".into() } else { unsafe { std::ffi::CStr::from_ptr(name) }.to_string_lossy().into_owned() };
    let driver = unsafe { SDL_GetCurrentAudioDriver() };
    let driver = if driver.is_null() { "?".into() } else { unsafe { std::ffi::CStr::from_ptr(driver) }.to_string_lossy().into_owned() };
    tracing::info!(
        "[audio] output: {name} via {driver} (device {} Hz, {} channels, {dframes} frames); {target} frames queued ({:.1} ms)",
        dspec.freq,
        dspec.channels,
        target as f64 * FRAME_SAMPLES as f64 * 1000.0 / SAMPLE_RATE as f64
    );
    OUT.lock().unwrap().stream = Some(Stream(stream));
}

/// Closes the output device before SDL quits (the window's drop). The audio
/// thread goes on with real-time pacing and drops its frames: the stream is
/// only used under OUT, so it never sees a destroyed one.
pub fn shutdown() {
    let mut out = OUT.lock().unwrap();
    ENABLED.store(false, Ordering::Relaxed);
    if let Some(s) = out.stream.take() {
        unsafe { sdl3::sys::audio::SDL_DestroyAudioStream(s.0) };
    }
}

/// Frames the device has yet to play; without one, what a real-time device
/// would still hold.
fn queued_frames(start: Instant) -> u64 {
    if let Some(s) = OUT.lock().unwrap().stream.as_ref() {
        return unsafe { sdl3::sys::audio::SDL_GetAudioStreamQueued(s.0) }.max(0) as u64 / FRAME_BYTES as u64;
    }
    let played = (start.elapsed().as_secs_f64() * SAMPLE_RATE as f64 / FRAME_SAMPLES as f64) as u64;
    SUBMITTED.load(Ordering::Relaxed).saturating_sub(played)
}

// ---- stats ----

#[derive(Default)]
struct Stats {
    frames: u64,
    peak: f32,
    sum_sq: f64,
    samples: u64,
    clipped: u64,
}

static STATS: Mutex<Stats> = Mutex::new(Stats { frames: 0, peak: 0.0, sum_sq: 0.0, samples: 0, clipped: 0 });

/// A frame of the game's mix (interleaved) to the device and the dump.
fn submit(frame: &mut [f32; FRAME_FLOATS]) {
    {
        let mut s = STATS.lock().unwrap();
        s.frames += 1;
        for &v in frame.iter() {
            let a = v.abs();
            s.peak = s.peak.max(a);
            s.sum_sq += (v as f64) * (v as f64);
            s.clipped += (a > 1.0) as u64;
        }
        s.samples += FRAME_FLOATS as u64;
    }
    let mut out = OUT.lock().unwrap();
    let (from, to) = (out.gain, *MASTER_VOLUME.lock().unwrap());
    if from != 1.0 || to != 1.0 {
        for i in 0..FRAME_SAMPLES {
            let g = from + (to - from) * (i + 1) as f32 / FRAME_SAMPLES as f32;
            for c in 0..CHANNELS {
                frame[i * CHANNELS + c] *= g;
            }
        }
    }
    out.gain = to;
    if let Some(s) = out.stream.as_ref() {
        unsafe { sdl3::sys::audio::SDL_PutAudioStreamData(s.0, frame.as_ptr() as *const _, FRAME_BYTES as i32) };
    }
    if let Some(d) = out.dump.as_mut() {
        d.write(frame);
    }
    drop(out);
    SUBMITTED.fetch_add(1, Ordering::Relaxed);
}

// ---- the render driver client ----

struct Client {
    callback: u32,
    /// A guest dword holding the callback's argument (the callback gets its address).
    arg_cell: u32,
    running: AtomicBool,
}

static CLIENT: Mutex<Option<std::sync::Arc<Client>>> = Mutex::new(None);

fn pump(ctx: &mut abi::PpcContext, client: std::sync::Arc<Client>) {
    let start = Instant::now();
    let mut last_line = Instant::now();
    let (mut last_submitted, mut underruns, mut calls) = (0u64, 0u64, 0u64);
    while client.running.load(Ordering::Relaxed) {
        let queued = queued_frames(start);
        if queued < QUEUED_TARGET.load(Ordering::Relaxed) as u64 {
            if queued == 0 && SUBMITTED.load(Ordering::Relaxed) > 64 {
                underruns += 1;
            }
            crate::kernel::thread::call_guest(ctx, client.callback, &[client.arg_cell as u64]);
            calls += 1;
        } else {
            std::thread::sleep(Duration::from_micros(500));
        }
        if last_line.elapsed() >= Duration::from_secs(10) {
            let secs = last_line.elapsed().as_secs_f64();
            let submitted = SUBMITTED.load(Ordering::Relaxed);
            let s = std::mem::take(&mut *STATS.lock().unwrap());
            let rms = if s.samples != 0 { (s.sum_sq / s.samples as f64).sqrt() } else { 0.0 };
            tracing::info!(
                "[audio] {:.1} frames/s ({calls} callbacks), {underruns} underruns; mix peak {:.3}, rms {:.4}, {} samples over 1.0",
                (submitted - last_submitted) as f64 / secs,
                s.peak,
                rms,
                s.clipped
            );
            last_submitted = submitted;
            underruns = 0;
            calls = 0;
            last_line = Instant::now();
        }
    }
    tracing::info!("[audio] the pump stopped");
}

guest_import! {
    /// callback[0] is the function, callback[1] its argument.
    pub fn XAudioRegisterRenderDriverClient(callback: u32, driver_out: u32) -> u32 {
        let mut cl = CLIENT.lock().unwrap();
        if cl.is_some() {
            tracing::warn!("[audio] a second render driver client: not supported");
            return 0xC000_0001;
        }
        let (f, arg) = unsafe { (ld32(callback), ld32(callback + 4)) };
        let arg_cell = crate::heap::alloc(4);
        unsafe { st32(arg_cell, arg) };
        if driver_out != 0 {
            unsafe { st32(driver_out, DRIVER_HANDLE) };
        }
        tracing::info!("[audio] render driver client: callback {f:08X}, argument {arg:08X}");
        open_device();
        let c = std::sync::Arc::new(Client { callback: f, arg_cell, running: AtomicBool::new(true) });
        *cl = Some(c.clone());
        crate::kernel::thread::spawn_host_guest("audio", move |ctx| pump(ctx, c));
        0
    }
}

guest_import! {
    pub fn XAudioUnregisterRenderDriverClient(driver: u32) -> u32 {
        if let Some(c) = CLIENT.lock().unwrap().take() {
            c.running.store(false, Ordering::Relaxed);
        }
        tracing::info!("[audio] render driver client {driver:08X} unregistered");
        0
    }
}

guest_import! {
    /// 256 samples of 6 channels, planar (channel c at samples + c * 1024
    /// bytes), big-endian floats.
    pub fn XAudioSubmitRenderDriverFrame(driver: u32, samples: u32) -> u32 {
        let mut frame = [0f32; FRAME_FLOATS];
        let src = unsafe { crate::memory::slice(samples, FRAME_BYTES) };
        for c in 0..CHANNELS {
            for i in 0..FRAME_SAMPLES {
                let o = (c * FRAME_SAMPLES + i) * 4;
                frame[i * CHANNELS + c] = f32::from_bits(u32::from_be_bytes([src[o], src[o + 1], src[o + 2], src[o + 3]]));
            }
        }
        submit(&mut frame);
        0
    }
}

guest_import! {
    /// The categories whose volume changed since the last call (bit per category).
    pub fn XAudioGetVoiceCategoryVolumeChangeMask(driver: u32, mask: u32) -> u32 {
        if mask != 0 {
            unsafe { st32(mask, CATEGORY_CHANGED.swap(0, Ordering::Relaxed)) };
        }
        0
    }
}

guest_import! {
    pub fn XAudioGetVoiceCategoryVolume(category: u32, out: u32) -> u32 {
        let v = CATEGORY_VOLUME.lock().unwrap().get(category as usize).copied().unwrap_or(1.0);
        if out != 0 {
            unsafe { abi::mem::stf32(out, v) };
        }
        0
    }
}

pub const IMPORTS: ImportList = crate::exports![
    XAudioRegisterRenderDriverClient,
    XAudioUnregisterRenderDriverClient,
    XAudioSubmitRenderDriverFrame,
    XAudioGetVoiceCategoryVolumeChangeMask,
    XAudioGetVoiceCategoryVolume,
    XMACreateContext,
    XMAReleaseContext,
];

// ---- ITC_DUMP_AUDIO ----

/// A WAV file of 32-bit float samples whose header is kept up to date (the
/// process may end without warning).
pub struct WavDump {
    file: std::fs::File,
    pending: Vec<u8>,
    data_bytes: u64,
    channels: u16,
}

impl WavDump {
    pub fn create(path: &std::path::Path) -> std::io::Result<WavDump> {
        WavDump::create_with(path, CHANNELS as u16)
    }

    pub fn create_with(path: &std::path::Path, channels: u16) -> std::io::Result<WavDump> {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let mut d = WavDump { file: std::fs::File::create(path)?, pending: Vec::new(), data_bytes: 0, channels };
        d.file.write_all(&wav_header(channels, SAMPLE_RATE, 0))?;
        Ok(d)
    }

    pub fn write(&mut self, samples: &[f32]) {
        for v in samples {
            self.pending.extend_from_slice(&v.to_le_bytes());
        }
        // About every half second.
        if self.pending.len() >= SAMPLE_RATE as usize * self.channels as usize * 2 {
            self.flush();
        }
    }

    pub fn flush(&mut self) {
        if self.file.write_all(&self.pending).is_ok() {
            self.data_bytes += self.pending.len() as u64;
        }
        self.pending.clear();
        let header = wav_header(self.channels, SAMPLE_RATE, self.data_bytes.min(u32::MAX as u64 - 64) as u32);
        let _ = self.file.seek(SeekFrom::Start(0)).and_then(|_| self.file.write_all(&header)).and_then(|_| self.file.seek(SeekFrom::End(0)));
    }
}

/// A 44-byte WAV header for IEEE float samples.
pub fn wav_header(channels: u16, rate: u32, data_bytes: u32) -> [u8; 44] {
    let mut h = [0u8; 44];
    h[0..4].copy_from_slice(b"RIFF");
    h[4..8].copy_from_slice(&(36 + data_bytes).to_le_bytes());
    h[8..16].copy_from_slice(b"WAVEfmt ");
    h[16..20].copy_from_slice(&16u32.to_le_bytes());
    h[20..22].copy_from_slice(&3u16.to_le_bytes()); // WAVE_FORMAT_IEEE_FLOAT
    h[22..24].copy_from_slice(&channels.to_le_bytes());
    h[24..28].copy_from_slice(&rate.to_le_bytes());
    h[28..32].copy_from_slice(&(rate * channels as u32 * 4).to_le_bytes());
    h[32..34].copy_from_slice(&(channels * 4).to_le_bytes());
    h[34..36].copy_from_slice(&32u16.to_le_bytes());
    h[36..40].copy_from_slice(b"data");
    h[40..44].copy_from_slice(&data_bytes.to_le_bytes());
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submitted_frame_is_deinterleaved_planar_be() {
        crate::runtime::test_init();
        let buf = crate::heap::alloc(FRAME_BYTES as u32);
        for c in 0..CHANNELS {
            for i in 0..FRAME_SAMPLES {
                let v = (c as f32 + 1.0) * 0.1 + i as f32 * 1e-4;
                unsafe { abi::mem::stf32(buf + ((c * FRAME_SAMPLES + i) * 4) as u32, v) };
            }
        }
        let before = SUBMITTED.load(Ordering::Relaxed);
        let mut ctx = abi::PpcContext::default();
        ctx.r[3] = DRIVER_HANDLE as u64;
        ctx.r[4] = buf as u64;
        unsafe { XAudioSubmitRenderDriverFrame(&mut ctx) };
        assert!(SUBMITTED.load(Ordering::Relaxed) > before);
        let s = STATS.lock().unwrap();
        assert!(s.peak >= 0.6 && s.peak < 0.7, "peak {}", s.peak);
    }

    #[test]
    fn categories_and_header() {
        crate::runtime::test_init();
        let out = crate::heap::alloc(8);
        let mut ctx = abi::PpcContext::default();
        ctx.r[3] = 1;
        ctx.r[4] = out as u64;
        unsafe { XAudioGetVoiceCategoryVolume(&mut ctx) };
        assert_eq!(unsafe { abi::mem::ldf32(out) }, 1.0);
        let h = wav_header(6, 48000, 1000);
        assert_eq!(&h[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(h[40..44].try_into().unwrap()), 1000);
        assert_eq!(u16::from_le_bytes(h[32..34].try_into().unwrap()), 24);
    }
}
