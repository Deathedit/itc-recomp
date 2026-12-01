//! Instruction helpers (vmx) for generated code. Owned by the recompiler stream:
//! add functions freely; never change PpcContext/V128 layout from here.
//!
//! Lane convention (abi.md): a `V128` is byte-reversed relative to guest
//! memory, so host lane `i` of N is guest element `N-1-i`. Lane-wise
//! operations work on host lanes directly; operations that move data across
//! lanes are written in guest element order through `g32`/`g16`/`g8` (guest
//! order arrays) and the matching `from_g*`, which compile to shuffles.

#[allow(unused_imports)]
use crate::*;

// ---------------------------------------------------------------- lanes

#[inline(always)]
pub fn g32(v: V128) -> [u32; 4] {
    let h = v.u32x4();
    [h[3], h[2], h[1], h[0]]
}
#[inline(always)]
pub fn from_g32(g: [u32; 4]) -> V128 {
    V128::from_u32x4([g[3], g[2], g[1], g[0]])
}
#[inline(always)]
pub fn gf32(v: V128) -> [f32; 4] {
    let h = v.f32x4();
    [h[3], h[2], h[1], h[0]]
}
#[inline(always)]
pub fn from_gf32(g: [f32; 4]) -> V128 {
    V128::from_f32x4([g[3], g[2], g[1], g[0]])
}
#[inline(always)]
pub fn g16(v: V128) -> [u16; 8] {
    let mut h = v.u16x8();
    h.reverse();
    h
}
#[inline(always)]
pub fn from_g16(mut g: [u16; 8]) -> V128 {
    g.reverse();
    V128::from_u16x8(g)
}
#[inline(always)]
pub fn g8(v: V128) -> [u8; 16] {
    let mut b = v.0;
    b.reverse();
    b
}
#[inline(always)]
pub fn from_g8(mut g: [u8; 16]) -> V128 {
    g.reverse();
    V128(g)
}

#[inline(always)]
fn f4(v: V128) -> [f32; 4] {
    v.f32x4()
}
#[inline(always)]
fn i4(v: V128) -> [i32; 4] {
    unsafe { core::mem::transmute(v.0) }
}
#[inline(always)]
fn from_i4(v: [i32; 4]) -> V128 {
    V128(unsafe { core::mem::transmute::<[i32; 4], [u8; 16]>(v) })
}
#[inline(always)]
fn i8x(v: V128) -> [i16; 8] {
    unsafe { core::mem::transmute(v.0) }
}
#[inline(always)]
fn from_i8x(v: [i16; 8]) -> V128 {
    V128(unsafe { core::mem::transmute::<[i16; 8], [u8; 16]>(v) })
}

macro_rules! map2 {
    ($name:ident, $get:ident, $from:path, |$x:ident, $y:ident| $e:expr) => {
        #[inline(always)]
        pub fn $name(a: V128, b: V128) -> V128 {
            let (a, b) = ($get(a), $get(b));
            let mut r = a;
            for i in 0..r.len() {
                let ($x, $y) = (a[i], b[i]);
                r[i] = $e;
            }
            $from(r)
        }
    };
}

#[inline(always)]
fn u4(v: V128) -> [u32; 4] {
    v.u32x4()
}
#[inline(always)]
fn u8x(v: V128) -> [u16; 8] {
    v.u16x8()
}
#[inline(always)]
fn b16(v: V128) -> [u8; 16] {
    v.0
}
#[inline(always)]
fn sb16(v: V128) -> [i8; 16] {
    unsafe { core::mem::transmute(v.0) }
}
#[inline(always)]
fn from_sb16(v: [i8; 16]) -> V128 {
    V128(unsafe { core::mem::transmute::<[i8; 16], [u8; 16]>(v) })
}
#[inline(always)]
fn from_b16(v: [u8; 16]) -> V128 {
    V128(v)
}

// ---------------------------------------------------------------- loads / stores

/// lvlx: the bytes from `ea` to the end of its 16-byte block, left-justified.
#[inline(always)]
pub unsafe fn lvlx(ea: u32) -> V128 {
    let a = g8(unsafe { mem::ldv(ea) });
    let sh = (ea & 15) as usize;
    let mut r = [0u8; 16];
    for i in 0..16 - sh {
        r[i] = a[i + sh];
    }
    from_g8(r)
}

/// lvrx: the bytes of `ea`'s block before `ea`, right-justified.
#[inline(always)]
pub unsafe fn lvrx(ea: u32) -> V128 {
    let sh = (ea & 15) as usize;
    if sh == 0 {
        return V128::ZERO;
    }
    let a = g8(unsafe { mem::ldv(ea) });
    let mut r = [0u8; 16];
    for j in 0..sh {
        r[16 - sh + j] = a[j];
    }
    from_g8(r)
}

/// stvlx: store the first 16 - (ea & 15) bytes at `ea`.
#[inline(always)]
pub unsafe fn stvlx(ea: u32, v: V128) {
    let g = g8(v);
    let sh = (ea & 15) as usize;
    for i in 0..16 - sh {
        unsafe { mem::st8(ea.wrapping_add(i as u32), g[i]) };
    }
}

/// stvrx: store the last (ea & 15) bytes before `ea` in its block.
#[inline(always)]
pub unsafe fn stvrx(ea: u32, v: V128) {
    let g = g8(v);
    let sh = (ea & 15) as usize;
    let base = ea & !15;
    for j in 0..sh {
        unsafe { mem::st8(base + j as u32, g[16 - sh + j]) };
    }
}

