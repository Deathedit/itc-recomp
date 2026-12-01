//! Instruction helpers (int) for generated code. Owned by the recompiler stream:
//! add functions freely; never change PpcContext/V128 layout from here.

#[allow(unused_imports)]
use crate::*;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

/// `a + b + c` (64-bit) and the carry out of the low word (XER[CA] is
/// computed on 32 bits, as Xenia does).
#[inline(always)]
pub fn addc32(a: u64, b: u64, c: u8) -> (u64, u8) {
    let s = a.wrapping_add(b).wrapping_add(c as u64);
    let c32 = ((a as u32 as u64) + (b as u32 as u64) + c as u64) >> 32;
    (s, c32 as u8)
}

/// Signed 32-bit overflow of `a + b + c` (XER[OV] for the `o` forms).
#[inline(always)]
pub fn addo32(a: u64, b: u64, c: u8) -> u8 {
    let s = (a as i32 as i64) + (b as i32 as i64) + c as i64;
    (s != s as i32 as i64) as u8
}

/// The rlwinm family's rotate: the low word, doubled into both halves, rotated.
#[inline(always)]
pub fn rotl32x(v: u64, n: u32) -> u64 {
    let x = v as u32 as u64;
    (x | (x << 32)).rotate_left(n)
}

/// The 64-bit mask of bits mb..=me (IBM numbering, bit 0 = MSB; wraps if mb > me).
#[inline(always)]
pub const fn mask64(mb: u32, me: u32) -> u64 {
    let a = u64::MAX >> mb;
    let b = u64::MAX << (63 - me);
    if mb <= me { a & b } else { a | b }
}

#[inline(always)]
pub fn slw(v: u64, n: u64) -> u64 {
    let n = n & 63;
    if n > 31 { 0 } else { ((v as u32) << n) as u64 }
}

#[inline(always)]
pub fn srw(v: u64, n: u64) -> u64 {
    let n = n & 63;
    if n > 31 { 0 } else { ((v as u32) >> n) as u64 }
}

#[inline(always)]
pub fn sld(v: u64, n: u64) -> u64 {
    let n = n & 127;
    if n > 63 { 0 } else { v << n }
}

#[inline(always)]
pub fn srd(v: u64, n: u64) -> u64 {
    let n = n & 127;
    if n > 63 { 0 } else { v >> n }
}

/// sraw/srawi: (result sign-extended, CA).
#[inline(always)]
pub fn sraw(v: u64, n: u64) -> (u64, u8) {
    let n = (n & 63) as u32;
    let x = v as i32;
    if n > 31 {
        let r = (x >> 31) as i64 as u64;
        (r, (x < 0) as u8)
    } else {
        let r = (x >> n) as i64 as u64;
        let lost = n != 0 && (x as u32) << (32 - n) != 0;
        (r, (x < 0 && lost) as u8)
    }
}

/// srad/sradi: (result, CA).
#[inline(always)]
pub fn srad(v: u64, n: u64) -> (u64, u8) {
    let n = (n & 127) as u32;
    let x = v as i64;
    if n > 63 {
        ((x >> 63) as u64, (x < 0) as u8)
    } else {
        let r = (x >> n) as u64;
        let lost = n != 0 && (x as u64) << (64 - n) != 0;
        (r, (x < 0 && lost) as u8)
    }
}

