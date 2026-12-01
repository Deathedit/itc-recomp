//! Writing kernel/XAM imports (and hooks) as ordinary Rust functions.
//!
//! ```ignore
//! abi::guest_import! {
//!     pub fn NtClose(handle: u32) -> u32 { close(handle) }
//! }
//! abi::guest_import! {
//!     // `ctx;` first gives the body the guest context.
//!     pub fn KeDelayExecutionThread(ctx; mode: u32, alertable: bool, timeout: u32) -> u32 { ... }
//! }
//! ```
//! Integer-class arguments come from r3..r10, then the caller's stack
//! (`r1 + 0x50 + 8*(i-8)`, low word at +4); floats from f1..f13. Results go
//! to r3 (integers, zero-extended for unsigned, sign-extended for signed) or
//! f1. Pointers are passed as `u32` guest addresses.

use crate::{PpcContext, mem};

#[derive(Default)]
pub struct ArgCursor {
    pub gpr: usize,
    pub fpr: usize,
}

impl ArgCursor {
    pub const fn new() -> Self {
        ArgCursor { gpr: 0, fpr: 0 }
    }
    /// The next integer-class argument as a 64-bit value.
    #[inline]
    pub fn next_gpr(&mut self, ctx: &PpcContext) -> u64 {
        let i = self.gpr;
        self.gpr += 1;
        if i < 8 {
            ctx.r[3 + i]
        } else {
            let sp = ctx.r[1] as u32;
            unsafe { mem::ld64(sp.wrapping_add(0x50 + 8 * (i as u32 - 8))) }
        }
    }
    #[inline]
    pub fn next_fpr(&mut self, ctx: &PpcContext) -> f64 {
        let i = self.fpr;
        self.fpr += 1;
        assert!(i < 13, "more than 13 float arguments");
        ctx.f[1 + i]
    }
}

pub trait GuestArg: Sized {
    fn take(ctx: &PpcContext, cur: &mut ArgCursor) -> Self;
}

macro_rules! int_arg {
    ($($t:ty),*) => {$(
        impl GuestArg for $t {
            #[inline]
            fn take(ctx: &PpcContext, cur: &mut ArgCursor) -> Self {
                cur.next_gpr(ctx) as $t
            }
        }
    )*};
}
int_arg!(u8, u16, u32, u64, i8, i16, i32, i64);

impl GuestArg for bool {
    #[inline]
    fn take(ctx: &PpcContext, cur: &mut ArgCursor) -> Self {
        cur.next_gpr(ctx) as u32 != 0
    }
}
impl GuestArg for f64 {
    #[inline]
    fn take(ctx: &PpcContext, cur: &mut ArgCursor) -> Self {
        cur.next_fpr(ctx)
    }
}
impl GuestArg for f32 {
    #[inline]
    fn take(ctx: &PpcContext, cur: &mut ArgCursor) -> Self {
        cur.next_fpr(ctx) as f32
    }
}

pub trait GuestRet {
    fn put(self, ctx: &mut PpcContext);
}
impl GuestRet for () {
    #[inline]
    fn put(self, _: &mut PpcContext) {}
}
macro_rules! uret { ($($t:ty),*) => {$(
    impl GuestRet for $t { #[inline] fn put(self, ctx: &mut PpcContext) { ctx.r[3] = self as u64; } }
)*}; }
macro_rules! iret { ($($t:ty),*) => {$(
    impl GuestRet for $t { #[inline] fn put(self, ctx: &mut PpcContext) { ctx.r[3] = self as i64 as u64; } }
)*}; }
uret!(u8, u16, u32, u64);
iret!(i8, i16, i32, i64);
impl GuestRet for bool {
    #[inline]
    fn put(self, ctx: &mut PpcContext) {
        ctx.r[3] = self as u64;
    }
}
impl GuestRet for f64 {
    #[inline]
    fn put(self, ctx: &mut PpcContext) {
        ctx.f[1] = self;
    }
}
impl GuestRet for f32 {
    #[inline]
    fn put(self, ctx: &mut PpcContext) {
        ctx.f[1] = self as f64;
    }
}

#[macro_export]
macro_rules! guest_import {
    ($(#[$m:meta])* $vis:vis fn $name:ident ($ctx:ident; $($arg:ident : $ty:ty),* $(,)?) $(-> $ret:ty)? $body:block) => {
        $(#[$m])*
        #[allow(non_snake_case, unused_mut, unused_variables, clippy::all)]
        $vis unsafe extern "C-unwind" fn $name($ctx: &mut $crate::PpcContext) {
            let mut __cur = $crate::import::ArgCursor::new();
            $( let $arg: $ty = <$ty as $crate::import::GuestArg>::take($ctx, &mut __cur); )*
            let __ret = { let $ctx: &mut $crate::PpcContext = &mut *$ctx; (move || $(-> $ret)? { $body })() };
            $crate::import::GuestRet::put(__ret, $ctx);
        }
    };
    ($(#[$m:meta])* $vis:vis fn $name:ident ($($arg:ident : $ty:ty),* $(,)?) $(-> $ret:ty)? $body:block) => {
        $(#[$m])*
        #[allow(non_snake_case, unused_mut, unused_variables, clippy::all)]
        $vis unsafe extern "C-unwind" fn $name(__ctx: &mut $crate::PpcContext) {
            let mut __cur = $crate::import::ArgCursor::new();
            $( let $arg: $ty = <$ty as $crate::import::GuestArg>::take(__ctx, &mut __cur); )*
            let __ret = (move || $(-> $ret)? { $body })();
            $crate::import::GuestRet::put(__ret, __ctx);
        }
    };
}

#[cfg(test)]
mod tests {
    use crate::PpcContext;

    crate::guest_import! {
        fn add3(a: u32, b: i32, c: f64) -> f64 { a as f64 + b as f64 + c }
    }
    crate::guest_import! {
        fn with_ctx(ctx; a: u32) -> u32 { (ctx.lr as u32).wrapping_add(a) }
    }
    crate::guest_import! {
        fn early(a: u32) -> u32 { if a == 0 { return 7; } a }
    }

    #[test]
    fn args_and_results() {
        let mut c = PpcContext::default();
        c.r[3] = 2;
        c.r[4] = (-1i64) as u64;
        c.f[1] = 0.5;
        unsafe { add3(&mut c) };
        assert_eq!(c.f[1], 1.5);
        c.lr = 10;
        c.r[3] = 5;
        unsafe { with_ctx(&mut c) };
        assert_eq!(c.r[3], 15);
        c.r[3] = 0;
        unsafe { early(&mut c) };
        assert_eq!(c.r[3], 7);
    }
}
