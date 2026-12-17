//! The runtime for the recompiled Import Tuner Challenge: it replaces the
//! Xbox 360 kernel, XAM and GPU for the guest code (`guest::FUNCTIONS`).

pub mod apu;
pub mod d3d;
pub mod debug;
pub mod game;
pub mod gpu;
pub mod heap;
pub mod imports;
pub mod input;
pub mod kernel;
pub mod loader;
pub mod log;
pub mod memory;
pub mod overlay;
pub mod platform;
pub mod runtime;
pub mod vfs;
pub mod xam;

use std::path::Path;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

/// After loading: the file system, the GPU front end (and the window
/// unless headless).
pub fn startup(game: &Path, user: &Path, _headless: bool) {
    vfs::init(game, user);
    // SDL's gamepad subsystem, on the main thread before the window's SDL.
    input::init();
    apu::init();
    overlay::init(user);
    game::framerate::init(overlay::frame_limit_setting(), overlay::menu_limit_setting());
}

pub enum Outcome {
    EntryReturned(u32),
    TimeUp,
    WindowClosed,
}

/// The main thread's loop until the guest entry returns, time is up or the
/// window closes.
pub fn main_loop(entry_done: &Receiver<u32>, deadline: Option<Instant>, headless: bool) -> Outcome {
    let mut window = None;
    if !headless {
        // ITC_WINDOW_SIZE=WxH: the window's initial size (default 1280x720).
        let (ww, wh) = std::env::var("ITC_WINDOW_SIZE")
            .ok()
            .and_then(|v| {
                let (w, h) = v.split_once('x')?;
                Some((w.parse().ok()?, h.parse().ok()?))
            })
            .unwrap_or((1280, 720));
        match gpu::window::Window::new("Import Tuner Challenge", ww, wh) {
            Ok(mut w) => {
                if let Err(e) = w.present(gpu::test_pattern()) {
                    tracing::warn!("[window] the test pattern: {e:#}");
                }
                window = Some(w);
            }
            Err(e) => tracing::warn!("[window] no window ({e:#}); running headless"),
        }
    }
    if let Some(w) = window.as_mut() {
        let outcome = window_loop(w, entry_done, deadline);
        // Dropping the window quits SDL, audio included, while the audio
        // thread may still be using its stream.
        apu::shutdown();
        return outcome;
    }
    // Nobody shows frames: the renderer skips their host copies.
    gpu::consumer::set(gpu::consumer::NONE);
    loop {
        let wait = deadline.map_or(Duration::from_millis(100), |d| {
            d.saturating_duration_since(Instant::now()).min(Duration::from_millis(100))
        });
        match entry_done.recv_timeout(wait) {
            Ok(code) => return Outcome::EntryReturned(code),
            Err(RecvTimeoutError::Disconnected) => return Outcome::EntryReturned(0xFFFF_FFFF),
            Err(RecvTimeoutError::Timeout) => {}
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Outcome::TimeUp;
        }
    }
}

fn window_loop(w: &mut gpu::window::Window, entry_done: &Receiver<u32>, deadline: Option<Instant>) -> Outcome {
    let mut seen = 0;
    let mut last_title = Instant::now();
    let mut title_frames = 0;
    loop {
        if let gpu::window::Poll::Closed = w.poll() {
            return Outcome::WindowClosed;
        }
        match entry_done.try_recv() {
            Ok(code) => return Outcome::EntryReturned(code),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => return Outcome::EntryReturned(0xFFFF_FFFF),
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Outcome::TimeUp;
        }
        if let Some((n, frame)) = gpu::take_presented(seen) {
            seen = n;
            if let Err(e) = w.present_frame(frame) {
                tracing::warn!("[window] present: {e:#}");
            }
        } else {
            std::thread::sleep(Duration::from_millis(2));
        }
        if last_title.elapsed() >= Duration::from_secs(1) {
            let f = gpu::frames();
            w.set_title(&format!("Import Tuner Challenge - {} fps", f - title_frames));
            title_frames = f;
            last_title = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests;
