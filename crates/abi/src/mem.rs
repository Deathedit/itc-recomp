//! Guest memory accessors. The guest is big-endian; every access byte-swaps.
//! Effective addresses are u32 and wrap. No bounds checks: the whole 4 GiB
//! is reserved, and unmapped pages fault (the runtime's fault handler names
//! the guest address).

use crate::{GUEST_BASE, V128};

#[inline(always)]
pub fn host(ea: u32) -> *mut u8 {
    (GUEST_BASE + ea as usize) as *mut u8
}

macro_rules! ldst {
    ($ld:ident, $st:ident, $t:ty) => {
        #[inline(always)]
        pub unsafe fn $ld(ea: u32) -> $t {
            <$t>::from_be(unsafe { core::ptr::read_unaligned(host(ea) as *const $t) })
        }
        #[inline(always)]
        pub unsafe fn $st(ea: u32, v: $t) {
            unsafe { core::ptr::write_unaligned(host(ea) as *mut $t, v.to_be()) }
        }
    };
}

#[inline(always)]
pub unsafe fn ld8(ea: u32) -> u8 {
    unsafe { *host(ea) }
}
#[inline(always)]
pub unsafe fn st8(ea: u32, v: u8) {
    unsafe { *host(ea) = v }
}
ldst!(ld16, st16, u16);
ldst!(ld32, st32, u32);
ldst!(ld64, st64, u64);

#[inline(always)]
pub unsafe fn ldf32(ea: u32) -> f32 {
    f32::from_bits(unsafe { ld32(ea) })
}
#[inline(always)]
pub unsafe fn stf32(ea: u32, v: f32) {
    unsafe { st32(ea, v.to_bits()) }
}
#[inline(always)]
pub unsafe fn ldf64(ea: u32) -> f64 {
    f64::from_bits(unsafe { ld64(ea) })
}
#[inline(always)]
pub unsafe fn stf64(ea: u32, v: f64) {
    unsafe { st64(ea, v.to_bits()) }
}

/// Reverses 16 bytes as one shuffle. `[u8; 16]::reverse` stays a chain of
/// byte or 16-bit moves at opt-level 2 (the guest crates' level), and a
/// vector register written that way can't forward to the next wide load.
#[inline(always)]
pub fn rev16(b: [u8; 16]) -> [u8; 16] {
    #[cfg(all(target_arch = "x86_64", target_feature = "ssse3"))]
    unsafe {
        use core::arch::x86_64::*;
        let m = _mm_set_epi8(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15);
        core::mem::transmute(_mm_shuffle_epi8(core::mem::transmute::<[u8; 16], __m128i>(b), m))
    }
    #[cfg(not(all(target_arch = "x86_64", target_feature = "ssse3")))]
    {
        u128::from_ne_bytes(b).swap_bytes().to_ne_bytes()
    }
}

/// Reverses the order of 8 16-bit lanes (each lane's bytes kept).
#[inline(always)]
pub fn rev16x8(h: [u16; 8]) -> [u16; 8] {
    #[cfg(all(target_arch = "x86_64", target_feature = "ssse3"))]
    unsafe {
        use core::arch::x86_64::*;
        let m = _mm_set_epi8(1, 0, 3, 2, 5, 4, 7, 6, 9, 8, 11, 10, 13, 12, 15, 14);
        core::mem::transmute(_mm_shuffle_epi8(core::mem::transmute::<[u16; 8], __m128i>(h), m))
    }
    #[cfg(not(all(target_arch = "x86_64", target_feature = "ssse3")))]
    {
        let mut h = h;
        h.reverse();
        h
    }
}

/// `lvx`: 16 bytes at `ea & !15`, byte-reversed into host order.
#[inline(always)]
pub unsafe fn ldv(ea: u32) -> V128 {
    V128(rev16(unsafe { core::ptr::read(host(ea & !15) as *const [u8; 16]) }))
}
/// `stvx`: the inverse of `ldv`.
#[inline(always)]
pub unsafe fn stv(ea: u32, v: V128) {
    unsafe { core::ptr::write(host(ea & !15) as *mut [u8; 16], rev16(v.0)) }
}

/// Host pointer to a guest object, for the runtime.
#[inline(always)]
pub fn ptr<T>(ea: u32) -> *mut T {
    host(ea) as *mut T
}
