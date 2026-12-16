//! `ITC_D3D_TRACE=frame[-frame]`: those frames' Direct3D calls in itc.log.
//! Frames are counted by D3DDevice_Swap. Runs of draws are folded into one
//! line.

use crate::memory::ld32;
use abi::PpcContext;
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

/// When `ITC_FETCH_TRACE_RING` is on: the frame its watch ends.
static RING_FRAME: AtomicU64 = AtomicU64::new(0);

/// `ITC_FETCH_TRACE=base,...` (hex texture base addresses, debug): when a
/// fetch constant with one of those bases is flushed, logs the slot and the
/// guest back chain (first 200 times), and for the first 6 the texture
/// object D3D set on the slot (device + 0x3000 + 4·slot) and the words that
/// point at it.
///
/// `ITC_FETCH_TRACE_RING=lo-hi` (hex guest range, e.g. the draw-record ring
/// 40100000-40700000): at the first hit, for 3 frames, records the code that
/// stores a pointer within 16 texture objects (0x34 bytes each) of it
/// there (watch_write range mode).
pub fn fetch(ctx: &PpcContext, dev: u32, mask: u64) {
    static BASES: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
    static N: AtomicU64 = AtomicU64::new(0);
    let bases = BASES.get_or_init(|| {
        std::env::var("ITC_FETCH_TRACE").unwrap_or_default().split(',').filter_map(|v| u32::from_str_radix(v.trim(), 16).ok()).collect()
    });
    if bases.is_empty() {
        return;
    }
    let end = RING_FRAME.load(Ordering::Relaxed);
    if end != 0 && crate::gpu::frames() >= end {
        RING_FRAME.store(0, Ordering::Relaxed);
        crate::game::watch_write::disarm_range();
    }
    for b in 0..32u32 {
        if mask & (1u64 << (63 - b)) == 0 {
            continue;
        }
        let w1 = unsafe { ld32(dev + super::direct::dev::FETCH + 24 * b + 4) };
        if !bases.contains(&(w1 & 0xFFFF_F000)) {
            continue;
        }
        let n = N.fetch_add(1, Ordering::Relaxed);
        if n >= 200 {
            continue;
        }
        let chain = crate::debug::back_chain(ctx.lr as u32, ctx.r[1] as u32, 10);
        let chain: Vec<String> = chain.iter().map(|a| format!("{a:08X}")).collect();
        tracing::info!("[fetch-trace] frame {}: slot {b} base {:08X} < {}", crate::gpu::frames(), w1 & 0xFFFF_F000, chain.join(" < "));
        if n >= 6 {
            continue;
        }
        let p = unsafe { ld32(dev + 0x3000 + 4 * b) };
        let refs = crate::game::frame_scan::words_equal(p, 24);
        tracing::info!(
            "[fetch-trace]   texture {p:08X} (dword 1 {:08X}); words pointing at it: {}",
            if crate::memory::readable(p) { unsafe { ld32(p + 0x20) } } else { 0 },
            refs.iter().map(|a| format!("{a:08X}")).collect::<Vec<_>>().join(" ")
        );
        if n == 0
            && let Some((lo, hi)) = std::env::var("ITC_FETCH_TRACE_RING").ok().and_then(|v| {
                let (a, b) = v.split_once('-')?;
                Some((u32::from_str_radix(a, 16).ok()?, u32::from_str_radix(b, 16).ok()?))
            })
        {
            crate::game::watch_write::arm_range(lo, hi, p - 0x34 * 16, p + 0x34 * 16);
            RING_FRAME.store(crate::gpu::frames() + 3, Ordering::Relaxed);
        }
    }
}