/// divw: undefined results (x/0, MIN/-1) give 0.
#[inline(always)]
pub fn divw(a: u64, b: u64) -> u64 {
    let (a, b) = (a as i32, b as i32);
    if b == 0 || (a == i32::MIN && b == -1) { 0 } else { (a / b) as u32 as u64 }
}
#[inline(always)]
pub fn divwu(a: u64, b: u64) -> u64 {
    let (a, b) = (a as u32, b as u32);
    if b == 0 { 0 } else { (a / b) as u64 }
}
#[inline(always)]
pub fn divd(a: u64, b: u64) -> u64 {
    let (a, b) = (a as i64, b as i64);
    if b == 0 || (a == i64::MIN && b == -1) { 0 } else { (a / b) as u64 }
}
#[inline(always)]
pub fn divdu(a: u64, b: u64) -> u64 {
    if b == 0 { 0 } else { a / b }
}
/// Overflow of divw (XER[OV] for divwo).
#[inline(always)]
pub fn divwo(a: u64, b: u64) -> u8 {
    let (a, b) = (a as i32, b as i32);
    (b == 0 || (a == i32::MIN && b == -1)) as u8
}
#[inline(always)]
pub fn mulhw(a: u64, b: u64) -> u64 {
    (((a as i32 as i64) * (b as i32 as i64)) >> 32) as u64
}
#[inline(always)]
pub fn mulhwu(a: u64, b: u64) -> u64 {
    ((a as u32 as u64) * (b as u32 as u64)) >> 32
}
#[inline(always)]
pub fn mulhd(a: u64, b: u64) -> u64 {
    (((a as i64 as i128) * (b as i64 as i128)) >> 64) as u64
}
#[inline(always)]
pub fn mulhdu(a: u64, b: u64) -> u64 {
    (((a as u128) * (b as u128)) >> 64) as u64
}
/// mullw overflow (the 32x32 product doesn't fit 32 bits).
#[inline(always)]
pub fn mullwo(a: u64, b: u64) -> u8 {
    let p = (a as i32 as i64) * (b as i32 as i64);
    (p != p as i32 as i64) as u8
}

/// tw/twi/td/tdi condition: TO bits lt, gt, eq, ltu, gtu.
#[inline(always)]
pub fn trap_cond(to: u32, a: i64, b: i64) -> bool {
    (to & 16 != 0 && a < b)
        || (to & 8 != 0 && a > b)
        || (to & 4 != 0 && a == b)
        || (to & 2 != 0 && (a as u64) < (b as u64))
        || (to & 1 != 0 && (a as u64) > (b as u64))
}

/// A guest trap (`tw`, `twi`, `__debugbreak`), or `sc`.
#[cold]
#[inline(never)]
pub fn trap(ctx: &mut PpcContext, addr: u32) {
    panic!("guest trap at {addr:#010x} (lr {:#010x}, r3 {:#x})", ctx.lr as u32, ctx.r[3]);
}

/// An instruction that couldn't be decoded inside a function.
#[cold]
#[inline(never)]
pub fn invalid(_ctx: &mut PpcContext, addr: u32, word: u32) {
    panic!("invalid guest instruction {word:#010x} at {addr:#010x}");
}

/// A branch the recompiler couldn't resolve (reported in generated/report.txt).
#[cold]
#[inline(never)]
pub fn unresolved(_ctx: &mut PpcContext, addr: u32, target: u32) {
    panic!("unresolved guest branch at {addr:#010x} to {target:#010x}");
}

#[inline(always)]
fn atomic32(ea: u32) -> &'static AtomicU32 {
    unsafe { &*(mem::host(ea & !3) as *const AtomicU32) }
}
#[inline(always)]
fn atomic64(ea: u32) -> &'static AtomicU64 {
    unsafe { &*(mem::host(ea & !7) as *const AtomicU64) }
}

/// lwarx: load and reserve.
#[inline(always)]
pub unsafe fn lwarx(ctx: &mut PpcContext, ea: u32) -> u64 {
    let raw = atomic32(ea).load(Ordering::Acquire);
    ctx.reserve_addr = ea;
    ctx.reserve_val = raw as u64;
    u32::from_be(raw) as u64
}

/// stwcx.: store if the word still holds the reserved value; CR0.eq = success.
#[inline(always)]
pub unsafe fn stwcx(ctx: &mut PpcContext, ea: u32, v: u64) {
    let ok = ctx.reserve_addr == ea
        && atomic32(ea)
            .compare_exchange(ctx.reserve_val as u32, (v as u32).to_be(), Ordering::SeqCst, Ordering::Relaxed)
            .is_ok();
    ctx.reserve_addr = 0;
    ctx.cr[0] = CrField { lt: 0, gt: 0, eq: ok as u8, so: ctx.xer.so };
}

