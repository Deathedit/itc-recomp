//! The ABI shared by the generated guest code (`generated/guest-*`) and the
//! runtime (`crates/runtime`). **The layout of everything in this file is
//! frozen**: changing it rebuilds every shard. See `docs/plans/abi.md`.
//!
//! Naming rules for symbols in generated code:
//! - `sub_8XXXXXXX` (upper-case hex, 8 digits): the guest function at that
//!   address, `#[unsafe(no_mangle)] unsafe extern "C-unwind" fn(&mut PpcContext)`.
//! - `orig_sub_8XXXXXXX`: the recompiled original of a function listed in
//!   `config/hooks.toml`; the runtime then defines `sub_8XXXXXXX` itself.
//! - Import thunks are not functions in generated code: a call to a thunk is
//!   `abi::call_indirect(ctx, thunk)`, and the runtime puts the import's
//!   implementation into the function table at the thunk's address.

#![no_std]
extern crate std;

pub mod cr;
pub mod fpu;
pub mod import;
pub mod int;
pub mod mem;
pub mod sj;
pub mod vmx;

use core::sync::atomic::{AtomicPtr, Ordering};

/// Host address of guest address 0. The runtime reserves 4 GiB here (plus the
/// function table after it) and fails to start if it can't. A constant, so
/// that every guest memory access is one add and a byte swap.
pub const GUEST_BASE: usize = 0x1_0000_0000;
pub const GUEST_SIZE: usize = 0x1_0000_0000;

/// The indirect-call table: one `Option<GuestFn>` (8 bytes, null = no
/// function) per 4-byte guest word in `[TABLE_GUEST_BASE, +TABLE_SPAN)`,
/// at host `FUNC_TABLE_BASE`, right after guest memory. Reserved zeroed, so
/// unfilled slots cost nothing and read as "unmapped".
pub const FUNC_TABLE_BASE: usize = GUEST_BASE + GUEST_SIZE;
pub const TABLE_GUEST_BASE: u32 = 0x8200_0000;
pub const TABLE_SPAN: u32 = 0x0100_0000;
pub const FUNC_TABLE_SIZE: usize = (TABLE_SPAN as usize / 4) * 8;

/// A recompiled guest function (or an import, or a runtime hook).
pub type GuestFn = unsafe extern "C-unwind" fn(&mut PpcContext);

/// One entry of a guest crate's `FUNCTIONS` table (sorted by `addr`).
/// `guest-index` (generated) and `guest-stub` (hand-written) both export
/// `pub static FUNCTIONS: &[GuestFunction]` and `pub const ENTRY_POINT: u32`.
#[derive(Clone, Copy)]
pub struct GuestFunction {
    pub addr: u32,
    /// Size in bytes (for naming addresses in backtraces).
    pub size: u32,
    pub func: GuestFn,
}

/// One condition register field. Each member is 0 or 1.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct CrField {
    pub lt: u8,
    pub gt: u8,
    pub eq: u8,
    pub so: u8,
}

/// XER's three meaningful bits, each 0 or 1.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Xer {
    pub so: u8,
    pub ov: u8,
    pub ca: u8,
    pub _pad: u8,
}

/// A 128-bit VMX register, stored **byte-reversed** relative to guest
/// memory (XenonRecomp's convention): host byte `i` is guest byte `15 - i`.
/// So host lane `i` of N lanes holds guest element `N - 1 - i`, and each
/// lane's value is native-endian. `mem::ldv`/`mem::stv` do the reversal;
/// codegen remaps element indices (vspltw, vperm, insert/extract).
#[repr(C, align(16))]
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct V128(pub [u8; 16]);

impl V128 {
    pub const ZERO: V128 = V128([0; 16]);
    #[inline(always)]
    pub fn u32x4(self) -> [u32; 4] {
        unsafe { core::mem::transmute(self.0) }
    }
    #[inline(always)]
    pub fn from_u32x4(v: [u32; 4]) -> V128 {
        V128(unsafe { core::mem::transmute::<[u32; 4], [u8; 16]>(v) })
    }
    #[inline(always)]
    pub fn f32x4(self) -> [f32; 4] {
        unsafe { core::mem::transmute(self.0) }
    }
    #[inline(always)]
    pub fn from_f32x4(v: [f32; 4]) -> V128 {
        V128(unsafe { core::mem::transmute::<[f32; 4], [u8; 16]>(v) })
    }
    #[inline(always)]
    pub fn u16x8(self) -> [u16; 8] {
        unsafe { core::mem::transmute(self.0) }
    }
    #[inline(always)]
    pub fn from_u16x8(v: [u16; 8]) -> V128 {
        V128(unsafe { core::mem::transmute::<[u16; 8], [u8; 16]>(v) })
    }
    #[inline(always)]
    pub fn u64x2(self) -> [u64; 2] {
        unsafe { core::mem::transmute(self.0) }
    }
    #[inline(always)]
    pub fn u128(self) -> u128 {
        u128::from_le_bytes(self.0)
    }
    #[inline(always)]
    pub fn from_u128(v: u128) -> V128 {
        V128(v.to_le_bytes())
    }
    /// Guest word element `i` (0 = the one at the lowest guest address).
    #[inline(always)]
    pub fn guest_u32(self, i: usize) -> u32 {
        self.u32x4()[3 - i]
    }
    #[inline(always)]
    pub fn guest_f32(self, i: usize) -> f32 {
        self.f32x4()[3 - i]
    }
}