/// stvewx: the word element addressed by `ea`.
#[inline(always)]
pub unsafe fn stvewx(ea: u32, v: V128) {
    let e = g32(v)[((ea >> 2) & 3) as usize];
    unsafe { mem::st32(ea & !3, e) };
}
#[inline(always)]
pub unsafe fn stvehx(ea: u32, v: V128) {
    let e = g16(v)[((ea >> 1) & 7) as usize];
    unsafe { mem::st16(ea & !1, e) };
}
#[inline(always)]
pub unsafe fn stvebx(ea: u32, v: V128) {
    let e = g8(v)[(ea & 15) as usize];
    unsafe { mem::st8(ea, e) };
}

/// lvsl: guest bytes sh, sh+1, ..., sh+15.
#[inline(always)]
pub fn lvsl(ea: u32) -> V128 {
    let sh = (ea & 15) as u8;
    let mut r = [0u8; 16];
    for i in 0..16 {
        r[i] = sh + i as u8;
    }
    from_g8(r)
}
/// lvsr: guest bytes 16-sh, ..., 31-sh.
#[inline(always)]
pub fn lvsr(ea: u32) -> V128 {
    let sh = (ea & 15) as u8;
    let mut r = [0u8; 16];
    for i in 0..16 {
        r[i] = 16 - sh + i as u8;
    }
    from_g8(r)
}

// ---------------------------------------------------------------- logical

map2!(vand, u4, V128::from_u32x4, |x, y| x & y);
map2!(vandc, u4, V128::from_u32x4, |x, y| x & !y);
map2!(vor, u4, V128::from_u32x4, |x, y| x | y);
map2!(vxor, u4, V128::from_u32x4, |x, y| x ^ y);
map2!(vnor, u4, V128::from_u32x4, |x, y| !(x | y));

/// vsel: bits of `b` where `c` is set, else `a`.
#[inline(always)]
pub fn vsel(a: V128, b: V128, c: V128) -> V128 {
    V128::from_u128((a.u128() & !c.u128()) | (b.u128() & c.u128()))
}

// ---------------------------------------------------------------- float

#[inline(always)]
fn fmax(a: f32, b: f32) -> f32 {
    if a > b { a } else { b }
}
#[inline(always)]
fn fmin(a: f32, b: f32) -> f32 {
    if a < b { a } else { b }
}

map2!(vaddfp, f4, V128::from_f32x4, |x, y| x + y);
map2!(vsubfp, f4, V128::from_f32x4, |x, y| x - y);
map2!(vmulfp, f4, V128::from_f32x4, |x, y| x * y);
map2!(vmaxfp, f4, V128::from_f32x4, |x, y| fmax(x, y));
map2!(vminfp, f4, V128::from_f32x4, |x, y| fmin(x, y));

/// `a * c + b` (fused).
#[inline(always)]
pub fn vmaddfp(a: V128, c: V128, b: V128) -> V128 {
    let (a, b, c) = (f4(a), f4(b), f4(c));
    let mut r = [0f32; 4];
    for i in 0..4 {
        r[i] = a[i].mul_add(c[i], b[i]);
    }
    V128::from_f32x4(r)
}
/// `-(a * c - b)` (fused).
#[inline(always)]
pub fn vnmsubfp(a: V128, c: V128, b: V128) -> V128 {
    let (a, b, c) = (f4(a), f4(b), f4(c));
    let mut r = [0f32; 4];
    for i in 0..4 {
        r[i] = -(a[i].mul_add(c[i], -b[i]));
    }
    V128::from_f32x4(r)
}

macro_rules! map1f {
    ($name:ident, |$x:ident| $e:expr) => {
        #[inline(always)]
        pub fn $name(b: V128) -> V128 {
            let mut r = f4(b);
            for v in r.iter_mut() {
                let $x = *v;
                *v = $e;
            }
            V128::from_f32x4(r)
        }
    };
}
map1f!(vrefp, |x| 1.0 / x);
map1f!(vrsqrtefp, |x| 1.0 / x.sqrt());
map1f!(vexptefp, |x| x.exp2());
map1f!(vlogefp, |x| x.log2());
map1f!(vrfin, |x| x.round_ties_even());
map1f!(vrfiz, |x| x.trunc());
map1f!(vrfip, |x| x.ceil());
map1f!(vrfim, |x| x.floor());

/// vcfsx: signed words to floats, divided by 2^s.
#[inline(always)]
pub fn vcfsx(b: V128, s: u32) -> V128 {
    let b = i4(b);
    let k = 1.0 / (1u64 << s) as f32;
    V128::from_f32x4([b[0] as f32 * k, b[1] as f32 * k, b[2] as f32 * k, b[3] as f32 * k])
}
#[inline(always)]
pub fn vcfux(b: V128, s: u32) -> V128 {
    let b = u4(b);
    let k = 1.0 / (1u64 << s) as f32;
    V128::from_f32x4([b[0] as f32 * k, b[1] as f32 * k, b[2] as f32 * k, b[3] as f32 * k])
}
/// vctsxs: floats times 2^s to saturated signed words (NaN -> 0).
#[inline(always)]
pub fn vctsxs(b: V128, s: u32) -> V128 {
    let b = f4(b);
    let k = (1u64 << s) as f32;
    let mut r = [0i32; 4];
    for i in 0..4 {
        // `as` saturates and maps NaN to 0.
        r[i] = (b[i] * k) as i32;
    }
    from_i4(r)
}
#[inline(always)]
pub fn vctuxs(b: V128, s: u32) -> V128 {
    let b = f4(b);
    let k = (1u64 << s) as f32;
    let mut r = [0u32; 4];
    for i in 0..4 {
        r[i] = (b[i] * k) as u32;
    }
    V128::from_u32x4(r)
}

// ---------------------------------------------------------------- compares

