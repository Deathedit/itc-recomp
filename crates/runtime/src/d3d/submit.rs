//! How D3D's commands reach the command processor, and how it hears back:
//! fences, the cache flushes before them, the segments a kick-off hands over,
//! and the swap (docs/plans/d3d-mirror.md, step 3).

use super::direct::{self, Mode, dev, gpu_address};
use super::state::Orig;
use crate::memory::{ld8, ld32, st8, st32, st64};
use abi::PpcContext;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Device fields only used here.
mod at {
    /// Where SetFence was last: the ring pointer, and the wrap count then.
    pub const FENCE_AT: u32 = 0x32A8;
    pub const FENCE_WRAPS: u32 = 0x32AC;
    pub const WRAPS: u32 = 0x34D0;
    /// Memory the CPU wrote since the last flush: lowest and highest address.
    pub const WRITTEN: u32 = 0x2D28;
    /// A debugging tool that gets a copy of the commands.
    pub const CAPTURE: u32 = 0x4E0C;
    pub const SHARED: u32 = 0x2A14;
    pub const THRESHOLD: u32 = 0x2D4C;
    pub const INTERVAL: u32 = 0x33B8;
    /// Bit 31: swaps wait for the interval.
    pub const PRESENT: u32 = 0x34A4;
}

static FENCES: AtomicU64 = AtomicU64::new(0);
static DIFFERENT: AtomicU64 = AtomicU64::new(0);

/// SetFence(device, where) -> end: at the end of each segment the GPU writes
/// how far it got in the ring and the segment's fence.
pub unsafe fn set_fence(ctx: &mut PpcContext, orig: Orig) {
    let (d, p) = (ctx.r[3] as u32, ctx.r[4] as u32);
    unsafe {
        let mode = direct::mode();
        if !matches!(mode, Mode::On | Mode::Check) {
            return orig(ctx);
        }
        let (pointer, wraps) = (ld32(d + dev::RING_PTR), ld32(d + at::WRAPS));
        let (fence, done) = (ld32(d + dev::FENCE), ld32(d + dev::FENCE_DONE));
        let stores = [gpu_address(done + 4) | 2, wraps & 3 | pointer, gpu_address(done) | 2, fence];
        if mode == Mode::Check {
            orig(ctx);
            let theirs = [0x10, 0x14, 0x20, 0x24].map(|o| ld32(p + o));
            let n = FENCES.fetch_add(1, Relaxed) + 1;
            let after = [ld32(d + at::FENCE_AT), ld32(d + at::FENCE_WRAPS), ld32(d + dev::FENCE)];
            if (theirs != stores || after != [pointer, wraps, fence.wrapping_add(2)]) && DIFFERENT.fetch_add(1, Relaxed) < 20 {
                tracing::warn!("[d3d] a fence differs: {stores:08X?} vs {theirs:08X?}, device {after:08X?}");
            }
            if n.is_power_of_two() && n >= 1024 {
                tracing::info!("[d3d] fences checked: {n}, {} differ", DIFFERENT.load(Relaxed));
            }
            return;
        }
        let Some(pos) = direct::small_record(|w| w.reg(direct::FENCE_PART, &stores)) else {
            return orig(ctx);
        };
        st32(d + at::FENCE_AT, pointer);
        st32(d + at::FENCE_WRAPS, wraps);
        if ld32(d + at::CAPTURE) == 0 && ld8(d + dev::FLAGS_1) & 2 != 0 {
            // The GPU takes no more commands: passed at once.
            st32(done, fence);
            st32(done + 4, stores[1]);
        }
        st32(d + dev::FENCE, fence.wrapping_add(2));
        ctx.r[3] = direct::marker(p - 4, direct::OPCODE, pos) as u64 + 4;
    }
}

/// The commands that flush the GPU's caches for what the CPU wrote (device,
/// address*, dwords*): nothing to flush, so none.
pub unsafe fn cache_flush(ctx: &mut PpcContext, orig: Orig) {
    if direct::mode() != Mode::On {
        return unsafe { orig(ctx) };
    }
    unsafe {
        st64(ctx.r[3] as u32 + at::WRITTEN, 0xFFFF_FFFF);
        st32(ctx.r[5] as u32, 0);
    }
}

