//! `ITC_D3D_TRACE=frame[-frame]`: those frames' Direct3D calls in itc.log.
//! Frames are counted by D3DDevice_Swap. Runs of draws are folded into one
//! line.

use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

static SWAPS: AtomicU64 = AtomicU64::new(0);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static DRAWS: Mutex<(u32, u64)> = Mutex::new((0, 0));

fn range() -> Option<&'static RangeInclusive<u64>> {
    static R: OnceLock<Option<RangeInclusive<u64>>> = OnceLock::new();
    R.get_or_init(|| {
        let v = std::env::var("ITC_D3D_TRACE").ok()?;
        let (a, b) = v.split_once('-').unwrap_or((&v, &v));
        Some(a.trim().parse().ok()?..=b.trim().parse().ok()?)
    })
    .as_ref()
}

/// The D3D frame being built (swaps so far).
pub fn frame() -> u64 {
    SWAPS.load(Ordering::Relaxed)
}

#[inline]
pub fn on() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// D3DDevice_Swap returned: the next frame starts.
pub fn next_frame() {
    if on() {
        flush_draws();
    }
    let n = SWAPS.fetch_add(1, Ordering::Relaxed) + 1;
    ACTIVE.store(range().is_some_and(|r| r.contains(&n)), Ordering::Relaxed);
}

pub fn draw(count: u32) {
    let mut d = DRAWS.lock().unwrap();
    d.0 += 1;
    d.1 += count as u64;
}

fn flush_draws() {
    let d = std::mem::take(&mut *DRAWS.lock().unwrap());
    if d.0 != 0 {
        tracing::info!("[d3d]     {} draws, {} vertices/indices", d.0, d.1);
    }
}

pub fn line(text: std::fmt::Arguments) {
    flush_draws();
    tracing::info!("[d3d] {}: {text}", frame());
}
