//! Guest threads: a host thread (64 MiB stack) with its own PpcContext and
//! the console's per-thread blocks in guest memory: PCR at r13 (+0 TLS,
//! +0x70 stack base, +0x74 stack limit, +0x100 KTHREAD/TEB, +0x10C cpu),
//! the TLS slots, the TEB (+0x14C thread id), the stack at r1.

use super::dispatch::{self, DObj, DState, Waiter};
use super::objects::{self, KObject};
use crate::memory::{st8, st32};
use abi::PpcContext;
use std::any::Any;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};

pub const PCR_SIZE: u32 = 0xAB0;
pub const TLS_SIZE: u32 = 0x100;
pub const TEB_SIZE: u32 = 0x2E0;
pub const HOST_STACK_SIZE: usize = 64 * 1024 * 1024;

static DEFAULT_STACK: AtomicU32 = AtomicU32::new(0x40000);
static NEXT_ID: AtomicU32 = AtomicU32::new(1);
/// The XEX has raw TLS data to copy into each thread's block: (address, size).
static TLS_RAW: Mutex<(u32, u32)> = Mutex::new((0, 0));
/// Panics other than ExTerminateThread end the process (the binary); tests
/// leave them to propagate.
pub static FATAL_PANICS: AtomicBool = AtomicBool::new(false);

pub fn set_default_stack_size(size: u32) {
    DEFAULT_STACK.store(size.max(0x10000), Ordering::Relaxed);
}

pub fn set_tls_raw(addr: u32, size: u32) {
    *TLS_RAW.lock().unwrap() = (addr, size);
}

/// A user-mode APC: routine(context, arg1, arg2), run at the thread's next
/// alertable wait (I/O completion routines, timer APCs).
#[derive(Clone, Copy, Debug)]
pub struct Apc {
    pub routine: u32,
    pub context: u32,
    pub arg1: u32,
    pub arg2: u32,
}

/// ExTerminateThread's unwinding payload; caught at the thread's start.
pub struct GuestThreadExit(pub u32);

pub struct GuestThread {
    pub id: u32,
    pub name: Mutex<String>,
    pub d: DObj,
    pub entry: u32,
    pub start_r3: u32,
    pub start_r4: u32,
    pub stack_size: u32,
    pub exit_code: AtomicU32,
    pub suspend_count: AtomicI32,
    pub suspend_warned: std::sync::atomic::AtomicBool,
    pub priority: AtomicI32,
    pub affinity: AtomicU32,
    /// The KTHREAD/TEB block (guest address); never freed, so a pointer to
    /// it stays a thread.
    pub kthread: u32,
    /// The running context (null when not on a guest context).
    pub ctx: AtomicPtr<PpcContext>,
    pub waiter: Arc<Waiter>,
    apcs: Mutex<VecDeque<Apc>>,
    apc_count: AtomicU32,
    pub is_guest: bool,
}

impl KObject for GuestThread {
    fn dobj(&self) -> Option<&DObj> {
        Some(&self.d)
    }
    fn type_name(&self) -> &'static str {
        "thread"
    }
    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

impl GuestThread {
    fn new(entry: u32, r3: u32, r4: u32, stack_size: u32, name: String, is_guest: bool) -> Arc<GuestThread> {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let kthread = if crate::memory::is_initialized() { crate::heap::alloc(TEB_SIZE) } else { 0 };
        if kthread != 0 {
            unsafe {
                st8(kthread, 6); // dispatcher type: thread
                st32(kthread + 0x14C, id);
            }
        }
        let t = Arc::new(GuestThread {
            id,
            name: Mutex::new(name),
            d: DObj::new(DState::Thread { finished: false }),
            entry,
            start_r3: r3,
            start_r4: r4,
            stack_size,
            exit_code: AtomicU32::new(0),
            suspend_count: AtomicI32::new(0),
            suspend_warned: std::sync::atomic::AtomicBool::new(false),
            priority: AtomicI32::new(0),
            affinity: AtomicU32::new(0x3F),
            kthread,
            ctx: AtomicPtr::new(std::ptr::null_mut()),
            waiter: Waiter::new(),
            apcs: Mutex::new(VecDeque::new()),
            apc_count: AtomicU32::new(0),
            is_guest,
        });
        if kthread != 0 {
            objects::register_guest_address(&(t.clone() as Arc<dyn KObject>), kthread);
        }
        THREADS.lock().unwrap().push(Arc::downgrade(&t));
        t
    }