#[inline(always)]
pub unsafe fn ldarx(ctx: &mut PpcContext, ea: u32) -> u64 {
    let raw = atomic64(ea).load(Ordering::Acquire);
    ctx.reserve_addr = ea;
    ctx.reserve_val = raw;
    u64::from_be(raw)
}

#[inline(always)]
pub unsafe fn stdcx(ctx: &mut PpcContext, ea: u32, v: u64) {
    let ok = ctx.reserve_addr == ea
        && atomic64(ea).compare_exchange(ctx.reserve_val, v.to_be(), Ordering::SeqCst, Ordering::Relaxed).is_ok();
    ctx.reserve_addr = 0;
    ctx.cr[0] = CrField { lt: 0, gt: 0, eq: ok as u8, so: ctx.xer.so };
}

/// sync / lwsync.
#[inline(always)]
pub fn sync() {
    core::sync::atomic::fence(Ordering::SeqCst);
}
/// eieio.
#[inline(always)]
pub fn eieio() {
    core::sync::atomic::compiler_fence(Ordering::SeqCst);
}

/// dcbz: zero the 32-byte block.
#[inline(always)]
pub unsafe fn dcbz(ea: u32) {
    unsafe { core::ptr::write_bytes(mem::host(ea & !31), 0, 32) }
}
/// dcbz128 (`dcbzl`): zero the 128-byte block.
#[inline(always)]
pub unsafe fn dcbz128(ea: u32) {
    unsafe { core::ptr::write_bytes(mem::host(ea & !127), 0, 128) }
}

/// mfxer.
#[inline(always)]
pub fn xer_get(ctx: &PpcContext) -> u64 {
    ((ctx.xer.so as u64) << 31) | ((ctx.xer.ov as u64) << 30) | ((ctx.xer.ca as u64) << 29)
}
/// mtxer.
#[inline(always)]
pub fn xer_set(ctx: &mut PpcContext, v: u64) {
    ctx.xer.so = (v >> 31) as u8 & 1;
    ctx.xer.ov = (v >> 30) as u8 & 1;
    ctx.xer.ca = (v >> 29) as u8 & 1;
}

/// mtmsrd: L=1 changes only EE and RI.
#[inline(always)]
pub fn mtmsrd(ctx: &mut PpcContext, v: u64, l: bool) {
    ctx.msr = if l { (ctx.msr & !0x8002) | (v & 0x8002) } else { v };
}

/// The guest timebase: a host monotonic clock at 49.875 MHz.
pub fn mftb() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let ns = START.get_or_init(std::time::Instant::now).elapsed().as_nanos();
    (ns * 399 / 8000) as u64
}

/// lswi/lswx: load `n` bytes into consecutive registers from `rd`, wrapping at r31.
pub unsafe fn lsw(ctx: &mut PpcContext, mut rd: usize, ea: u32, n: u32) {
    let mut k = 0;
    while k < n {
        let mut v = 0u32;
        for j in 0..4 {
            let b = if k + j < n { unsafe { mem::ld8(ea.wrapping_add(k + j)) } } else { 0 };
            v |= (b as u32) << (24 - 8 * j);
        }
        ctx.r[rd] = v as u64;
        rd = (rd + 1) % 32;
        k += 4;
    }
}
/// stswi/stswx.
pub unsafe fn stsw(ctx: &mut PpcContext, mut rs: usize, ea: u32, n: u32) {
    let mut k = 0;
    while k < n {
        let v = ctx.r[rs] as u32;
        for j in 0..4 {
            if k + j < n {
                unsafe { mem::st8(ea.wrapping_add(k + j), (v >> (24 - 8 * j)) as u8) };
            }
        }
        rs = (rs + 1) % 32;
        k += 4;
    }
}
