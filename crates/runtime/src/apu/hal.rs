//! XAudio's XMA HAL (xaudio.lib, 0x8245C538-0x8245D610): the six functions
//! that talked to the XMA decoder's registers, as Rust that calls the
//! decoder (`xma`) directly (`config/hooks.toml`). No guest code touches
//! the register page any more.
//!
//! They work on a playback object (one per XMA source voice):
//! - `+0`: how many contexts (one per channel pair), `+8`: their records;
//! - `+4`: flags. `LOCKED`: the contexts were locked; `COPIED`: they're
//!   copied into the records, the voice may change the copies; `CREATED`.
//!
//! A record (0x60 bytes): a copy of the context's first 48 bytes at `+0`,
//! the context's address at `+0x40`, the output buffer at `+0x44`, the
//! context's number at `+0x50` (a halfword), and input bookkeeping at
//! `+0x54` / `+0x58`.
//!
//! The lock and kick protocol is the hardware's: lock, wait until the
//! decoder isn't on any of the voice's contexts, copy them out, change
//! them, copy them back, kick.

use super::xma;
use crate::kernel::thread::call_guest;
use crate::memory::{self, ld32, st16, st32};
use abi::PpcContext;
use std::time::{Duration, Instant};

const LOCKED: u32 = 0x1_0000;
const COPIED: u32 = 0x2_0000;
const CREATED: u32 = 0x4_0000;
const RECORD: u32 = 0x60;
/// The bytes of a context a record holds (three vector loads).
const COPY: u32 = 0x30;

/// The HAL's global: the context array's physical address.
const ARRAY_PHYSICAL: u32 = 0x8295_4F0C;
const SLEEP: u32 = 0x8229_5500;
const XMA_PLAYBACK_FLUSH_DATA: u32 = 0x8245_CE98;
/// How long the lock waits for the decoder before it resets it (an eighth
/// of the timebase frequency).
const LOCK_TIMEOUT: Duration = Duration::from_millis(125);

struct Playback(u32);

impl Playback {
    fn count(&self) -> u32 {
        unsafe { ld32(self.0) }
    }
    fn flags(&self) -> u32 {
        unsafe { ld32(self.0 + 4) }
    }
    fn set_flags(&self, f: u32) {
        unsafe { st32(self.0 + 4, f) }
    }
    fn record(&self, i: u32) -> u32 {
        unsafe { ld32(self.0 + 8) }.wrapping_add(i * RECORD)
    }
    fn records(&self) -> impl Iterator<Item = u32> + '_ {
        (0..self.count()).map(|i| self.record(i))
    }
}

fn context_number(record: u32) -> u32 {
    unsafe { memory::ld16(record + 0x50) as u32 }
}

/// 48 bytes, as the HAL's vector loads and stores move them (16-byte
/// aligned addresses).
fn copy(from: u32, to: u32) {
    let (from, to) = (from & !15, to & !15);
    unsafe { std::ptr::copy(memory::host(from), memory::host(to), COPY as usize) };
}

/// The HAL's start: reads the context array's address.
#[allow(non_snake_case)]
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn sub_8245C638(_ctx: &mut PpcContext) {
    unsafe { st32(ARRAY_PHYSICAL, memory::physical(xma::array())) };
}

/// Creates the voice's missing contexts and clears them. The status of the
/// last creation (a failure returns at once, without `CREATED`).
#[allow(non_snake_case)]
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn sub_8245D138(ctx: &mut PpcContext) {
    let p = Playback(ctx.r[3] as u32);
    let mut status = 0u32;
    for i in 0..p.count() {
        let record = p.record(i);
        if unsafe { ld32(record + 0x40) } != 0 {
            continue;
        }
        let address = xma::create_context();
        unsafe { st32(record + 0x40, address) };
        status = if address != 0 { 0 } else { 0xC000_0017 };
        if (status as i32) < 0 {
            ctx.r[3] = status as u64;
            return;
        }
        let base = unsafe { ld32(ARRAY_PHYSICAL) };
        let n = ((memory::physical(address).wrapping_sub(base) as i32) >> 6) as u32 & 0xFFFF;
        unsafe { st16(record + 0x50, n as u16) };
        xma::clear(n);
    }
    p.set_flags(p.flags() | CREATED);
    ctx.r[3] = status as u64;
}

/// Lock: stops the decoder on the voice's contexts (unless they're already
/// locked or copied out).
#[allow(non_snake_case)]
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn sub_8245D208(ctx: &mut PpcContext) {
    let p = Playback(ctx.r[3] as u32);
    if p.flags() & (LOCKED | COPIED) == 0 {
        for record in p.records() {
            xma::lock(context_number(record));
        }
    }
    p.set_flags(p.flags() | LOCKED);
    ctx.r[3] = 0;
}

/// After a lock: false while the decoder is on one of the voice's
/// contexts; else copies them into the records (once) and returns true.
fn take_contexts(p: &Playback) -> bool {
    if p.flags() & COPIED != 0 {
        return true;
    }
    let current = xma::current() ^ 0x200;
    if p.records().any(|r| context_number(r) == current) {
        return false;
    }
    for record in p.records() {
        copy(unsafe { ld32(record + 0x40) }, record);
        unsafe {
            let valid = ld32(record) >> 20 & 3;
            // An input buffer that isn't valid: no packets, no address.
            if valid & 1 == 0 {
                st32(record + 0x14, 0);
                st32(record, ld32(record) & 0xFFFF_F000);
                st32(record + 0x54, 0);
            }
            if valid & 2 == 0 {
                st32(record + 0x18, 0);
                st32(record + 4, ld32(record + 4) & 0xFFFF_F000);
                st32(record + 0x58, 0);
            }
            // Neither: back to the first buffer.
            if valid == 0 {
                st32(record + 0x10, ld32(record + 0x10) & 0x7FFF_FFFF);
            }
        }
    }
    p.set_flags(p.flags() | COPIED);
    true
}