macro_rules! cmp {
    ($name:ident, $get:ident, $t:ty, $from:path, |$x:ident, $y:ident| $e:expr) => {
        #[inline(always)]
        pub fn $name(a: V128, b: V128) -> V128 {
            let (a, b) = ($get(a), $get(b));
            let mut r = [0 as $t; core::mem::size_of::<V128>() / core::mem::size_of::<$t>()];
            for i in 0..r.len() {
                let ($x, $y) = (a[i], b[i]);
                r[i] = if $e { !0 } else { 0 };
            }
            $from(r)
        }
    };
}
cmp!(vcmpeqfp, f4, u32, V128::from_u32x4, |x, y| x == y);
cmp!(vcmpgefp, f4, u32, V128::from_u32x4, |x, y| x >= y);
cmp!(vcmpgtfp, f4, u32, V128::from_u32x4, |x, y| x > y);
cmp!(vcmpequw, u4, u32, V128::from_u32x4, |x, y| x == y);
cmp!(vcmpgtuw, u4, u32, V128::from_u32x4, |x, y| x > y);
cmp!(vcmpgtsw, i4, u32, V128::from_u32x4, |x, y| x > y);
cmp!(vcmpequh, u8x, u16, V128::from_u16x8, |x, y| x == y);
cmp!(vcmpgtuh, u8x, u16, V128::from_u16x8, |x, y| x > y);
cmp!(vcmpgtsh, i8x, u16, V128::from_u16x8, |x, y| x > y);
cmp!(vcmpequb, b16, u8, from_b16, |x, y| x == y);
cmp!(vcmpgtub, b16, u8, from_b16, |x, y| x > y);
cmp!(vcmpgtsb, sb16, u8, from_b16, |x, y| x > y);

/// vcmpbfp (Xenia): bit 31 if a > b, bit 30 if !(a >= -b).
#[inline(always)]
pub fn vcmpbfp(a: V128, b: V128) -> V128 {
    let (a, b) = (f4(a), f4(b));
    let mut r = [0u32; 4];
    for i in 0..4 {
        r[i] = ((a[i] > b[i]) as u32) << 31 | ((!(a[i] >= -b[i])) as u32) << 30;
    }
    V128::from_u32x4(r)
}

/// CR6 of a record-form vector compare: lt = every element true, eq = none.
#[inline(always)]
pub fn vcr6(r: V128) -> CrField {
    let v = r.u128();
    CrField { lt: (v == u128::MAX) as u8, gt: 0, eq: (v == 0) as u8, so: 0 }
}
/// CR6 of vcmpbfp.: eq = every element within bounds.
#[inline(always)]
pub fn vcr6b(r: V128) -> CrField {
    CrField { lt: 0, gt: 0, eq: (r.u128() == 0) as u8, so: 0 }
}

// ---------------------------------------------------------------- integer lane-wise

map2!(vaddubm, b16, from_b16, |x, y| x.wrapping_add(y));
map2!(vadduhm, u8x, V128::from_u16x8, |x, y| x.wrapping_add(y));
map2!(vadduwm, u4, V128::from_u32x4, |x, y| x.wrapping_add(y));
map2!(vsububm, b16, from_b16, |x, y| x.wrapping_sub(y));
map2!(vsubuhm, u8x, V128::from_u16x8, |x, y| x.wrapping_sub(y));
map2!(vsubuwm, u4, V128::from_u32x4, |x, y| x.wrapping_sub(y));
map2!(vaddcuw, u4, V128::from_u32x4, |x, y| x.overflowing_add(y).1 as u32);
map2!(vsubcuw, u4, V128::from_u32x4, |x, y| (x >= y) as u32);
map2!(vaddubs, b16, from_b16, |x, y| x.saturating_add(y));
map2!(vadduhs, u8x, V128::from_u16x8, |x, y| x.saturating_add(y));
map2!(vadduws, u4, V128::from_u32x4, |x, y| x.saturating_add(y));
map2!(vaddsbs, sb16, from_sb16, |x, y| x.saturating_add(y));
map2!(vaddshs, i8x, from_i8x, |x, y| x.saturating_add(y));
map2!(vaddsws, i4, from_i4, |x, y| x.saturating_add(y));
map2!(vsububs, b16, from_b16, |x, y| x.saturating_sub(y));
map2!(vsubuhs, u8x, V128::from_u16x8, |x, y| x.saturating_sub(y));
map2!(vsubuws, u4, V128::from_u32x4, |x, y| x.saturating_sub(y));
map2!(vsubsbs, sb16, from_sb16, |x, y| x.saturating_sub(y));
map2!(vsubshs, i8x, from_i8x, |x, y| x.saturating_sub(y));
map2!(vsubsws, i4, from_i4, |x, y| x.saturating_sub(y));
map2!(vmaxub, b16, from_b16, |x, y| x.max(y));
map2!(vmaxuh, u8x, V128::from_u16x8, |x, y| x.max(y));
map2!(vmaxuw, u4, V128::from_u32x4, |x, y| x.max(y));
map2!(vmaxsb, sb16, from_sb16, |x, y| x.max(y));
map2!(vmaxsh, i8x, from_i8x, |x, y| x.max(y));
map2!(vmaxsw, i4, from_i4, |x, y| x.max(y));
map2!(vminub, b16, from_b16, |x, y| x.min(y));
map2!(vminuh, u8x, V128::from_u16x8, |x, y| x.min(y));
map2!(vminuw, u4, V128::from_u32x4, |x, y| x.min(y));
map2!(vminsb, sb16, from_sb16, |x, y| x.min(y));
map2!(vminsh, i8x, from_i8x, |x, y| x.min(y));
map2!(vminsw, i4, from_i4, |x, y| x.min(y));
map2!(vavgub, b16, from_b16, |x, y| ((x as u16 + y as u16 + 1) >> 1) as u8);
map2!(vavguh, u8x, V128::from_u16x8, |x, y| ((x as u32 + y as u32 + 1) >> 1) as u16);
map2!(vavguw, u4, V128::from_u32x4, |x, y| ((x as u64 + y as u64 + 1) >> 1) as u32);
map2!(vavgsb, sb16, from_sb16, |x, y| ((x as i16 + y as i16 + 1) >> 1) as i8);
map2!(vavgsh, i8x, from_i8x, |x, y| ((x as i32 + y as i32 + 1) >> 1) as i16);
map2!(vavgsw, i4, from_i4, |x, y| ((x as i64 + y as i64 + 1) >> 1) as i32);
map2!(vrlb, b16, from_b16, |x, y| x.rotate_left((y & 7) as u32));
map2!(vrlh, u8x, V128::from_u16x8, |x, y| x.rotate_left((y & 15) as u32));
map2!(vrlw, u4, V128::from_u32x4, |x, y| x.rotate_left(y & 31));
map2!(vslb, b16, from_b16, |x, y| x << (y & 7));
map2!(vslh, u8x, V128::from_u16x8, |x, y| x << (y & 15));
map2!(vslw, u4, V128::from_u32x4, |x, y| x << (y & 31));
map2!(vsrb, b16, from_b16, |x, y| x >> (y & 7));
map2!(vsrh, u8x, V128::from_u16x8, |x, y| x >> (y & 15));
map2!(vsrw, u4, V128::from_u32x4, |x, y| x >> (y & 31));
map2!(vsrab, sb16, from_sb16, |x, y| x >> (y & 7));
map2!(vsrah, i8x, from_i8x, |x, y| x >> (y & 15));
map2!(vsraw, i4, from_i4, |x, y| x >> (y & 31));

