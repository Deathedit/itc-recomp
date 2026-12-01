//! Instruction helpers (cr) for generated code. Owned by the recompiler stream:
//! add functions freely; never change PpcContext/V128 layout from here.

#[allow(unused_imports)]
use crate::*;

/// Signed compare (cmp/cmpi, and record forms against 0).
#[inline(always)]
pub fn cmps(a: i64, b: i64, so: u8) -> CrField {
    CrField { lt: (a < b) as u8, gt: (a > b) as u8, eq: (a == b) as u8, so }
}

/// Unsigned compare (cmpl/cmpli).
#[inline(always)]
pub fn cmpu(a: u64, b: u64, so: u8) -> CrField {
    CrField { lt: (a < b) as u8, gt: (a > b) as u8, eq: (a == b) as u8, so }
}

/// CR0 of a record-form integer instruction: the low word compared with 0
/// (as Xenia does: titles run 32-bit code).
#[inline(always)]
pub fn rc0(v: u64, so: u8) -> CrField {
    cmps(v as i32 as i64, 0, so)
}

/// fcmpu/fcmpo: the fourth bit is "unordered".
#[inline(always)]
pub fn fcmp(a: f64, b: f64) -> CrField {
    CrField { lt: (a < b) as u8, gt: (a > b) as u8, eq: (a == b) as u8, so: (a.is_nan() || b.is_nan()) as u8 }
}

/// mfcr: CR0 in the top nibble.
#[inline(always)]
pub fn mfcr(ctx: &PpcContext) -> u64 {
    let mut v = 0u32;
    for f in ctx.cr.iter() {
        v = (v << 4) | ((f.lt as u32) << 3) | ((f.gt as u32) << 2) | ((f.eq as u32) << 1) | f.so as u32;
    }
    v as u64
}

/// mtcrf: fields whose bit is set in `mask` (0x80 = CR0) come from `v`.
#[inline(always)]
pub fn mtcrf(ctx: &mut PpcContext, mask: u32, v: u64) {
    let v = v as u32;
    for i in 0..8 {
        if mask & (0x80 >> i) != 0 {
            let n = (v >> (28 - 4 * i)) & 15;
            ctx.cr[i] = CrField { lt: (n >> 3) as u8 & 1, gt: (n >> 2) as u8 & 1, eq: (n >> 1) as u8 & 1, so: n as u8 & 1 };
        }
    }
}

/// CR1 of a record-form float instruction: FX, FEX, VX, OX from FPSCR.
#[inline(always)]
pub fn fpscr_cr1(fpscr: u32) -> CrField {
    CrField {
        lt: (fpscr >> 31) as u8 & 1,
        gt: (fpscr >> 30) as u8 & 1,
        eq: (fpscr >> 29) as u8 & 1,
        so: (fpscr >> 28) as u8 & 1,
    }
}

/// mcrxr: CR field <- XER[SO,OV,CA], which are cleared.
#[inline(always)]
pub fn mcrxr(ctx: &mut PpcContext, f: usize) {
    ctx.cr[f] = CrField { lt: ctx.xer.so, gt: ctx.xer.ov, eq: ctx.xer.ca, so: 0 };
    ctx.xer.so = 0;
    ctx.xer.ov = 0;
    ctx.xer.ca = 0;
}

/// Vector compare record form: CR6 = all true (lt), none true (eq).
#[inline(always)]
pub fn cr6(all: bool, none: bool) -> CrField {
    CrField { lt: all as u8, gt: 0, eq: none as u8, so: 0 }
}
