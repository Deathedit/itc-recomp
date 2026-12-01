//! A stand-in for `generated/guest-index` with the same API:
//! `ENTRY_POINT`, `FUNCTIONS`. Its "guest" is a few hand-written functions
//! that exercise the runtime the way recompiled code would (memory, an import
//! call through the function table, a thread start). Extend it freely for
//! runtime tests; keep the API identical to guest-index's.

#![allow(non_snake_case)]

use abi::{GuestFunction, PpcContext, call_indirect, mem};

/// The real game's entry point, so the loader's checks hold.
pub const ENTRY_POINT: u32 = 0x8229_6C80;

/// The entry point: stores 0x1234 at the word r3 points to (if non-zero),
/// then calls the function at r4 (if non-zero) the way `bctrl` would, and
/// returns 0.
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn sub_82296C80(ctx: &mut PpcContext) {
    let p = ctx.r[3] as u32;
    if p != 0 {
        unsafe { mem::st32(p, 0x1234) };
    }
    let f = ctx.r[4] as u32;
    if f != 0 {
        ctx.ctr = f as u64;
        ctx.lr = 0x8229_6C90;
        unsafe { call_indirect(ctx, f) };
    }
    ctx.r[3] = 0;
}

pub static FUNCTIONS: &[GuestFunction] = &[GuestFunction {
    addr: 0x8229_6C80,
    size: 0x20,
    func: sub_82296C80,
}];