// ---------------------------------------------------------------- whole-register shifts

/// vsl: shift left by the low 3 bits of the last guest byte of `b`.
#[inline(always)]
pub fn vsl(a: V128, b: V128) -> V128 {
    let n = (g8(b)[15] & 7) as u32;
    // Guest byte 0 is the most significant: the host u128 is big-endian guest order.
    V128::from_u128(a.u128() << n)
}
#[inline(always)]
pub fn vsr(a: V128, b: V128) -> V128 {
    let n = (g8(b)[15] & 7) as u32;
    V128::from_u128(a.u128() >> n)
}
/// vslo: shift left by octets (bits 1-4 of the last guest byte of `b`).
#[inline(always)]
pub fn vslo(a: V128, b: V128) -> V128 {
    let n = ((g8(b)[15] >> 3) & 15) as u32;
    V128::from_u128(a.u128().checked_shl(8 * n).unwrap_or(0))
}
#[inline(always)]
pub fn vsro(a: V128, b: V128) -> V128 {
    let n = ((g8(b)[15] >> 3) & 15) as u32;
    V128::from_u128(a.u128().checked_shr(8 * n).unwrap_or(0))
}

/// vsldoi: guest bytes sh..sh+15 of a||b.
#[inline(always)]
pub fn vsldoi(a: V128, b: V128, sh: u32) -> V128 {
    if sh == 0 {
        return a;
    }
    // Host u128 = guest bytes as a big-endian number.
    V128::from_u128((a.u128() << (8 * sh)) | (b.u128() >> (128 - 8 * sh)))
}

// ---------------------------------------------------------------- permutes

/// vperm: guest byte i = (a||b)[c[i] & 31].
#[inline(always)]
pub fn vperm(a: V128, b: V128, c: V128) -> V128 {
    #[cfg(all(target_feature = "ssse3", target_feature = "sse4.1"))]
    unsafe {
        use core::arch::x86_64::*;
        // Host view: (b||a) indexed by 31 - sel = !c & 31.
        let a = _mm_loadu_si128(a.0.as_ptr() as *const __m128i);
        let b = _mm_loadu_si128(b.0.as_ptr() as *const __m128i);
        let c = _mm_loadu_si128(c.0.as_ptr() as *const __m128i);
        let idx = _mm_andnot_si128(c, _mm_set1_epi8(0x1F));
        let from_b = _mm_shuffle_epi8(b, idx);
        let from_a = _mm_shuffle_epi8(a, idx);
        let take_a = _mm_cmpgt_epi8(idx, _mm_set1_epi8(15));
        let r = _mm_blendv_epi8(from_b, from_a, take_a);
        let mut out = V128::ZERO;
        _mm_storeu_si128(out.0.as_mut_ptr() as *mut __m128i, r);
        out
    }
    #[cfg(not(all(target_feature = "ssse3", target_feature = "sse4.1")))]
    {
        let (ga, gb, gc) = (g8(a), g8(b), g8(c));
        let mut r = [0u8; 16];
        for i in 0..16 {
            let s = (gc[i] & 31) as usize;
            r[i] = if s < 16 { ga[s] } else { gb[s - 16] };
        }
        from_g8(r)
    }
}

#[inline(always)]
pub fn vspltb(b: V128, i: u32) -> V128 {
    V128([g8(b)[(i & 15) as usize]; 16])
}
#[inline(always)]
pub fn vsplth(b: V128, i: u32) -> V128 {
    V128::from_u16x8([g16(b)[(i & 7) as usize]; 8])
}
#[inline(always)]
pub fn vspltw(b: V128, i: u32) -> V128 {
    V128::from_u32x4([g32(b)[(i & 3) as usize]; 4])
}
#[inline(always)]
pub fn vspltisb(v: i32) -> V128 {
    V128([v as u8; 16])
}
#[inline(always)]
pub fn vspltish(v: i32) -> V128 {
    V128::from_u16x8([v as u16; 8])
}
#[inline(always)]
pub fn vspltisw(v: i32) -> V128 {
    V128::from_u32x4([v as u32; 4])
}

