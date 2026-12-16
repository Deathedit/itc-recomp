//! How D3D's commands reach the command processor, and how it hears back:
//! fences, the segments a kick-off hands over, callbacks, waits and the swap
//! (docs/plans/d3d-mirror.md, step 3).

use super::direct::{self, dev, gpu_address};
use crate::memory::{ld8, ld32, st8, st32, st64};
use abi::PpcContext;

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

/// SetFence(device, where) -> end: at the end of each segment the GPU writes
/// how far it got in the ring and the segment's fence.
pub unsafe fn set_fence(ctx: &mut PpcContext) {
    let (d, p) = (ctx.r[3] as u32, ctx.r[4] as u32);
    unsafe {
        let (pointer, wraps) = (ld32(d + dev::RING_PTR), ld32(d + at::WRAPS));
        let (fence, done) = (ld32(d + dev::FENCE), ld32(d + dev::FENCE_DONE));
        let stores = [gpu_address(done + 4) | 2, wraps & 3 | pointer, gpu_address(done) | 2, fence];
        direct::small_record(|w| w.reg(direct::FENCE_PART, &stores));
        st32(d + at::FENCE_AT, pointer);
        st32(d + at::FENCE_WRAPS, wraps);
        if ld32(d + at::CAPTURE) == 0 && ld8(d + dev::FLAGS_1) & 2 != 0 {
            // The GPU takes no more commands: passed at once.
            st32(done, fence);
            st32(done + 4, stores[1]);
        }
        st32(d + dev::FENCE, fence.wrapping_add(2));
        ctx.r[3] = direct::advance(p) as u64;
    }
}

/// The commands that flush the GPU's caches for what the CPU wrote (device,
/// address*, dwords*): nothing to flush, so none.
pub unsafe fn cache_flush(ctx: &mut PpcContext) {
    unsafe {
        st64(ctx.r[3] as u32 + at::WRITTEN, 0xFFFF_FFFF);
        st32(ctx.r[5] as u32, 0);
    }
}

/// Hands segments to the GPU (device, [dwords, address]*, count): the
/// records so far instead. Nothing reads the segments themselves; what D3D
/// still writes there has no meaning for the renderer.
pub fn submit() {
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
pub unsafe fn callback(ctx: &mut PpcContext) {
    let [d, p, flags, function, argument] = std::array::from_fn(|i| ctx.r[3 + i] as u32);
    unsafe {
        direct::small_record(|w| callback_parts(w, d, flags, function, argument));
        ctx.r[3] = direct::advance(p) as u64;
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
pub unsafe fn synchronize(ctx: &mut PpcContext) {
    /// The callback (822A0688): argument interval << 16 | a percentage.
    const ARM: u32 = 0x822A_0688;
    let d = ctx.r[3] as u32;
    unsafe {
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

/// VdSwap: the front buffer (its texture fetch constant) and its size.
pub fn swap(fetch: [u32; 6], width: u32, height: u32) {
    let r = direct::swap_record(fetch, width, height);
    direct::small_record(|w| w.parts(&r[direct::HEADER..]));
}
