//! An experiment, off by default: D3DDevice_DrawIndexedVertices straight to
//! the renderer, without PM4 (docs/plans/d3d-mirror.md "Draws without PM4").
//!
//! The hook takes what the draw would flush (the changed registers of the
//! device's shadow) and the draw itself into a record in host memory
//! (`RECORDS`), and leaves a two-dword marker in D3D's ring, so the draw
//! keeps its place among the commands that still go through it. The command
//! processor applies the record and calls the renderer (`Cp::host_draw`).
//!
//! The shader flush stays D3D's (it patches vertex shaders and tracks what
//! the GPU uses), as do draws this doesn't cover (`Skip`).
//!
//! `ITC_D3D_NATIVE_DRAW`: `1` on; `check` draws through PM4 as usual and
//! compares, at each such draw, every register and the draw with what the
//! record gives; `count` only counts the draws (logged every 1024 frames).

use super::state::{Orig, alu_constants, runs};
use crate::memory::{host, ld32, ld64, st32, st64};
use abi::PpcContext;
use std::cell::UnsafeCell;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::{Acquire, Relaxed, Release}};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Off,
    On,
    Check,
    Count,
}

pub fn mode() -> Mode {
    static M: OnceLock<Mode> = OnceLock::new();
    *M.get_or_init(|| {
        let m = match std::env::var("ITC_D3D_NATIVE_DRAW").as_deref() {
            Ok("1") => Mode::On,
            Ok("check") => Mode::Check,
            Ok("count") => Mode::Count,
            _ => Mode::Off,
        };
        if m != Mode::Off {
            tracing::info!("[d3d] draws without PM4: {m:?}");
        }
        m
    })
}

/// The marker: a type-3 packet with an opcode the Xenos doesn't have, and
/// the record's position. Never predicated (the state must be applied).
pub const OPCODE: u32 = 0x7E;
const MARKER: u32 = 3 << 30 | OPCODE << 8;

/// Records, one after another, positions counting up and wrapping:
/// `[length, draw initiator, index base, index size, flags]`, then the runs
/// `[count << 16 | register, values...]`, all in host order.
const WORDS: usize = 1 << 20;
pub const HEADER: usize = 5;
/// The longest record: every register D3D keeps a shadow of.
const MAX_RECORD: usize = 0x900;

struct Records {
    words: Box<[UnsafeCell<u32>]>,
    write: AtomicU32,
    read: AtomicU32,
}
// One producer at a time (D3D's device belongs to one thread, and its ring
// carries the markers in the same order), one consumer (the CP thread).
unsafe impl Sync for Records {}

fn records() -> &'static Records {
    static R: OnceLock<Records> = OnceLock::new();
    R.get_or_init(|| Records {
        words: (0..WORDS).map(|_| UnsafeCell::new(0)).collect(),
        write: AtomicU32::new(0),
        read: AtomicU32::new(0),
    })
}

/// Where a record of up to `MAX_RECORD` at `pos` starts: records don't wrap.
fn fit(pos: u32) -> u32 {
    let at = pos as usize % WORDS;
    if at + MAX_RECORD > WORDS { pos.wrapping_add((WORDS - at) as u32) } else { pos }
}

/// The record at `pos`; `done` gives its space back.
pub fn record(pos: u32) -> &'static [u32] {
    let r = records();
    // Pairs with the producer's release: the marker was read from the ring,
    // this makes the words visible.
    r.write.load(Acquire);
    let p = r.words[pos as usize % WORDS].get();
    unsafe { std::slice::from_raw_parts(p, *p as usize) }
}

pub fn done(pos: u32, len: usize) {
    records().read.store(pos.wrapping_add(len as u32), Release);
}

/// Why a draw goes through PM4.
#[derive(Clone, Copy)]
enum Skip {
    /// The device is recording a command buffer (tiled passes).
    Recording,
    /// D3D adds predication or patches the draw (device flags).
    Flags,
    /// More indices than one packet takes.
    Split,
    /// The shader registers (0x2388 on: an idle and GPR allocation).
    Gpr,
    /// D3D's ring or the records are full.
    Full,
}
const SKIPS: [&str; 5] = ["recording", "flags", "split", "gpr allocation", "full"];

static DIRECT: AtomicU64 = AtomicU64::new(0);
static STATE_WORDS: AtomicU64 = AtomicU64::new(0);
static SKIPPED: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
/// BeginVertices, BeginIndexedVertices, DrawVertices.
static OTHER: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

pub fn other(kind: usize) {
    if mode() != Mode::Off {
        OTHER[kind].fetch_add(1, Relaxed);
    }
}