macro_rules! merge {
    ($name:ident, $g:ident, $from:ident, $n:expr, $off:expr) => {
        #[inline(always)]
        pub fn $name(a: V128, b: V128) -> V128 {
            let (a, b) = ($g(a), $g(b));
            let mut r = a;
            for i in 0..$n / 2 {
                r[2 * i] = a[i + $off];
                r[2 * i + 1] = b[i + $off];
            }
            $from(r)
        }
    };
}
merge!(vmrghb, g8, from_g8, 16, 0);
merge!(vmrglb, g8, from_g8, 16, 8);
merge!(vmrghh, g16, from_g16, 8, 0);
merge!(vmrglh, g16, from_g16, 8, 4);
merge!(vmrghw, g32, from_g32, 4, 0);
merge!(vmrglw, g32, from_g32, 4, 2);

/// vpermwi128: guest word i = b[(imm >> (6 - 2i)) & 3].
#[inline(always)]
pub fn vpermwi(b: V128, imm: u32) -> V128 {
    let g = g32(b);
    from_g32([
        g[((imm >> 6) & 3) as usize],
        g[((imm >> 4) & 3) as usize],
        g[((imm >> 2) & 3) as usize],
        g[(imm & 3) as usize],
    ])
}

/// vrlimi128: rotate `b` left by `rot` words, then insert the words whose
/// mask bit is set (bit 3 = guest word 0) into `d`.
#[inline(always)]
pub fn vrlimi(d: V128, b: V128, mask: u32, rot: u32) -> V128 {
    let (gd, gb) = (g32(d), g32(b));
    let mut r = gd;
    for i in 0..4 {
        if mask & (8 >> i) != 0 {
            r[i] = gb[(i + rot as usize) & 3];
        }
    }
    from_g32(r)
}

/// Xenia's DOT_PRODUCT result: the double sum rounded to single once; a
/// finite sum that overflows single gives a QNaN.
#[inline(always)]
fn dot_result(sum: f64) -> V128 {
    let r = sum as f32;
    if r.is_infinite() && sum.is_finite() {
        return V128::from_u32x4([0x7FC0_0000; 4]);
    }
    V128::from_f32x4([r; 4])
}
/// vmsum3fp128: products in double, summed as (x + z) + y.
#[inline(always)]
pub fn vmsum3fp(a: V128, b: V128) -> V128 {
    let (a, b) = (gf32(a), gf32(b));
    let p = |i: usize| a[i] as f64 * b[i] as f64;
    dot_result((p(0) + p(2)) + p(1))
}
/// vmsum4fp128: (x + z) + (y + w).
#[inline(always)]
pub fn vmsum4fp(a: V128, b: V128) -> V128 {
    let (a, b) = (gf32(a), gf32(b));
    let p = |i: usize| a[i] as f64 * b[i] as f64;
    dot_result((p(0) + p(2)) + (p(1) + p(3)))
}

// ---------------------------------------------------------------- multiply even/odd

macro_rules! mul_eo {
    ($name:ident, $g:ident, $t:ty, $w:ty, $from:ident, $wt:ty, $odd:expr) => {
        #[inline(always)]
        pub fn $name(a: V128, b: V128) -> V128 {
            let (a, b) = ($g(a), $g(b));
            const N: usize = core::mem::size_of::<V128>() / core::mem::size_of::<$t>() / 2;
            let mut r = [0 as $wt; N];
            for i in 0..N {
                r[i] = ((a[2 * i + $odd] as $t as $w) * (b[2 * i + $odd] as $t as $w)) as $wt;
            }
            $from(r)
        }
    };
}
mul_eo!(vmuleub, g8, u8, u16, from_g16, u16, 0);
mul_eo!(vmuloub, g8, u8, u16, from_g16, u16, 1);
mul_eo!(vmulesb, g8, i8, i16, from_g16, u16, 0);
mul_eo!(vmulosb, g8, i8, i16, from_g16, u16, 1);
mul_eo!(vmuleuh, g16, u16, u32, from_g32, u32, 0);
mul_eo!(vmulouh, g16, u16, u32, from_g32, u32, 1);
mul_eo!(vmulesh, g16, i16, i32, from_g32, u32, 0);
mul_eo!(vmulosh, g16, i16, i32, from_g32, u32, 1);

// ---------------------------------------------------------------- pack / unpack

macro_rules! pack {
    ($name:ident, $g:ident, $src:ty, $from:ident, $dst:ty, |$x:ident| $e:expr) => {
        #[inline(always)]
        pub fn $name(a: V128, b: V128) -> V128 {
            let (a, b) = ($g(a), $g(b));
            const N: usize = core::mem::size_of::<V128>() / core::mem::size_of::<$src>();
            let mut r = [0 as $dst; 2 * N];
            for i in 0..N {
                let $x = a[i] as $src;
                r[i] = $e;
                let $x = b[i] as $src;
                r[N + i] = $e;
            }
            $from(r)
        }
    };
}
pack!(vpkuhum, g16, u16, from_g8, u8, |x| x as u8);
pack!(vpkuwum, g32, u32, from_g16, u16, |x| x as u16);
pack!(vpkuhus, g16, u16, from_g8, u8, |x| x.min(0xFF) as u8);
pack!(vpkuwus, g32, u32, from_g16, u16, |x| x.min(0xFFFF) as u16);
pack!(vpkshus, g16, i16, from_g8, u8, |x| x.clamp(0, 0xFF) as u8);
pack!(vpkswus, g32, i32, from_g16, u16, |x| x.clamp(0, 0xFFFF) as u16);
pack!(vpkshss, g16, i16, from_g8, u8, |x| x.clamp(-128, 127) as i8 as u8);
pack!(vpkswss, g32, i32, from_g16, u16, |x| x.clamp(-32768, 32767) as i16 as u16);