/// The guest CPU state of one thread. Generated code takes it as
/// `&mut PpcContext`; nothing else touches a running thread's context.
#[repr(C, align(64))]
#[derive(Clone)]
pub struct PpcContext {
    pub r: [u64; 32],
    pub lr: u64,
    pub ctr: u64,
    pub xer: Xer,
    pub cr: [CrField; 8],
    /// Guest FPSCR bits (only RN, the rounding mode in bits 0-1, is honoured).
    pub fpscr: u32,
    /// lwarx/ldarx reservation: guest address and the value loaded.
    pub reserve_addr: u32,
    pub reserve_val: u64,
    pub msr: u64,
    /// For the runtime: its per-thread state (opaque to generated code).
    pub host: *mut core::ffi::c_void,
    /// Spare room so small additions don't change the layout below.
    pub spare: [u64; 5],
    pub f: [f64; 32],
    pub v: [V128; 128],
}

impl Default for PpcContext {
    fn default() -> Self {
        PpcContext {
            r: [0; 32],
            lr: 0,
            ctr: 0,
            xer: Xer::default(),
            cr: [CrField::default(); 8],
            fpscr: 0,
            reserve_addr: 0,
            reserve_val: 0,
            msr: 0x9030,
            host: core::ptr::null_mut(),
            spare: [0; 5],
            f: [0.0; 32],
            v: [V128::ZERO; 128],
        }
    }
}

unsafe impl Send for PpcContext {}

/// Called for an indirect call to an address with no function. The runtime
/// replaces it (`set_unmapped_handler`) with one that logs and dumps.
pub type UnmappedHandler = unsafe extern "C-unwind" fn(&mut PpcContext, u32);

unsafe extern "C-unwind" fn default_unmapped(ctx: &mut PpcContext, target: u32) {
    panic!(
        "call to unmapped guest address {target:#010x} (lr {:#010x})",
        ctx.lr as u32
    );
}

static UNMAPPED: AtomicPtr<()> = AtomicPtr::new(default_unmapped as *mut ());

pub fn set_unmapped_handler(h: UnmappedHandler) {
    UNMAPPED.store(h as *mut (), Ordering::Release);
}

#[cold]
#[inline(never)]
pub unsafe fn unmapped_call(ctx: &mut PpcContext, target: u32) {
    let h: UnmappedHandler = unsafe { core::mem::transmute(UNMAPPED.load(Ordering::Acquire)) };
    unsafe { h(ctx, target) }
}

/// Called after each instruction listed in config/framerate.toml (the
/// frame-rate patch sites); the runtime installs the handler
/// (`set_insn_hook`), which may change the registers that instruction set.
pub type InsnHook = unsafe extern "C-unwind" fn(&mut PpcContext, u32);

unsafe extern "C-unwind" fn default_insn_hook(_ctx: &mut PpcContext, _addr: u32) {}

static INSN_HOOK: AtomicPtr<()> = AtomicPtr::new(default_insn_hook as *mut ());

pub fn set_insn_hook(h: InsnHook) {
    INSN_HOOK.store(h as *mut (), Ordering::Release);
}

#[inline(never)]
pub unsafe fn insn_hook(ctx: &mut PpcContext, addr: u32) {
    let h: InsnHook = unsafe { core::mem::transmute(INSN_HOOK.load(Ordering::Acquire)) };
    unsafe { h(ctx, addr) }
}

/// The table slot for a guest address, or None outside the table.
#[inline(always)]
pub fn table_slot(target: u32) -> Option<*mut Option<GuestFn>> {
    let off = target.wrapping_sub(TABLE_GUEST_BASE);
    if off < TABLE_SPAN && off & 3 == 0 {
        Some((FUNC_TABLE_BASE + off as usize * 2) as *mut Option<GuestFn>)
    } else {
        None
    }
}

/// `bctrl`, an unresolved `bctr`, or a call to an import thunk.
#[inline(always)]
pub unsafe fn call_indirect(ctx: &mut PpcContext, target: u32) {
    if let Some(slot) = table_slot(target) {
        if let Some(f) = unsafe { *slot } {
            return unsafe { f(ctx) };
        }
    }
    unsafe { unmapped_call(ctx, target) }
}

/// Look up the function at a guest address (for the runtime: thread entry
/// points, callbacks).
pub fn lookup(target: u32) -> Option<GuestFn> {
    table_slot(target).and_then(|s| unsafe { *s })
}

/// The unwinding payload of a guest `longjmp`. Caught at the matching
/// `setjmp` site (see `sj`).
#[derive(Debug, Clone, Copy)]
pub struct LongJmp {
    /// Guest address of the jmp_buf.
    pub buf: u32,
    pub val: u32,
}

/// Guest `longjmp(buf, val)`: unwinds to the `setjmp` that filled `buf`.
pub fn guest_longjmp(buf: u32, val: u32) -> ! {
    std::panic::resume_unwind(std::boxed::Box::new(LongJmp { buf, val }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn layout() {
        assert_eq!(core::mem::size_of::<CrField>(), 4);
        assert_eq!(core::mem::size_of::<V128>(), 16);
        assert_eq!(core::mem::offset_of!(PpcContext, r), 0);
        assert_eq!(core::mem::offset_of!(PpcContext, f), 384);
        assert_eq!(core::mem::offset_of!(PpcContext, v) % 16, 0);
        assert_eq!(core::mem::size_of::<Option<GuestFn>>(), 8);
    }
    #[test]
    fn lanes() {
        let v = V128::from_u32x4([0, 1, 2, 3]);
        assert_eq!(v.guest_u32(0), 3);
    }
    #[test]
    fn reversal() {
        let b: [u8; 16] = core::array::from_fn(|i| i as u8 * 7 + 1);
        let mut r = b;
        r.reverse();
        assert_eq!(mem::rev16(b), r);
        let h: [u16; 8] = core::array::from_fn(|i| 0x0102 * (i as u16 + 1));
        let mut r = h;
        r.reverse();
        assert_eq!(mem::rev16x8(h), r);
    }
}