    pub fn has_apcs(&self) -> bool {
        self.apc_count.load(Ordering::Acquire) != 0
    }

    pub fn finished(&self) -> bool {
        matches!(self.d.snapshot(), DState::Thread { finished: true })
    }

    /// Queues an APC and wakes the thread if it's waiting.
    pub fn queue_apc(&self, apc: Apc) {
        self.apcs.lock().unwrap().push_back(apc);
        self.apc_count.fetch_add(1, Ordering::Release);
        let mut g = dispatch::lock();
        dispatch::wake(&mut g, &self.waiter);
    }

    fn pop_apc(&self) -> Option<Apc> {
        let a = self.apcs.lock().unwrap().pop_front();
        if a.is_some() {
            self.apc_count.fetch_sub(1, Ordering::Release);
        }
        a
    }

    pub fn display_name(&self) -> String {
        self.name.lock().unwrap().clone()
    }
}

static THREADS: Mutex<Vec<Weak<GuestThread>>> = Mutex::new(Vec::new());

thread_local! {
    static CURRENT: RefCell<Option<Arc<GuestThread>>> = const { RefCell::new(None) };
}

/// The calling thread's object (made on first use for host threads that
/// wait or take locks: the main thread, tests).
pub fn current() -> Arc<GuestThread> {
    CURRENT.with(|c| {
        c.borrow_mut()
            .get_or_insert_with(|| {
                let name = std::thread::current().name().unwrap_or("host").to_string();
                GuestThread::new(0, 0, 0, 0, name, false)
            })
            .clone()
    })
}

pub fn current_id() -> u32 {
    current().id
}

/// The guest thread id for log lines, without making one.
pub fn current_id_if_any() -> Option<u32> {
    CURRENT.try_with(|c| c.borrow().as_ref().map(|t| t.id)).ok().flatten()
}

/// The current guest thread's context, if any (for signal handlers; racy).
pub fn current_ctx_if_any() -> *mut abi::PpcContext {
    CURRENT
        .try_with(|c| c.try_borrow().ok().and_then(|b| b.as_ref().map(|t| t.ctx.load(Ordering::Acquire))))
        .ok()
        .flatten()
        .unwrap_or(core::ptr::null_mut())
}

fn set_current(t: Arc<GuestThread>) {
    CURRENT.with(|c| *c.borrow_mut() = Some(t));
}

pub fn all_threads() -> Vec<Arc<GuestThread>> {
    let mut v = THREADS.lock().unwrap();
    v.retain(|w| w.strong_count() > 0);
    v.iter().filter_map(|w| w.upgrade()).collect()
}

/// The processor number a thread reports (PCR+0x10C): the lowest of its
/// affinity mask's hardware threads, or `id % 6` without one. XAudio's
/// workers (one created per hardware thread, ExCreateThread flags >> 24)
/// meet at a spin barrier indexed by it.
pub fn processor_of(affinity: u32, id: u32) -> u8 {
    let mask = affinity & 0x3F;
    if mask != 0 && mask != 0x3F { mask.trailing_zeros() as u8 } else { (id % 6) as u8 }
}

/// A thread's affinity changed: its processor number follows.
pub fn set_affinity(t: &GuestThread, affinity: u32) -> u32 {
    let prev = t.affinity.swap(affinity, Ordering::Relaxed);
    let ctx = t.ctx.load(Ordering::Acquire);
    if !ctx.is_null() {
        let pcr = unsafe { (*ctx).r[13] } as u32;
        if pcr != 0 {
            unsafe { st8(pcr + 0x10C, processor_of(affinity, t.id)) };
        }
    }
    prev
}