/// Hands segments to the GPU (device, [dwords, address]*, count): the
/// records so far instead. Nothing reads the segments themselves; what D3D
/// still writes there has no meaning for the renderer.
pub unsafe fn submit(ctx: &mut PpcContext, orig: Orig) {
    if direct::mode() != Mode::On {
        return unsafe { orig(ctx) };
    }
    direct::hand_over();
}

/// The memory the interrupt handler (8229DEA0) and the GPU share: processors
/// still to run the callback, the presentation interval's flag, the callback
/// and its argument.
unsafe fn shared(d: u32, o: u32) -> u32 {
    unsafe { gpu_address(ld32(d + at::SHARED) + o) | 2 }
}

/// A callback's commands (device, where, processors << 24, function,
/// argument) -> end: the GPU has the processors run it, and waits for them.
pub unsafe fn callback(ctx: &mut PpcContext, orig: Orig) {
    let [d, p, flags, function, argument] = std::array::from_fn(|i| ctx.r[3 + i] as u32);
    unsafe {
        if direct::mode() != Mode::On {
            return orig(ctx);
        }
        let pos = direct::small_record(|w| callback_parts(w, d, flags, function, argument)).expect("a callback inside a draw");
        ctx.r[3] = direct::marker(p, direct::OPCODE, pos) as u64;
    }
}

unsafe fn callback_parts(w: &mut direct::Writer, d: u32, flags: u32, function: u32, argument: u32) {
    let processors = match flags >> 24 & 0x3F {
        0 => 4,
        m => m,
    };
    unsafe {
        w.reg(direct::STORE_PART, &[shared(d, 0x10), function, shared(d, 0x14), argument, shared(d, 0), processors]);
        w.reg(direct::INTERRUPT_PART, &[processors]);
        w.reg(direct::WAIT_PART, &[shared(d, 0), 0]);
        w.reg(direct::STORE_PART, &[shared(d, 0x10), 0x0BAD_F00D]);
    }
}

/// D3DDevice_SynchronizeToPresentationInterval(device): the GPU waits for the
/// vertical blank that the interval asks for. A callback tells the interrupt
/// handler, which clears the flag then.
pub unsafe fn synchronize(ctx: &mut PpcContext, orig: Orig) {
    /// The callback (822A0688): argument interval << 16 | a percentage.
    const ARM: u32 = 0x822A_0688;
    let d = ctx.r[3] as u32;
    unsafe {
        if direct::mode() != Mode::On {
            return orig(ctx);
        }
        let interval = ld32(d + at::INTERVAL);
        if interval != 0x8000_0000 && ld32(d + at::PRESENT) >> 31 != 0 {
            let vblanks = match interval {
                0 | 1 => 1,
                2 => 2,
                _ => 3,
            };
            let argument = vblanks << 16 | ld32(d + at::THRESHOLD) >> 23 & 0x7F;
            direct::small_record(|w| {
                w.reg(direct::STORE_PART, &[shared(d, 4), 1]);
                callback_parts(w, d, 0, ARM, argument);
                w.reg(direct::WAIT_PART, &[shared(d, 4), 0]);
            });
        }
        st8(d + dev::FLAGS_1, ld8(d + dev::FLAGS_1) | 0x20);
    }
}

/// VdSwap's commands as a record: the front buffer (its texture fetch
/// constant) and its size. False: they go in as PM4.
pub fn swap(buffer: u32, fetch: [u32; 6], front: u32, width: u32, height: u32) -> bool {
    if direct::mode() != Mode::On {
        return false;
    }
    let Some(pos) = direct::small_record(|w| {
        w.reg(0x4800, &fetch);
        w.reg(direct::SWAP_PART, &[front, width, height]);
    }) else {
        return false;
    };
    unsafe { direct::marker(buffer - 4, direct::OPCODE, pos) };
    true
}
