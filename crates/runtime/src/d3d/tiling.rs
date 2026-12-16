//! Predicated tiling as one pass (D3D mirror step 7, docs/plans/d3d-mirror.md).
//!
//! The game tiles a pass when its targets don't fit in EDRAM (the hub's
//! 1280x720 4X scene: three bands of 256/256/208 rows). D3D records the
//! pass once and its worker replays it per band behind predication, each
//! band moved to the top of EDRAM by the window offset and then resolved.
//! With the mirror a surface is an image of at least the screen's height
//! (`SCREEN_ROWS`), so BeginTiling gets one tile, the union of the game's:
//! the pass is drawn once and EndTiling resolves it in one go. Everything
//! else stays D3D's (recording, replay, predication, the resolve).
//! `ITC_D3D_TILING=1` keeps the game's tiles.

use super::guest::word;
use super::direct::{self, Mode, dev};
use super::state::Orig;
use crate::memory::{ld8, ld32, st8, st32};
use abi::PpcContext;
use std::sync::OnceLock;

/// Whether tiled passes become one tile (with the mirror, unless `ITC_D3D_TILING=1`).
pub fn one_pass() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = super::mirror() && !std::env::var("ITC_D3D_TILING").is_ok_and(|v| v != "0");
        tracing::info!("[d3d] tiled passes {}", if on { "drawn as one tile" } else { "tiled as D3D does" });
        on
    })
}

/// The union of `count` rectangles (x0, y0, x1, y1; 16 bytes each) at `rects`.
fn union(rects: u32, count: u32) -> Option<[u32; 4]> {
    let mut u = [u32::MAX, u32::MAX, 0, 0];
    for i in 0..count {
        let r: [u32; 4] = std::array::from_fn(|k| word(rects + 16 * i + 4 * k as u32).unwrap_or(0));
        if r[0] >= r[2] || r[1] >= r[3] {
            return None;
        }
        u = [u[0].min(r[0]), u[1].min(r[1]), u[2].max(r[2]), u[3].max(r[3])];
    }
    (count > 0).then_some(u)
}

/// D3DDevice_BeginTiling(device, flags, count (r5), rects (r6), ...): one
/// tile instead of several, when their union fits the targets.
pub fn begin(ctx: &mut PpcContext) {
    let (count, rects) = (ctx.r[5] as u32, ctx.r[6] as u32);
    if count < 2 || !one_pass() {
        return;
    }
    let Some(u) = union(rects, count) else { return };
    if u[3] > super::SCREEN_ROWS {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!("[d3d] a tiled pass {u:?} is taller than {} rows: tiled as D3D does", super::SCREEN_ROWS));
        return;
    }
    static RECT: OnceLock<u32> = OnceLock::new();
    let buf = *RECT.get_or_init(|| crate::heap::physical().alloc(16, 16));
    for (k, v) in u.into_iter().enumerate() {
        unsafe { st32(buf + 4 * k as u32, v) };
    }
    ctx.r[5] = 1;
    ctx.r[6] = buf as u64;
}

/// Where the worker queue's list of segments continues and ends.
const LIST: u32 = 0x32E0;
const LIST_END: u32 = 0x32E4;
/// The tile a worker thread selects for a pass of one (SET_BIN_SELECT_LO).
const SELECT_LO: u32 = 0xC000_6200;
const ONE_TILE: u32 = 0x8000_0002;

/// StartWorkerQueue(device), from BeginTiling: from here D3D keeps the
/// segments of the pass, and a worker thread hands them to the GPU once per
/// tile at EndTiling. With one tile they go to the GPU as they are drawn.
pub unsafe fn start_queue(ctx: &mut PpcContext, orig: Orig) {
    let d = ctx.r[3] as u32;
    unsafe {
        if direct::mode() != Mode::On || ld32(d + dev::TILES) != 1 {
            return orig(ctx);
        }
        direct::kick_off(ctx, d);
        // D3D's switch for the extents it has the GPU measure of every draw,
        // which tell the worker the tiles to draw it in.
        st8(d + dev::FLAGS, (ld8(d + dev::FLAGS) | 8) & !2);
        // Begin- and EndTiling mark the list; nobody reads it.
        static MARKS: OnceLock<u32> = OnceLock::new();
        let marks = *MARKS.get_or_init(|| crate::heap::alloc(0x40));
        st32(d + LIST, marks);
        st32(d + LIST_END, marks + 0x40);
        let p = ld32(d + dev::RING_PTR);
        st32(p + 4, SELECT_LO);
        st32(p + 8, ONE_TILE);
        st32(d + dev::RING_PTR, p + 8);
    }
}

/// StopWorkerQueue(device, tiles, flags), from EndTiling, which has kicked
/// the last segment off. Returns whether D3D ran out of memory.
pub unsafe fn stop_queue(ctx: &mut PpcContext, orig: Orig) {
    let d = ctx.r[3] as u32;
    unsafe {
        if ld32(d + dev::QUEUE) != 0 {
            return orig(ctx);
        }
        st32(d + LIST, 0);
        st32(d + LIST_END, 0);
        ctx.r[3] = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn union_of_the_hub_bands() {
        crate::memory::init().unwrap();
        let r = crate::heap::physical().alloc(48, 16);
        for (i, v) in [0, 0, 1280, 256, 0, 256, 1280, 512, 0, 512, 1280, 720].into_iter().enumerate() {
            unsafe { st32(r + 4 * i as u32, v) };
        }
        assert_eq!(union(r, 3), Some([0, 0, 1280, 720]));
        assert_eq!(union(r, 0), None);
        unsafe { st32(r + 8, 0) };
        assert_eq!(union(r, 3), None, "an empty tile");
    }
}