/// Runs `body` on the calling host thread with a guest context: PCR, TLS
/// and stack in guest memory, r1/r13 set, DAZ|FTZ on. Returns the exit code
/// (`body`'s result, or ExTerminateThread's).
pub fn run_on_guest_context(stack_size: u32, body: impl FnOnce(&mut PpcContext) -> u32) -> u32 {
    let me = current();
    crate::platform::set_guest_fpu_flags();
    let stack = if stack_size == 0 {
        DEFAULT_STACK.load(Ordering::Relaxed)
    } else {
        stack_size.max(DEFAULT_STACK.load(Ordering::Relaxed))
    };
    let stack = (stack + 0xFFF) & !0xFFF;
    let total = PCR_SIZE + TLS_SIZE + stack;
    let block = crate::heap::user().alloc(total, 0x1000);
    assert!(block != 0, "no guest memory for thread {}'s stack ({total:#x} bytes)", me.id);
    let pcr = block;
    let tls = pcr + PCR_SIZE;
    let stack_top = block + total;
    let teb = if me.kthread != 0 { me.kthread } else { crate::heap::alloc(TEB_SIZE) };
    unsafe {
        st32(pcr, tls);
        st32(pcr + 0x70, stack_top);
        st32(pcr + 0x74, stack_top - stack);
        st32(pcr + 0x100, teb);
        st8(pcr + 0x10C, processor_of(me.affinity.load(Ordering::Relaxed), me.id));
        let (raw, raw_size) = *TLS_RAW.lock().unwrap();
        if raw_size != 0 {
            std::ptr::copy_nonoverlapping(crate::memory::host(raw), crate::memory::host(tls), raw_size.min(TLS_SIZE) as usize);
        } else {
            // A slot the CRT expects set when there's no raw TLS data.
            st32(tls + 0x10, 0xFFFF_FFFF);
        }
        st32(teb + 0x14C, me.id);
    }
    let mut ctx = Box::new(PpcContext::default());
    // A first frame with a null back chain, so walks stop there.
    ctx.r[1] = (stack_top - 0x80) as u64;
    unsafe { st32(stack_top - 0x80, 0) };
    ctx.r[13] = pcr as u64;
    ctx.host = Arc::as_ptr(&me) as *mut core::ffi::c_void;
    me.ctx.store(&mut *ctx, Ordering::Release);

    let r = std::panic::catch_unwind(AssertUnwindSafe(|| body(&mut ctx)));
    me.ctx.store(std::ptr::null_mut(), Ordering::Release);
    crate::heap::user().free(block);
    match r {
        Ok(code) => code,
        Err(payload) => match payload.downcast::<GuestThreadExit>() {
            Ok(exit) => exit.0,
            Err(payload) => {
                let msg = panic_message(&*payload);
                tracing::error!("[thread] guest thread {} panicked: {msg}", me.id);
                if FATAL_PANICS.load(Ordering::Relaxed) {
                    crate::debug::dump_threads("panic");
                    crate::log::flush();
                    crate::platform::exit_now(101);
                }
                std::panic::resume_unwind(payload)
            }
        },
    }
}

pub fn panic_message(p: &(dyn Any + Send)) -> String {
    if let Some(s) = p.downcast_ref::<&str>() {
        s.to_string()
    } else if let Some(s) = p.downcast_ref::<String>() {
        s.clone()
    } else if let Some(j) = p.downcast_ref::<abi::LongJmp>() {
        format!("an uncaught longjmp {j:?}")
    } else {
        "(non-string payload)".to_string()
    }
}

/// Calls a guest function with arguments in r3.. and returns r3.
pub fn call_guest(ctx: &mut PpcContext, function: u32, args: &[u64]) -> u64 {
    for (i, a) in args.iter().enumerate() {
        ctx.r[3 + i] = *a;
    }
    unsafe { abi::call_indirect(ctx, function) };
    ctx.r[3]
}

fn finish(t: &GuestThread, code: u32) {
    t.exit_code.store(code, Ordering::Release);
    let mut g = dispatch::lock();
    t.d.update(&mut g, |s| *s = DState::Thread { finished: true });
}

/// Starts a guest thread at `entry(r3, r4)` on a new host thread.
pub fn spawn_guest(entry: u32, r3: u32, r4: u32, stack_size: u32, suspended: bool) -> std::io::Result<Arc<GuestThread>> {
    let t = GuestThread::new(entry, r3, r4, stack_size, format!("guest {entry:08X}"), true);
    *t.name.lock().unwrap() = format!("guest {} ({entry:08X})", t.id);
    t.suspend_count.store(suspended as i32, Ordering::Relaxed);
    let t2 = t.clone();
    std::thread::Builder::new()
        .name(format!("guest-{}", t.id))
        .stack_size(HOST_STACK_SIZE)
        .spawn(move || {
            set_current(t2.clone());
            {
                let mut g = dispatch::lock();
                while t2.suspend_count.load(Ordering::Acquire) > 0 {
                    dispatch::block(&mut g, None);
                }
            }
            tracing::info!("[thread] guest thread {} starts at {entry:08X} ({r3:08X}, {r4:08X})", t2.id);
            let code = run_on_guest_context(t2.stack_size, |ctx| {
                ctx.lr = 0;
                call_guest(ctx, t2.entry, &[t2.start_r3 as u64, t2.start_r4 as u64]) as u32
            });
            finish(&t2, code);
            tracing::info!("[thread] guest thread {} (entry {entry:08X}) exited with {code:#x}", t2.id);
        })?;
    Ok(t)
}

