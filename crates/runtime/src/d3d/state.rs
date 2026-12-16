//! D3D's state flush before a draw, clear or resolve (the SetPending_*
//! helpers), done natively: the changed runs of the device's register shadow
//! go into D3D's ring as the same type-0 packets, byte for byte, that D3D's
//! own code writes, and the command processor takes them in bulk
//! (`Cp::set_registers`). D3D mirror step 6, docs/plans/d3d-mirror.md.
//!
//! Each helper gets a mask of dirty bits (MSB first) and copies one run of
//! registers per run of set bits. A run that doesn't fit before the ring's
//! limit goes to D3D's own code from there on (it kicks the ring off and
//! splits), so the bytes stay D3D's in every case.
//! `ITC_D3D_DIRECT=0` keeps D3D's code; `ITC_D3D_DIRECT_CHECK=1` runs both
//! and compares what they wrote.

use crate::memory::{host, ld32, st32};
use abi::PpcContext;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

/// The device's ring: the last dword written, and the limit a run must stay below.
const RING_PTR: u32 = 0x28;
const RING_LIMIT: u32 = 0x2C;
/// The device's fetch constants (32 x 6 dwords), registers 0x4800 on.
const FETCH_SHADOW: u32 = 0x400;
const FETCH_REGS: u32 = 0x4800;
/// A type-2 packet (padding).
const NOP: u32 = 0x8000_0000;

pub type Orig = unsafe extern "C-unwind" fn(&mut PpcContext);

/// Whether the helpers run natively (with the mirror, unless `ITC_D3D_DIRECT=0`).
pub fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = super::mirror() && std::env::var("ITC_D3D_DIRECT").map_or(true, |v| v != "0");
        tracing::info!("[d3d] state flush {}", if on { "native" } else { "D3D's own" });
        on
    })
}

fn check() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("ITC_D3D_DIRECT_CHECK").is_ok_and(|v| v != "0"))
}

/// Runs of set bits, MSB first: (first bit, length).
pub fn runs(mut mask: u64) -> impl Iterator<Item = (u32, u32)> {
    let mut pos = 0;
    std::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let lead = mask.leading_zeros();
        mask <<= lead;
        let n = (!mask).leading_zeros();
        let first = pos + lead;
        mask = mask.checked_shl(n).unwrap_or(0);
        pos = first + n;
        Some((first, n))
    })
}

/// The bits of `mask` from bit `first` (MSB first) on.
fn from_bit(mask: u64, first: u32) -> u64 {
    mask & (u64::MAX >> first)
}

/// Copies `bytes` of guest memory (both sides big-endian already).
unsafe fn copy(from: u32, to: u32, bytes: u32) {
    unsafe { std::ptr::copy_nonoverlapping(host(from), host(to), bytes as usize) }
}

/// What one helper writes, given the ring's last dword `p` and its limit.
/// Returns the new last dword, or `Err((p, rest))`: a run didn't fit, the
/// ring is at `p`, and D3D's code writes the bits `rest`.
type Flush = unsafe fn(dev: u32, mask: u64, reg: u32, src: u32, p: u32, limit: u32) -> Result<u32, (u32, u64)>;

/// SetPending_AluConstants (822AE1D0): one bit = 4 constants = 16 registers,
/// each run 16-byte aligned with type-2 padding.
unsafe fn alu(_dev: u32, mask: u64, reg: u32, src: u32, mut p: u32, limit: u32) -> Result<u32, (u32, u64)> {
    for (b, n) in runs(mask) {
        let words = 16 * n;
        if p.wrapping_add((words + 3) * 4) >= limit {
            return Err((p, from_bit(mask, b)));
        }
        let pad = match p & 0xF {
            4 => 1,
            0 => 2,
            0xC => 3,
            _ => 0,
        };
        for _ in 0..pad {
            p += 4;
            unsafe { st32(p, NOP) };
        }
        unsafe {
            st32(p + 4, (words - 1) << 16 | (reg + 16 * b));
            copy(src + 64 * b, p + 8, 4 * words);
        }
        p += 4 + 4 * words;
    }
    Ok(p)
}

/// SetPending_RenderStates (822ADE30): one bit = one register.
unsafe fn render_states(_dev: u32, mask: u64, reg: u32, src: u32, mut p: u32, limit: u32) -> Result<u32, (u32, u64)> {
    for (b, n) in runs(mask) {
        if p.wrapping_add(4 * n) >= limit {
            return Err((p, from_bit(mask, b)));
        }
        unsafe {
            st32(p + 4, (n - 1) << 16 | (reg + b));
            copy(src + 4 * b, p + 8, 4 * n);
        }
        p += 4 + 4 * n;
    }
    Ok(p)
}