#[allow(non_snake_case)]
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn sub_8245D350(ctx: &mut PpcContext) {
    ctx.r[3] = take_contexts(&Playback(ctx.r[3] as u32)) as u64;
}

/// Waits for `take_contexts`. True (1) if the decoder had to be reset.
#[allow(non_snake_case)]
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn sub_8245D288(ctx: &mut PpcContext) {
    let object = ctx.r[3] as u32;
    let p = Playback(object);
    let start = Instant::now();
    let mut spins = 0u32;
    while !take_contexts(&p) {
        if start.elapsed() > LOCK_TIMEOUT {
            // The HAL's way out: the decoder is reset and the voice's
            // queued data dropped.
            tracing::warn!("[xma] a voice's contexts stayed busy for {} ms: reset", LOCK_TIMEOUT.as_millis());
            call_guest(ctx, SLEEP, &[1000]);
            xma::reset();
            take_contexts(&p);
            for i in 0..p.count() {
                call_guest(ctx, XMA_PLAYBACK_FLUSH_DATA, &[object as u64, i as u64]);
            }
            ctx.r[3] = 1;
            return;
        }
        if spins < 64 {
            spins += 1;
            std::hint::spin_loop();
        } else {
            std::thread::yield_now();
        }
    }
    ctx.r[3] = 0;
}

/// Kick: copies changed records back into their contexts, then starts the
/// decoder on them.
#[allow(non_snake_case)]
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn sub_8245D4D0(ctx: &mut PpcContext) {
    let p = Playback(ctx.r[3] as u32);
    // (The guest flushes the output buffers from its data cache here.)
    if p.flags() & COPIED != 0 {
        for record in p.records() {
            copy(record, unsafe { ld32(record + 0x40) });
        }
    }
    for record in p.records() {
        xma::kick(context_number(record));
    }
    p.set_flags(p.flags() & !(LOCKED | COPIED));
    ctx.r[3] = 0;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A voice of two contexts through create, lock, copy out, change and
    /// kick, as XAudio drives them.
    #[test]
    fn create_lock_copy_kick() {
        memory::init().unwrap();
        // Plain guest memory, physical = virtual below 0x20000000.
        xma::init_for_test(0x1E80_0000);
        let (object, records) = (0x1E90_0000u32, 0x1E90_0100u32);
        memory::zero(object, 0x400);
        unsafe {
            st32(object, 2);
            st32(object + 8, records);
        }
        let mut ctx = PpcContext::default();
        let call = |ctx: &mut PpcContext, f: unsafe extern "C-unwind" fn(&mut PpcContext)| {
            ctx.r[3] = object as u64;
            unsafe { f(ctx) };
            ctx.r[3] as u32
        };
        call(&mut ctx, sub_8245C638);
        assert_eq!(unsafe { ld32(ARRAY_PHYSICAL) }, memory::physical(xma::array()));

        assert_eq!(call(&mut ctx, sub_8245D138), 0);
        let p = Playback(object);
        assert_eq!(p.flags(), CREATED);
        let contexts: Vec<(u32, u32)> = p.records().map(|r| (unsafe { ld32(r + 0x40) }, context_number(r))).collect();
        for &(address, n) in &contexts {
            assert_eq!(address, xma::array() + n * xma::CONTEXT_SIZE);
            assert!(xma::cleared(n));
        }
        let (first, n0) = contexts[0];

        // The decoder ran the first context: input 0 valid, input 1 not.
        unsafe {
            st32(first, 1 << 20 | 5);
            st32(first + 4, 7);
            st32(first + 0x10, 0x8000_0000);
            st32(first + 0x14, 0x1234_0000);
            st32(first + 0x18, 0x5678_0000);
        }
        xma::kick(n0);
        assert_eq!(call(&mut ctx, sub_8245D208), 0);
        assert!(!xma::enabled(n0));
        assert_eq!(p.flags(), CREATED | LOCKED);

        // Still on it: not copied yet.
        xma::set_current(0x200 | n0);
        assert_eq!(call(&mut ctx, sub_8245D350), 0);
        xma::set_current(0);
        assert_eq!(call(&mut ctx, sub_8245D288), 0);
        assert_eq!(p.flags(), CREATED | LOCKED | COPIED);
        let r = p.record(0);
        unsafe {
            assert_eq!(ld32(r), 1 << 20 | 5);
            assert_eq!(ld32(r + 4), 0, "input 1 isn't valid: no packets");
            assert_eq!(ld32(r + 0x10), 0x8000_0000, "an input is valid: the buffer stays");
            assert_eq!(ld32(r + 0x14), 0x1234_0000);
            assert_eq!(ld32(r + 0x18), 0, "input 1 isn't valid: no address");
            st32(r + 0x24, 0xABCD);
        }

        assert_eq!(call(&mut ctx, sub_8245D4D0), 0);
        assert_eq!(unsafe { ld32(first + 0x24) }, 0xABCD);
        assert_eq!(unsafe { ld32(first + 0x18) }, 0);
        for &(_, n) in &contexts {
            assert!(xma::enabled(n));
        }
        assert_eq!(p.flags(), CREATED);
        for &(address, _) in &contexts {
            xma::release_context(address);
        }
    }
}
