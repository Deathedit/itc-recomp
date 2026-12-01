//! Instruction helpers (fpu) for generated code. Owned by the recompiler stream:
//! add functions freely; never change PpcContext/V128 layout from here.
//!
//! Floats are f64 in the context; single-precision results round through
//! f32. The host rounding mode is never changed: conversions that honour
//! FPSCR[RN] do it in software.

#[allow(unused_imports)]
use crate::*;

/// Round to single precision.
#[inline(always)]
pub fn s(v: f64) -> f64 {
    v as f32 as f64
}

/// Round to an integral value by FPSCR[RN] (0 nearest-even, 1 zero, 2 +inf, 3 -inf).
#[inline(always)]
pub fn round_rn(v: f64, fpscr: u32) -> f64 {
    match fpscr & 3 {
        0 => v.round_ties_even(),
        1 => v.trunc(),
        2 => v.ceil(),
        _ => v.floor(),
    }
}

/// fctiw/fctiwz result bits: the saturated i32, sign-extended to 64 bits.
#[inline(always)]
fn to_i32_bits(r: f64) -> u64 {
    let i = if r.is_nan() {
        i32::MIN
    } else if r >= 2147483648.0 {
        i32::MAX
    } else if r < -2147483648.0 {
        i32::MIN
    } else {
        r as i32
    };
    i as i64 as u64
}

#[inline(always)]
pub fn fctiw(v: f64, fpscr: u32) -> f64 {
    f64::from_bits(to_i32_bits(round_rn(v, fpscr)))
}
#[inline(always)]
pub fn fctiwz(v: f64) -> f64 {
    f64::from_bits(to_i32_bits(v.trunc()))
}

#[inline(always)]
fn to_i64_bits(r: f64) -> u64 {
    let i = if r.is_nan() {
        i64::MIN
    } else if r >= 9223372036854775808.0 {
        i64::MAX
    } else if r < -9223372036854775808.0 {
        i64::MIN
    } else {
        r as i64
    };
    i as u64
}

#[inline(always)]
pub fn fctid(v: f64, fpscr: u32) -> f64 {
    f64::from_bits(to_i64_bits(round_rn(v, fpscr)))
}
#[inline(always)]
pub fn fctidz(v: f64) -> f64 {
    f64::from_bits(to_i64_bits(v.trunc()))
}
#[inline(always)]
pub fn fcfid(v: f64) -> f64 {
    v.to_bits() as i64 as f64
}

/// fsel: `a >= 0 ? c : b` (NaN selects b).
#[inline(always)]
pub fn fsel(a: f64, c: f64, b: f64) -> f64 {
    if a >= 0.0 { c } else { b }
}

#[inline(always)]
pub fn fabs(v: f64) -> f64 {
    f64::from_bits(v.to_bits() & !(1 << 63))
}
#[inline(always)]
pub fn fnabs(v: f64) -> f64 {
    f64::from_bits(v.to_bits() | (1 << 63))
}
#[inline(always)]
pub fn fneg(v: f64) -> f64 {
    f64::from_bits(v.to_bits() ^ (1 << 63))
}

/// fres: reciprocal estimate (computed exactly, in single precision).
#[inline(always)]
pub fn fres(v: f64) -> f64 {
    (1.0 / v) as f32 as f64
}
/// frsqrte: reciprocal square root estimate (computed exactly).
#[inline(always)]
pub fn frsqrte(v: f64) -> f64 {
    1.0 / v.sqrt()
}

/// mtfsf: replace the FPSCR nibbles selected by `fm` (0x80 = bits 0-3).
#[inline(always)]
pub fn mtfsf(fpscr: &mut u32, fm: u32, v: f64) {
    let bits = v.to_bits() as u32;
    let mut mask = 0u32;
    for i in 0..8 {
        if fm & (0x80 >> i) != 0 {
            mask |= 0xF000_0000 >> (4 * i);
        }
    }
    *fpscr = (*fpscr & !mask) | (bits & mask);
}

/// mtfsfi: FPSCR field `crf` <- imm.
#[inline(always)]
pub fn mtfsfi(fpscr: &mut u32, crf: u32, imm: u32) {
    let sh = 28 - 4 * crf;
    *fpscr = (*fpscr & !(0xF << sh)) | ((imm & 0xF) << sh);
}

/// mtfsb0/mtfsb1: FPSCR bit `b` (IBM numbering).
#[inline(always)]
pub fn mtfsb(fpscr: &mut u32, b: u32, v: bool) {
    let m = 0x8000_0000u32 >> b;
    if v { *fpscr |= m } else { *fpscr &= !m }
}

/// mcrfs: a CR field from an FPSCR field (exception bits aren't tracked).
#[inline(always)]
pub fn mcrfs(fpscr: u32, f: u32) -> CrField {
    let n = (fpscr >> (28 - 4 * f)) & 15;
    CrField { lt: (n >> 3) as u8 & 1, gt: (n >> 2) as u8 & 1, eq: (n >> 1) as u8 & 1, so: n as u8 & 1 }
}