/// A host thread with a guest context of its own, for host code that calls
/// into the game (the GPU's interrupts).
pub fn spawn_host_guest(name: &str, body: impl FnOnce(&mut PpcContext) + Send + 'static) -> Arc<GuestThread> {
    let t = GuestThread::new(0, 0, 0, 0, name.to_string(), true);
    let t2 = t.clone();
    std::thread::Builder::new()
        .name(name.to_string())
        .stack_size(HOST_STACK_SIZE)
        .spawn(move || {
            set_current(t2.clone());
            tracing::info!("[thread] {} is guest thread {}", t2.display_name(), t2.id);
            let code = run_on_guest_context(0, |ctx| {
                body(ctx);
                0
            });
            finish(&t2, code);
        })
        .expect("can't start a host thread");
    t
}

/// Runs a guest function on the calling host thread as a guest thread (the
/// main thread's entry point). Returns its exit code.
pub fn run_as_guest(name: &str, entry: u32, r3: u32, r4: u32, stack_size: u32) -> u32 {
    let me = current();
    *me.name.lock().unwrap() = name.to_string();
    let code = run_on_guest_context(stack_size, |ctx| {
        ctx.lr = 0;
        call_guest(ctx, entry, &[r3 as u64, r4 as u64]) as u32
    });
    finish(&me, code);
    code
}

/// Resumes a thread; returns the previous suspend count.
pub fn resume(t: &GuestThread) -> i32 {
    let mut g = dispatch::lock();
    let prev = t.suspend_count.load(Ordering::Acquire);
    if prev > 0 {
        t.suspend_count.store(prev - 1, Ordering::Release);
    }
    dispatch::wake(&mut g, &t.waiter);
    prev
}

/// Runs the calling thread's pending APCs on a copy of its registers below
/// the current frame. True if there were any.
pub fn deliver_apcs(ctx: &mut PpcContext) -> bool {
    let me = current();
    let mut any = false;
    while let Some(apc) = me.pop_apc() {
        any = true;
        let saved = ctx.clone();
        ctx.r[1] = (ctx.r[1].wrapping_sub(0x200)) & !0xF;
        call_guest(ctx, apc.routine, &[apc.context as u64, apc.arg1 as u64, apc.arg2 as u64]);
        *ctx = saved;
    }
    any
}

/// Exits the calling guest thread (ExTerminateThread).
pub fn exit_current(code: u32) -> ! {
    std::panic::resume_unwind(Box::new(GuestThreadExit(code)))
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn setup() {
        crate::memory::init().unwrap();
        crate::runtime::init_function_table();
    }

    #[test]
    fn guest_context_blocks() {
        setup();
        let (pcr, r1, mx) = std::thread::spawn(|| {
            let mut out = (0, 0, 0);
            run_on_guest_context(0x10000, |ctx| {
                out = (ctx.r[13] as u32, ctx.r[1] as u32, crate::platform::mxcsr());
                0
            });
            out
        })
        .join()
        .unwrap();
        assert_eq!(mx & 0x8040, 0x8040, "DAZ|FTZ");
        // The block is freed now, but its words were written; check layout
        // on a fresh one instead.
        assert!(pcr >= 0x0010_0000 && r1 > pcr);
        let t = std::thread::spawn(|| {
            run_on_guest_context(0x10000, |ctx| unsafe {
                let pcr = ctx.r[13] as u32;
                let tls = abi::mem::ld32(pcr);
                assert_eq!(tls, pcr + PCR_SIZE);
                assert_eq!(abi::mem::ld32(tls + 0x10), 0xFFFF_FFFF);
                let top = abi::mem::ld32(pcr + 0x70);
                assert_eq!(top - abi::mem::ld32(pcr + 0x74), 0x40000.max(0x10000));
                assert!(ctx.r[1] as u32 <= top && ctx.r[1] as u32 > top - 0x1000);
                let teb = abi::mem::ld32(pcr + 0x100);
                assert_eq!(abi::mem::ld32(teb + 0x14C), current_id());
                0
            })
        });
        assert_eq!(t.join().unwrap(), 0);
    }

    #[test]
    fn exit_unwinds_to_start() {
        setup();
        let code = std::thread::spawn(|| run_on_guest_context(0, |_| exit_current(0x55))).join().unwrap();
        assert_eq!(code, 0x55);
    }
}