/// Every swap.
pub fn end_frame(frame: u64) {
    if mode() == Mode::Off || frame % 1024 != 0 {
        return;
    }
    let per = |a: &AtomicU64| a.swap(0, Relaxed) as f64 / 1024.0;
    let direct = per(&DIRECT);
    let skips: Vec<String> = SKIPS.iter().zip(&SKIPPED).map(|(n, a)| format!("{n} {:.1}", per(a))).collect();
    tracing::info!(
        "[d3d] draws per frame to {frame}: DrawIndexedVertices {direct:.1} direct ({:.0} registers), through PM4: {}; BeginVertices {:.1}, BeginIndexedVertices {:.1}, DrawVertices {:.1}",
        per(&STATE_WORDS),
        skips.join(", "),
        per(&OTHER[0]),
        per(&OTHER[1]),
        per(&OTHER[2]),
    );
}

/// Device fields (from 825BE708).
const RING_PTR: u32 = 0x28;
const RING_KICK: u32 = 0x30;
const INDICES: u32 = 0x2F94;
const FLAGS_A: u32 = 0x2A38;
const FLAGS_B: u32 = 0x2A3B;
/// The current segment's fence; 0 while recording.
const FENCE: u32 = 0x2A1C;
const FETCH_SHADOW: u32 = 0x400;

/// Bits of the third dirty mask that SetPending_Shaders handles.
const SHADER_BITS: u64 = 0xF << 49;

/// The top `n` bits of `m << shift`.
fn top(m: u64, shift: u32, n: u32) -> u64 {
    (m << shift) & !(u64::MAX >> n)
}

/// The guest address's GPU address, as D3D works it out.
fn gpu_address(a: u32) -> u32 {
    (((a >> 20) + 0x200) & 0x1000).wrapping_add(a & 0x1FFF_FFFF)
}

struct Writer {
    p: *mut u32,
    n: usize,
}
impl Writer {
    fn push(&mut self, v: u32) {
        unsafe { *self.p.add(self.n) = v };
        self.n += 1;
    }
    /// The runs of `mask`, `per` registers a bit, from `src`.
    fn runs(&mut self, mask: u64, reg: u32, src: u32, per: u32) {
        for (b, n) in runs(mask) {
            let words = n * per;
            self.push(words << 16 | (reg + b * per));
            let from = host(src + b * per * 4) as *const u32;
            for i in 0..words as usize {
                unsafe { *self.p.add(self.n + i) = u32::from_be(from.add(i).read_unaligned()) };
            }
            self.n += words as usize;
        }
    }
}

/// D3DDevice_DrawIndexedVertices(device, primitive, base vertex, start, count).
pub unsafe fn draw_indexed(ctx: &mut PpcContext, orig: Orig, orig_alu: Orig, shaders: Orig) {
    let mode = mode();
    if mode == Mode::Off {
        return unsafe { orig(ctx) };
    }
    match unsafe { covered(ctx) } {
        Err(s) => {
            SKIPPED[s as usize].fetch_add(1, Relaxed);
            unsafe { orig(ctx) };
        }
        Ok(()) => {
            DIRECT.fetch_add(1, Relaxed);
            if mode == Mode::Count {
                return unsafe { orig(ctx) };
            }
            unsafe { send(ctx, orig_alu, shaders, mode == Mode::Check) };
            if mode == Mode::Check {
                unsafe { orig(ctx) };
            }
        }
    }
}

unsafe fn covered(ctx: &PpcContext) -> Result<(), Skip> {
    let dev = ctx.r[3] as u32;
    let byte = |o: u32| unsafe { *(host(dev + o) as *const u8) };
    unsafe {
        if ld32(dev + FENCE) == 0 {
            return Err(Skip::Recording);
        }
        if byte(FLAGS_A) & 2 != 0 || (ld64(dev + 0x10) & 0x100 != 0 && byte(FLAGS_B) & 0x40 != 0) {
            return Err(Skip::Flags);
        }
        if ctx.r[7] as u32 > 0xFFFF {
            return Err(Skip::Split);
        }
        if ld64(dev + 0x20) & (0x3F << 49) != 0 {
            return Err(Skip::Gpr);
        }
        // D3D kicks off a segment past this: leave that to its own draw.
        if ld32(dev + RING_PTR) + 64 > ld32(dev + RING_KICK) {
            return Err(Skip::Full);
        }
        let r = records();
        if r.write.load(Relaxed).wrapping_sub(r.read.load(Acquire)) as usize + 2 * MAX_RECORD > WORDS {
            return Err(Skip::Full);
        }
    }
    Ok(())
}

