//! Instruction helpers (sj) for generated code. Owned by the recompiler stream:
//! add functions freely; never change PpcContext/V128 layout from here.
//!
//! setjmp/longjmp. A guest function with a `bl setjmp` site is emitted as
//!
//! ```ignore
//! let mut sj = abi::sj::Frame::new();
//! let mut l = 0;
//! loop {
//!     match catch_unwind(|| body(ctx, l, &mut sj)) {
//!         Ok(()) => return,
//!         Err(p) => l = sj.catch(ctx, p), // or resume unwinding
//!     }
//! }
//! ```
//! and the call site as `sj.save(ctx, <label after the call>); ctx.r[3] = 0;`.
//! `longjmp(buf, val)` is `abi::guest_longjmp(buf, val)`, which unwinds with
//! a `LongJmp` payload. The frame that saved `buf` restores the context
//! snapshot taken at setjmp, sets r3 = max(val, 1), and resumes at the label.

#[allow(unused_imports)]
use crate::*;
use std::any::Any;
use std::boxed::Box;
use std::vec::Vec;

struct Save {
    buf: u32,
    label: u32,
    ctx: Box<PpcContext>,
}

/// The setjmp sites of one activation of a guest function.
pub struct Frame {
    saves: Vec<Save>,
}

impl Default for Frame {
    fn default() -> Self {
        Self::new()
    }
}

impl Frame {
    pub fn new() -> Frame {
        Frame { saves: Vec::new() }
    }

    /// `setjmp(r3)` at a call site; `label` is the arm after the call.
    pub fn save(&mut self, ctx: &PpcContext, label: u32) {
        let buf = ctx.r[3] as u32;
        self.saves.retain(|s| s.buf != buf);
        self.saves.push(Save { buf, label, ctx: Box::new(ctx.clone()) });
    }

    /// After the body unwound with `payload`: a `LongJmp` to one of our
    /// buffers restores the context and gives the label to resume at;
    /// anything else keeps unwinding.
    pub fn catch(&mut self, ctx: &mut PpcContext, payload: Box<dyn Any + Send>) -> u32 {
        if let Some(j) = payload.downcast_ref::<LongJmp>() {
            if let Some(s) = self.saves.iter().find(|s| s.buf == j.buf) {
                *ctx = (*s.ctx).clone();
                ctx.r[3] = j.val.max(1) as u64;
                return s.label;
            }
        }
        std::panic::resume_unwind(payload)
    }
}