/// vpkpx: 8:8:8:8 words to 1:5:5:5 halves.
#[inline(always)]
pub fn vpkpx(a: V128, b: V128) -> V128 {
    let (a, b) = (g32(a), g32(b));
    let px = |w: u32| -> u16 {
        (((w >> 24) & 1) << 15 | ((w >> 19) & 0x1F) << 10 | ((w >> 11) & 0x1F) << 5 | ((w >> 3) & 0x1F)) as u16
    };
    from_g16([px(a[0]), px(a[1]), px(a[2]), px(a[3]), px(b[0]), px(b[1]), px(b[2]), px(b[3])])
}

macro_rules! unpack {
    ($name:ident, $g:ident, $t:ty, $from:ident, $w:ty, $off:expr) => {
        #[inline(always)]
        pub fn $name(b: V128) -> V128 {
            let b = $g(b);
            const N: usize = core::mem::size_of::<V128>() / core::mem::size_of::<$t>() / 2;
            let mut r = [0 as $w; N];
            for i in 0..N {
                r[i] = b[i + $off] as $t as $w;
            }
            $from(r)
        }
    };
}
unpack!(vupkhsb, g8, i8, from_g16, u16, 0);
unpack!(vupklsb, g8, i8, from_g16, u16, 8);
unpack!(vupkhsh, g16, i16, from_g32, u32, 0);
unpack!(vupklsh, g16, i16, from_g32, u32, 4);

/// vupkhpx/vupklpx: 1:5:5:5 halves to 8:8:8:8 words.
#[inline(always)]
fn upx(h: u16) -> u32 {
    let h = h as u32;
    let a = if h & 0x8000 != 0 { 0xFF } else { 0 };
    (a << 24) | (((h >> 10) & 0x1F) << 16) | (((h >> 5) & 0x1F) << 8) | (h & 0x1F)
}
#[inline(always)]
pub fn vupkhpx(b: V128) -> V128 {
    let g = g16(b);
    from_g32([upx(g[0]), upx(g[1]), upx(g[2]), upx(g[3])])
}
#[inline(always)]
pub fn vupklpx(b: V128) -> V128 {
    let g = g16(b);
    from_g32([upx(g[4]), upx(g[5]), upx(g[6]), upx(g[7])])
}

// ---------------------------------------------------------------- sums

#[inline(always)]
pub fn vsum4ubs(a: V128, b: V128) -> V128 {
    let (ga, gb) = (g8(a), g32(b));
    let mut r = [0u32; 4];
    for i in 0..4 {
        let s: u64 = (0..4).map(|j| ga[4 * i + j] as u64).sum::<u64>() + gb[i] as u64;
        r[i] = s.min(u32::MAX as u64) as u32;
    }
    from_g32(r)
}
#[inline(always)]
pub fn vsum4sbs(a: V128, b: V128) -> V128 {
    let (ga, gb) = (g8(a), g32(b));
    let mut r = [0u32; 4];
    for i in 0..4 {
        let s: i64 = (0..4).map(|j| ga[4 * i + j] as i8 as i64).sum::<i64>() + gb[i] as i32 as i64;
        r[i] = s.clamp(i32::MIN as i64, i32::MAX as i64) as i32 as u32;
    }
    from_g32(r)
}
#[inline(always)]
pub fn vsum4shs(a: V128, b: V128) -> V128 {
    let (ga, gb) = (g16(a), g32(b));
    let mut r = [0u32; 4];
    for i in 0..4 {
        let s: i64 = (0..2).map(|j| ga[2 * i + j] as i16 as i64).sum::<i64>() + gb[i] as i32 as i64;
        r[i] = s.clamp(i32::MIN as i64, i32::MAX as i64) as i32 as u32;
    }
    from_g32(r)
}
#[inline(always)]
pub fn vsum2sws(a: V128, b: V128) -> V128 {
    let (ga, gb) = (g32(a), g32(b));
    let mut r = [0u32; 4];
    for i in 0..2 {
        let s = ga[2 * i] as i32 as i64 + ga[2 * i + 1] as i32 as i64 + gb[2 * i + 1] as i32 as i64;
        r[2 * i + 1] = s.clamp(i32::MIN as i64, i32::MAX as i64) as i32 as u32;
    }
    from_g32(r)
}
#[inline(always)]
pub fn vsumsws(a: V128, b: V128) -> V128 {
    let (ga, gb) = (g32(a), g32(b));
    let s: i64 = ga.iter().map(|&x| x as i32 as i64).sum::<i64>() + gb[3] as i32 as i64;
    from_g32([0, 0, 0, s.clamp(i32::MIN as i64, i32::MAX as i64) as i32 as u32])
}