/// Writes the draw's record and marker. `check`: leaves the dirty masks, so
/// D3D's own draw flushes and draws the same after the marker.
unsafe fn send(ctx: &mut PpcContext, orig_alu: Orig, shaders: Orig, check: bool) {
    unsafe {
        let args = [ctx.r[3], ctx.r[4], ctx.r[5], ctx.r[6], ctx.r[7]];
        let dev = args[0] as u32;
        let (prim, base_vertex, start, count) = (args[1] as u32, args[2] as u32, args[3] as u32, args[4] as u32);
        let mut consts = [ld64(dev), ld64(dev + 8)];
        let mut m2 = ld64(dev + 0x10);
        let lr = ctx.lr;
        if m2 & SHADER_BITS != 0 {
            // The shaders' own constants go over the game's: those first.
            for (i, m) in consts.iter_mut().enumerate() {
                if *m != 0 {
                    (ctx.r[3], ctx.r[4], ctx.r[5]) = (args[0], *m, 0x4000 + 0x400 * i as u64);
                    ctx.r[6] = (dev + 0x700 + 0x1000 * i as u32) as u64;
                    alu_constants(ctx, orig_alu);
                    st64(dev + 8 * i as u32, 0);
                    *m = 0;
                }
            }
            (ctx.r[3], ctx.r[4]) = (args[0], m2);
            shaders(ctx);
            m2 = ctx.r[3] & !SHADER_BITS;
            st64(dev + 0x10, m2);
            ctx.lr = lr;
        }
        let (m3, m4) = (ld64(dev + 0x18), ld64(dev + 0x20));

        let r = records();
        let pos = fit(r.write.load(Relaxed));
        let mut w = Writer { p: r.words[pos as usize % WORDS].get(), n: HEADER };
        w.runs(consts[0], 0x4000, dev + 0x700, 16);
        w.runs(consts[1], 0x4400, dev + 0x1700, 16);
        if m2 != 0 {
            w.runs(top(m2, 52, 12), 0x2200, dev + 0x28B4, 1);
            w.runs(top(m2, 20, 32), 0x4800, dev + FETCH_SHADOW, 6);
            w.runs(top(m2, 15, 5), 0x2180, dev + 0x28A0, 1);
        }
        if m3 != 0 {
            if m3 & 2 != 0 {
                if !check {
                    st64(dev + 0x2D40, 0xFFFF_FFFF_FF00_0000);
                }
                w.runs(0xFFFF_FFFF_FF00_0000, 0x4900, dev + 0x2700, 1);
            }
            w.runs(top(m3, 41, 21), 0x2100, dev + 0x284C, 1);
            w.runs(top(m3, 25, 16), 0x2000, dev + 0x2800, 1);
            w.runs(top(m3, 4, 21), 0x2280, dev + 0x28E4, 1);
        }
        if m4 != 0 {
            w.runs(top(m4, 26, 38), 0x2300, dev + 0x2938, 1);
            w.runs(top(m4, 18, 8), 0x2380, dev + 0x29D0, 1);
        }
        w.push(1 << 16 | crate::gpu::regs::VGT_INDX_OFFSET);
        w.push(base_vertex);

        let ib = ld32(dev + INDICES);
        let (flags, address) = (ld32(ib), ld32(ib + 0x18));
        let wide = flags >> 31 != 0;
        let endian = flags << 1 & 0xC000_0000;
        let len = w.n;
        STATE_WORDS.fetch_add((len - HEADER) as u64, Relaxed);
        w.n = 0;
        w.push(len as u32);
        w.push(count << 16 | (prim & 0x3F) | (wide as u32) << 11);
        w.push(gpu_address(address.wrapping_add(start << (1 + wide as u32))));
        w.push(count << wide as u32 | endian);
        w.push(check as u32);
        r.write.store(pos.wrapping_add(len as u32), Release);

        if !check {
            for o in [0, 8, 0x10, 0x18, 0x20] {
                st64(dev + o, 0);
            }
        }
        let p = ld32(dev + RING_PTR);
        st32(p + 4, MARKER);
        st32(p + 8, pos);
        st32(dev + RING_PTR, p + 8);
        for (i, a) in args.into_iter().enumerate() {
            ctx.r[3 + i] = a;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_and_addresses() {
        // The third mask: 12 registers at 0x2200 in its low bits.
        assert_eq!(top(0x800, 52, 12), 1 << 63);
        assert_eq!(top(0x1000, 52, 12), 0);
        // Fetch constant 0 is bit 43.
        assert_eq!(top(1 << 43, 20, 32), 1 << 63);
        assert_eq!(gpu_address(0xA012_3456), 0x0012_3456);
        // The E0000000 window starts 4 KiB in.
        assert_eq!(gpu_address(0xE012_3456), 0x0012_4456);
        assert_eq!(fit((WORDS - 1) as u32), WORDS as u32);
        assert_eq!(fit(WORDS as u32), WORDS as u32);
    }
}