/// SetPending_FetchConstants (822AE070): one bit = one 6-dword fetch
/// constant, each run's data 8-byte aligned, then D3D's 4-dword tail (a
/// 3-register write to 0x5000).
unsafe fn fetch(dev: u32, mask: u64, _reg: u32, _src: u32, mut p: u32, limit: u32) -> Result<u32, (u32, u64)> {
    for (b, n) in runs(mask) {
        let words = 6 * n;
        if p.wrapping_add((words + 5) * 4) >= limit {
            return Err((p, from_bit(mask, b)));
        }
        unsafe {
            st32(p + 4, NOP);
            p += p & 7;
            st32(p + 4, (words - 1) << 16 | (FETCH_REGS + 6 * b));
            copy(dev + FETCH_SHADOW + 24 * b, p + 8, 4 * words);
        }
        p += 4 + 4 * words;
    }
    unsafe {
        for (i, v) in [0x0002_5000, 0, 0x0002_5000, 0].into_iter().enumerate() {
            st32(p + 4 + 4 * i as u32, v);
        }
    }
    Ok(p + 16)
}

static CHECKED: AtomicU64 = AtomicU64::new(0);
static MISMATCHED: AtomicU64 = AtomicU64::new(0);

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
fn fetch_trace(ctx: &PpcContext, dev: u32, mask: u64) {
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
        let w1 = unsafe { ld32(dev + FETCH_SHADOW + 24 * b + 4) };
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

/// Runs `flush` for a hooked helper (r3 device, r4 mask, r5 first register,
/// r6 shadow), falling back to D3D's `orig` where it must.
unsafe fn run(ctx: &mut PpcContext, orig: Orig, flush: Flush, name: &str) {
    let (dev, mask, reg, src) = (ctx.r[3] as u32, ctx.r[4], ctx.r[5] as u32, ctx.r[6] as u32);
    if name == "FetchConstants" {
        fetch_trace(ctx, dev, mask);
    }
    if mask == 0 || !on() {
        return unsafe { orig(ctx) };
    }
    let p0 = unsafe { ld32(dev + RING_PTR) };
    let limit = unsafe { ld32(dev + RING_LIMIT) };
    match unsafe { flush(dev, mask, reg, src, p0, limit) } {
        Ok(p) => {
            if check() {
                unsafe { compare(ctx, orig, name, mask, dev, p0, p) };
                return;
            }
            unsafe { st32(dev + RING_PTR, p) };
        }
        Err((p, rest)) => {
            unsafe { st32(dev + RING_PTR, p) };
            ctx.r[4] = rest;
            unsafe { orig(ctx) };
        }
    }
}

/// Check mode: what we wrote from `p0` to `p`, against what D3D writes there.
unsafe fn compare(ctx: &mut PpcContext, orig: Orig, name: &str, mask: u64, dev: u32, p0: u32, p: u32) {
    let ours: Vec<u32> = (p0 + 4..p + 4).step_by(4).map(|a| unsafe { ld32(a) }).collect();
    unsafe { st32(dev + RING_PTR, p0) };
    unsafe { orig(ctx) };
    let p2 = unsafe { ld32(dev + RING_PTR) };
    let theirs: Vec<u32> = (p0 + 4..p2 + 4).step_by(4).map(|a| unsafe { ld32(a) }).collect();
    let n = CHECKED.fetch_add(1, Ordering::Relaxed) + 1;
    if ours != theirs {
        let m = MISMATCHED.fetch_add(1, Ordering::Relaxed) + 1;
        if m <= 20 {
            let at = ours.iter().zip(&theirs).position(|(a, b)| a != b).unwrap_or(ours.len().min(theirs.len()));
            tracing::warn!(
                "[d3d] state check: {name} mask {mask:016X} wrote {} dwords, D3D {}; first difference at dword {at}: {:08X?} vs {:08X?}",
                ours.len(),
                theirs.len(),
                ours.get(at),
                theirs.get(at)
            );
        }
    }
    if n.is_power_of_two() && n >= 1024 {
        tracing::info!("[d3d] state check: {n} flushes compared, {} differ", MISMATCHED.load(Ordering::Relaxed));
    }
}

pub unsafe fn alu_constants(ctx: &mut PpcContext, orig: Orig) {
    unsafe { run(ctx, orig, alu, "AluConstants") }
}

pub unsafe fn render_state(ctx: &mut PpcContext, orig: Orig) {
    unsafe { run(ctx, orig, render_states, "RenderStates") }
}

pub unsafe fn fetch_constants(ctx: &mut PpcContext, orig: Orig) {
    unsafe { run(ctx, orig, fetch, "FetchConstants") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_are_msb_first() {
        assert_eq!(runs(0).count(), 0);
        assert_eq!(runs(1 << 63).collect::<Vec<_>>(), [(0, 1)]);
        assert_eq!(runs(u64::MAX).collect::<Vec<_>>(), [(0, 64)]);
        assert_eq!(runs(1).collect::<Vec<_>>(), [(63, 1)]);
        let m = 0b1110_0110u64 << 56 | 0b11;
        assert_eq!(runs(m).collect::<Vec<_>>(), [(0, 3), (5, 2), (62, 2)]);
        assert_eq!(from_bit(m, 5), 0b110u64 << 56 | 0b11);
        assert_eq!(from_bit(m, 0), m);
    }
}