/// vmsum{u,m,s}{b,h}m / vmsumuhs / vmsumshs: per word, the sum of products
/// of the sub-elements plus c.
#[inline(always)]
pub fn vmsumubm(a: V128, b: V128, c: V128) -> V128 {
    let (ga, gb, gc) = (g8(a), g8(b), g32(c));
    let mut r = [0u32; 4];
    for i in 0..4 {
        let mut s = gc[i];
        for j in 0..4 {
            s = s.wrapping_add(ga[4 * i + j] as u32 * gb[4 * i + j] as u32);
        }
        r[i] = s;
    }
    from_g32(r)
}
#[inline(always)]
pub fn vmsummbm(a: V128, b: V128, c: V128) -> V128 {
    let (ga, gb, gc) = (g8(a), g8(b), g32(c));
    let mut r = [0u32; 4];
    for i in 0..4 {
        let mut s = gc[i] as i32;
        for j in 0..4 {
            s = s.wrapping_add(ga[4 * i + j] as i8 as i32 * gb[4 * i + j] as i32);
        }
        r[i] = s as u32;
    }
    from_g32(r)
}
#[inline(always)]
pub fn vmsumuhm(a: V128, b: V128, c: V128) -> V128 {
    let (ga, gb, gc) = (g16(a), g16(b), g32(c));
    let mut r = [0u32; 4];
    for i in 0..4 {
        r[i] = gc[i].wrapping_add(ga[2 * i] as u32 * gb[2 * i] as u32).wrapping_add(ga[2 * i + 1] as u32 * gb[2 * i + 1] as u32);
    }
    from_g32(r)
}
#[inline(always)]
pub fn vmsumuhs(a: V128, b: V128, c: V128) -> V128 {
    let (ga, gb, gc) = (g16(a), g16(b), g32(c));
    let mut r = [0u32; 4];
    for i in 0..4 {
        let s = gc[i] as u64 + ga[2 * i] as u64 * gb[2 * i] as u64 + ga[2 * i + 1] as u64 * gb[2 * i + 1] as u64;
        r[i] = s.min(u32::MAX as u64) as u32;
    }
    from_g32(r)
}
#[inline(always)]
pub fn vmsumshm(a: V128, b: V128, c: V128) -> V128 {
    let (ga, gb, gc) = (g16(a), g16(b), g32(c));
    let mut r = [0u32; 4];
    for i in 0..4 {
        let p = (ga[2 * i] as i16 as i32).wrapping_mul(gb[2 * i] as i16 as i32);
        let q = (ga[2 * i + 1] as i16 as i32).wrapping_mul(gb[2 * i + 1] as i16 as i32);
        r[i] = (gc[i] as i32).wrapping_add(p).wrapping_add(q) as u32;
    }
    from_g32(r)
}
#[inline(always)]
pub fn vmsumshs(a: V128, b: V128, c: V128) -> V128 {
    let (ga, gb, gc) = (g16(a), g16(b), g32(c));
    let mut r = [0u32; 4];
    for i in 0..4 {
        let s = gc[i] as i32 as i64
            + ga[2 * i] as i16 as i64 * gb[2 * i] as i16 as i64
            + ga[2 * i + 1] as i16 as i64 * gb[2 * i + 1] as i16 as i64;
        r[i] = s.clamp(i32::MIN as i64, i32::MAX as i64) as i32 as u32;
    }
    from_g32(r)
}
/// vmhaddshs: (a*b >> 15) + c, saturated; vmhraddshs rounds.
#[inline(always)]
pub fn vmhaddshs(a: V128, b: V128, c: V128) -> V128 {
    let (a, b, c) = (i8x(a), i8x(b), i8x(c));
    let mut r = [0i16; 8];
    for i in 0..8 {
        let s = ((a[i] as i32 * b[i] as i32) >> 15) + c[i] as i32;
        r[i] = s.clamp(-32768, 32767) as i16;
    }
    from_i8x(r)
}
#[inline(always)]
pub fn vmhraddshs(a: V128, b: V128, c: V128) -> V128 {
    let (a, b, c) = (i8x(a), i8x(b), i8x(c));
    let mut r = [0i16; 8];
    for i in 0..8 {
        let s = ((a[i] as i32 * b[i] as i32 + 0x4000) >> 15) + c[i] as i32;
        r[i] = s.clamp(-32768, 32767) as i16;
    }
    from_i8x(r)
}
#[inline(always)]
pub fn vmladduhm(a: V128, b: V128, c: V128) -> V128 {
    let (a, b, c) = (u8x(a), u8x(b), u8x(c));
    let mut r = [0u16; 8];
    for i in 0..8 {
        r[i] = a[i].wrapping_mul(b[i]).wrapping_add(c[i]);
    }
    V128::from_u16x8(r)
}

/// mfvscr: NJ set, SAT clear.
#[inline(always)]
pub fn mfvscr() -> V128 {
    from_g32([0, 0, 0, 0x0001_0000])
}

// ---------------------------------------------------------------- D3D pack / unpack (VMX128)

#[inline(always)]
fn float_to_half_rtz(value: f32) -> u16 {
    let f = value.to_bits();
    let sign = (f >> 16) & 0x8000;
    let exponent = (f >> 23) & 0xFF;
    let mantissa = f & 0x7F_FFFF;
    if exponent == 0xFF {
        return (sign | 0x7C00 | if mantissa != 0 { 0x200 | (mantissa >> 13) } else { 0 }) as u16;
    }
    let e = exponent as i32 - 127 + 15;
    if e >= 31 {
        return (sign | 0x7BFF) as u16;
    }
    if e <= 0 {
        if e < -10 {
            return sign as u16;
        }
        return (sign | ((mantissa | 0x80_0000) >> (14 - e))) as u16;
    }
    (sign | ((e as u32) << 10) | (mantissa >> 13)) as u16
}

#[inline(always)]
fn half_to_float_bits(h: u32) -> u32 {
    let sign = (h & 0x8000) << 16;
    let exponent = (h >> 10) & 0x1F;
    let mut mantissa = h & 0x3FF;
    if exponent == 0x1F {
        return sign | 0x7F80_0000 | (mantissa << 13);
    }
    if exponent == 0 {
        if mantissa == 0 {
            return sign;
        }
        let mut e: i32 = -1;
        loop {
            e += 1;
            mantissa <<= 1;
            if mantissa & 0x400 != 0 {
                break;
            }
        }
        return sign | (((127 - 15 - e) as u32) << 23) | ((mantissa & 0x3FF) << 13);
    }
    sign | ((exponent + 127 - 15) << 23) | (mantissa << 13)
}

#[inline(always)]
fn pack_clamp_bits(value: f32, lo: u32, hi: u32) -> u32 {
    let (flo, fhi) = (f32::from_bits(lo), f32::from_bits(hi));
    let r = if value > flo { value } else { flo }; // max first: NaN packs as the minimum
    let r = if r < fhi { r } else { fhi };
    r.to_bits()
}

