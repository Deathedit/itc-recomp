//! The runtime for the recompiled Import Tuner Challenge: it replaces the
//! Xbox 360 kernel, XAM and GPU for the guest code (`guest::FUNCTIONS`).

pub mod debug;
pub mod gpu;
pub mod heap;
pub mod imports;
pub mod input;
pub mod kernel;
pub mod loader;
pub mod log;
pub mod memory;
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
}

pub enum Outcome {
    EntryReturned(u32),
    TimeUp,
    WindowClosed,
}

/// The main thread's loop until the guest entry returns, time is up or the
/// window closes.
pub fn main_loop(entry_done: &Receiver<u32>, deadline: Option<Instant>, _headless: bool) -> Outcome {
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

#[cfg(test)]
mod tests;
