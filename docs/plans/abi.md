# The ABI contract (frozen after Step 0)

The recompiler (stream A) and the runtime (stream B) meet only here. Layout changes go through
the coordinator; helper *functions* may be added by stream A in `crates/abi/src/{int,cr,fpu,vmx,sj}.rs`.

## Guest functions
- Every guest function: `#[unsafe(no_mangle)] pub unsafe extern "C-unwind" fn sub_8XXXXXXX(ctx: &mut abi::PpcContext)`
  (8 upper-case hex digits). `abi::GuestFn` is that type.
- Hooks: an address listed in `config/hooks.toml` is emitted as `orig_sub_8XXXXXXX`; the runtime
  defines `sub_8XXXXXXX` (same signature, `#[unsafe(no_mangle)]`) and may call the original via an
  `unsafe extern "C-unwind" { fn orig_sub_8XXXXXXX(ctx: &mut PpcContext); }` declaration.
  Missing/duplicate hook = link error (wanted; there are no weak symbols in Rust).
- Cross-shard direct calls: `unsafe extern "C-unwind" { fn sub_X(ctx: &mut PpcContext); }` blocks,
  resolved by lld at the final link. Shards depend only on `abi`.
- `bl X`: `ctx.lr = <return address>; sub_X(ctx);` — LR is always maintained (hooks and backtraces use it).

## Imports
- Import thunks are **not** emitted as functions. A `bl` to a thunk becomes
  `abi::call_indirect(ctx, 0x8XXXXXXX) // Name`.
- The runtime puts each import's implementation (`abi::guest_import!`) or a logging stub into the
  function table at the thunk address, from `xex::Xex::thunks()`. Data imports: the runtime writes
  the variable's guest address into the import's `slot`.

## Function table / indirect calls
- `abi::FUNC_TABLE_BASE` (host) = `GUEST_BASE + 4 GiB`; one `Option<GuestFn>` per guest word of
  `[TABLE_GUEST_BASE=0x82000000, +TABLE_SPAN=0x01000000)`. Reserved zero = unmapped.
- `abi::call_indirect(ctx, target)`: table lookup, else `abi::unmapped_call` (runtime installs the
  handler with `abi::set_unmapped_handler`).
- The runtime fills the table from the guest crate's `FUNCTIONS`, then the import thunks.

## Guest crate API (`generated/guest-index`, generated; `generated/guest-stub`, hand-written)
```rust
pub const ENTRY_POINT: u32;
pub static FUNCTIONS: &[abi::GuestFunction];   // sorted by addr; every emitted function (keeps them linked)
```
The runtime depends on it as `guest = { package = "guest-stub" | "guest-index", path = ... }`.

## Memory
- `abi::GUEST_BASE = 0x1_0000_0000` (const). Runtime reserves `[GUEST_BASE, FUNC_TABLE_BASE + FUNC_TABLE_SIZE)`
  at that fixed address or exits.
- `abi::mem::{ld8,ld16,ld32,ld64,st*,ldf32,ldf64,stf32,stf64,ldv,stv,host,ptr}`; big-endian, u32 EAs wrap.

## Registers (`abi::PpcContext`, repr(C, align 64))
`r[u64;32], lr, ctr, xer{so,ov,ca}, cr[CrField{lt,gt,eq,so};8], fpscr, reserve_addr, reserve_val,
msr, host (runtime's per-thread pointer), spare[5], f[f64;32], v[V128;128]`.
- `V128` is byte-reversed vs guest memory: host lane i of N = guest element N-1-i.
- FPU: DAZ|FTZ set per guest thread by the runtime; host rounding mode never changed.
- (2026-12-13) Generated functions may keep the registers they use in Rust locals
  (`register_locals` in `config/itc.toml`, default `leaf`: functions without calls;
  `crates/recomp/src/locals.rs`). `ctx` is then up to date only where something else can see it:
  before every call (callee, hook, import, `call_indirect`) and return, with the locals reloaded
  after a call. Hooks see a complete `ctx`; code reading another thread's `ctx` at an arbitrary
  moment (thread dumps) may see stale registers.

## setjmp / longjmp
- `abi::guest_longjmp(buf, val) -> !` unwinds with an `abi::LongJmp { buf, val }` payload.
- A function containing a setjmp site runs its body inside `catch_unwind`; on a `LongJmp` whose
  `buf` matches, it restores the context snapshot taken at setjmp, sets r3 = max(val,1), and
  re-enters at the label after the call (stream A owns the details, helpers in `abi::sj`).
- Hence `panic = "unwind"` everywhere, and `extern "C-unwind"` on every guest function.

## Imports as Rust
```rust
abi::guest_import! { pub fn NtClose(handle: u32) -> u32 { ... } }
abi::guest_import! { pub fn KeDelayExecutionThread(ctx; mode: u32, alertable: bool, timeout: u32) -> u32 { ... } }
```
Integer args r3..r10 then stack (`r1+0x50+8*(i-8)`), floats f1..f13; results to r3 (u: zero-ext,
i: sign-ext) or f1.