/// vupkd3d128 (Xenia): unpack a D3D vertex format into "magic"-biased
/// floats (3.0 + n*2^-22 for signed normalised values, 1.0 + c*2^-23 for
/// colours). `ty` = UIMM >> 2.
pub fn vupkd3d(b: V128, ty: u32) -> V128 {
    let w = g32(b);
    let short3 = |v: u32| {
        let r = 0x4040_0000u32.wrapping_add(v as u16 as i16 as i32 as u32);
        if r == 0x403F_8000 { 0x7FC0_0000 } else { r }
    };
    let tenbit3 = |v: u32| {
        let r = 0x4040_0000u32.wrapping_add((((v & 0x3FF) << 22) as i32 >> 22) as u32);
        if r == 0x403F_FE00 { 0x7FC0_0000 } else { r }
    };
    let r = match ty {
        0 => [
            0x3F80_0000 | ((w[3] >> 16) & 0xFF),
            0x3F80_0000 | ((w[3] >> 8) & 0xFF),
            0x3F80_0000 | (w[3] & 0xFF),
            0x3F80_0000 | (w[3] >> 24),
        ],
        1 => [short3(w[3] >> 16), short3(w[3]), 0, 0x3F80_0000],
        2 => [tenbit3(w[3]), tenbit3(w[3] >> 10), tenbit3(w[3] >> 20), 0x3F80_0000 + ((w[3] >> 30) & 3)],
        3 => [half_to_float_bits(w[3] >> 16), half_to_float_bits(w[3] & 0xFFFF), 0, 0x3F80_0000],
        4 => [short3(w[2] >> 16), short3(w[2]), short3(w[3] >> 16), short3(w[3])],
        5 => [
            half_to_float_bits(w[2] >> 16),
            half_to_float_bits(w[2] & 0xFFFF),
            half_to_float_bits(w[3] >> 16),
            half_to_float_bits(w[3] & 0xFFFF),
        ],
        _ => unsupported("vupkd3d128", ty),
    };
    from_g32(r)
}

#[cold]
#[inline(never)]
fn unsupported(what: &str, ty: u32) -> ! {
    panic!("{what}: unsupported type {ty}")
}

/// vpkd3d128 (Xenia): pack "magic"-biased floats into a D3D vertex format
/// and merge the result into `d` (`ty`, `pack`, `shift` from VD3D0/1/2).
pub fn vpkd3d(d: V128, b: V128, ty: u32, pack: u32, shift: u32) -> V128 {
    let e = gf32(b);
    let mut p = [0u32; 4];
    match ty {
        0 => {
            let mut c = [0u32; 4];
            for k in 0..4 {
                c[k] = pack_clamp_bits(e[k], 0x4040_0000, 0x4040_00FF) & 0xFF;
            }
            p[3] = (c[3] << 24) | (c[0] << 16) | (c[1] << 8) | c[2];
        }
        1 | 4 => {
            let mut s = [0u32; 4];
            for k in 0..4 {
                s[k] = pack_clamp_bits(e[k], 0x403F_8001, 0x4040_7FFF) & 0xFFFF;
            }
            if ty == 1 {
                p[3] = (s[0] << 16) | s[1];
            } else {
                p[2] = (s[0] << 16) | s[1];
                p[3] = (s[2] << 16) | s[3];
            }
        }
        2 => {
            let v = (pack_clamp_bits(e[0], 0x403F_FE01, 0x4040_01FF) & 0x3FF)
                | ((pack_clamp_bits(e[1], 0x403F_FE01, 0x4040_01FF) & 0x3FF) << 10)
                | ((pack_clamp_bits(e[2], 0x403F_FE01, 0x4040_01FF) & 0x3FF) << 20)
                | ((pack_clamp_bits(e[3], 0x4040_0000, 0x4040_0003) & 0x3) << 30);
            p = [v; 4];
        }
        3 => p[3] = ((float_to_half_rtz(e[0]) as u32) << 16) | float_to_half_rtz(e[1]) as u32,
        5 => {
            p[2] = ((float_to_half_rtz(e[0]) as u32) << 16) | float_to_half_rtz(e[1]) as u32;
            p[3] = ((float_to_half_rtz(e[2]) as u32) << 16) | float_to_half_rtz(e[3]) as u32;
        }
        _ => unsupported("vpkd3d128", ty),
    }
    // Merge (Xenia's permute controls): (from packed?, word) per element.
    const M: [[[(u8, u8); 4]; 4]; 4] = [
        [[(0, 0); 4]; 4],
        [
            [(0, 0), (0, 1), (0, 2), (1, 3)],
            [(0, 0), (0, 1), (1, 3), (0, 3)],
            [(0, 0), (1, 3), (0, 2), (0, 3)],
            [(1, 3), (0, 1), (0, 2), (0, 3)],
        ],
        [
            [(0, 0), (0, 1), (1, 2), (1, 3)],
            [(0, 0), (1, 2), (1, 3), (0, 3)],
            [(1, 2), (1, 3), (0, 2), (0, 3)],
            [(1, 3), (0, 1), (0, 2), (0, 3)],
        ],
        [
            [(0, 0), (0, 1), (1, 2), (1, 3)],
            [(0, 0), (1, 2), (1, 3), (0, 3)],
            [(1, 2), (1, 3), (0, 2), (0, 3)],
            [(0, 0), (0, 1), (0, 2), (1, 2)],
        ],
    ];
    if pack == 0 || pack > 3 || shift > 3 {
        unsupported("vpkd3d128 pack", pack * 4 + shift);
    }
    let old = g32(d);
    let mut r = [0u32; 4];
    for i in 0..4 {
        let (from_p, w) = M[pack as usize][shift as usize][i];
        r[i] = if from_p != 0 { p[w as usize] } else { old[w as usize] };
    }
    from_g32(r)
}
