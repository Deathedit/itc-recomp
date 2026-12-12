//! A guest spin wait that lets other threads run while it waits. On the
//! console each XAudio processing thread had a hardware thread to itself;
//! here they share the host's cores with the command processor and the
//! render thread, and two of them spinning took ~25% of all CPU time on 3
//! cores. `ITC_SPIN_YIELD=0` keeps the guest's own spin.
//!
//! (D3D's fence spin, CBlocker::Check, was tried the same way: no gain on 3
//! cores, ~2% slower on 16.)

use crate::memory::{host, ld8, ld32};
use abi::PpcContext;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

unsafe extern "C-unwind" {
    fn orig_sub_8245A940(ctx: &mut PpcContext);
}

fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !std::env::var("ITC_SPIN_YIELD").is_ok_and(|v| v == "0"))
}

/// Busy-waits a little (the wait is usually short), then yields the core.
struct Backoff(u32);

impl Backoff {
    fn wait(&mut self) {
        if self.0 < 64 {
            self.0 += 1;
            std::hint::spin_loop();
        } else {
            std::thread::yield_now();
        }
    }
}

/// XAudio's rendezvous of its processing threads (in xaudio.lib, unnamed):
/// `(this, word)`. If `this+0x130` is set, the caller sets its byte of the
/// 8-byte `word` (byte = its processor number), then waits until every
/// processor flagged at `this+0x134 + 4n` has set its byte (the last one in
/// clears the word) or someone cleared it. The same, with a backoff.
#[allow(non_snake_case)]
#[unsafe(no_mangle)]
pub unsafe extern "C-unwind" fn sub_8245A940(ctx: &mut PpcContext) {
    let (this, word) = (ctx.r[3] as u32, ctx.r[4] as u32);
    if !on() || word & 7 != 0 {
        return unsafe { orig_sub_8245A940(ctx) };
    }
    unsafe {
        if ld32(this + 0x130) == 0 {
            return;
        }
        let cpu = ld8(ctx.r[13] as u32 + 0x10C) as usize;
        let all = (0..6u32).filter(|&n| ld32(this + 0x134 + 4 * n) != 0).fold(0u64, |m, n| m | 1 << (56 - 8 * n));
        let p = host(word);
        (*(p.add(cpu) as *const AtomicU8)).store(1, Ordering::SeqCst);
        let w = &*(p as *const AtomicU64);
        let mut b = Backoff(0);
        loop {
            let v = u64::from_be(w.load(Ordering::SeqCst));
            if v == 0 {
                return;
            }
            if v == all {
                w.store(0, Ordering::SeqCst);
                return;
            }
            b.wait();
        }
    }
}
