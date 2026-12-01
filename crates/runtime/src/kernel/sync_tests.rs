//! R3: events, semaphores, mutants, timers, waits with timeouts, spin
//! locks, TLS, APCs, threads, through the imports as the guest calls them.

use super::status;
use super::sync::*;
use super::timer::*;
use crate::memory::{ld32, st8, st32};
use crate::{heap, runtime};
use abi::{GuestFn, PpcContext, guest_import};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

fn call(f: GuestFn, args: &[u64]) -> u64 {
    let mut ctx = PpcContext::default();
    for (i, a) in args.iter().enumerate() {
        ctx.r[3 + i] = *a;
    }
    unsafe { f(&mut ctx) };
    ctx.r[3]
}

/// A guest LARGE_INTEGER holding a relative timeout of `ms`.
fn timeout_ms(ms: i64) -> u64 {
    let p = heap::alloc(8);
    unsafe { abi::mem::st64(p, (-ms * 10_000) as u64) };
    p as u64
}

fn new_event(manual: bool, initial: bool) -> u32 {
    let hp = heap::alloc(4);
    assert_eq!(call(NtCreateEvent, &[hp as u64, 0, (!manual) as u64, initial as u64]), 0);
    unsafe { ld32(hp) }
}

/// A KEVENT set up in guest memory as KeInitializeEvent (inlined) would.
fn guest_event(manual: bool, signaled: bool) -> u32 {
    let e = heap::alloc(0x10);
    unsafe {
        st8(e, if manual { 0 } else { 1 });
        st32(e + 4, signaled as u32);
        st32(e + 8, e + 8);
        st32(e + 0xC, e + 8);
    }
    e
}

#[test]
fn manual_event() {
    runtime::test_init();
    let h = new_event(true, false);
    let waiter = std::thread::spawn(move || call(NtWaitForSingleObjectEx, &[h as u64, 0, 0, 0]));
    std::thread::sleep(Duration::from_millis(20));
    assert!(!waiter.is_finished(), "blocks until set");
    let prev = heap::alloc(4);
    assert_eq!(call(NtSetEvent, &[h as u64, prev as u64]), 0);
    assert_eq!(unsafe { ld32(prev) }, 0);
    assert_eq!(waiter.join().unwrap(), 0);
    assert_eq!(call(NtWaitForSingleObjectEx, &[h as u64, 0, 0, timeout_ms(10)]), 0, "stays signaled");
    assert_eq!(call(NtClearEvent, &[h as u64]), 0);
    let t = Instant::now();
    assert_eq!(call(NtWaitForSingleObjectEx, &[h as u64, 0, 0, timeout_ms(30)]), status::TIMEOUT as u64);
    assert!(t.elapsed() >= Duration::from_millis(25));
    assert_eq!(call(NtClose, &[h as u64]), 0);
    assert_eq!(call(NtClose, &[h as u64]), status::INVALID_HANDLE as u64);
}

#[test]
fn auto_event_wakes_one() {
    runtime::test_init();
    let h = new_event(false, false);
    let woke = std::sync::Arc::new(AtomicU32::new(0));
    let ws: Vec<_> = (0..2)
        .map(|_| {
            let woke = woke.clone();
            std::thread::spawn(move || {
                if call(NtWaitForSingleObjectEx, &[h as u64, 0, 0, timeout_ms(150)]) == 0 {
                    woke.fetch_add(1, Ordering::SeqCst);
                }
            })
        })
        .collect();
    std::thread::sleep(Duration::from_millis(20));
    call(NtSetEvent, &[h as u64, 0]);
    for w in ws {
        w.join().unwrap();
    }
    assert_eq!(woke.load(Ordering::SeqCst), 1, "a synchronization event releases one waiter");
    // KeSetEvent/KeResetEvent on a guest KEVENT.
    let e = guest_event(false, false);
    assert_eq!(call(KeSetEvent, &[e as u64, 0, 0]), 0);
    assert_eq!(call(KeSetEvent, &[e as u64, 0, 0]), 1, "previous state");
    assert_eq!(call(KeWaitForSingleObject, &[e as u64, 0, 0, 0, timeout_ms(10)]), 0);
    assert_eq!(call(KeWaitForSingleObject, &[e as u64, 0, 0, 0, timeout_ms(10)]), status::TIMEOUT as u64);
}

#[test]
fn guest_event_reinitialised_is_new() {
    runtime::test_init();
    let e = guest_event(true, true);
    assert_eq!(call(KeWaitForSingleObject, &[e as u64, 0, 0, 0, timeout_ms(5)]), 0);
    // The memory set up again as a non-signaled event: a new host object.
    unsafe {
        st32(e + 4, 0);
        st32(e + 0xC, e + 8);
    }
    assert_eq!(call(KeWaitForSingleObject, &[e as u64, 0, 0, 0, timeout_ms(5)]), status::TIMEOUT as u64);
}

#[test]
fn semaphores() {
    runtime::test_init();
    let s = heap::alloc(0x14);
    call(KeInitializeSemaphore, &[s as u64, 2, 3]);
    let w = |ms| call(KeWaitForSingleObject, &[s as u64, 0, 0, 0, timeout_ms(ms)]);
    assert_eq!(w(5), 0);
    assert_eq!(w(5), 0);
    assert_eq!(w(5), status::TIMEOUT as u64);
    let waiter = std::thread::spawn(move || call(KeWaitForSingleObject, &[s as u64, 0, 0, 0, 0]));
    std::thread::sleep(Duration::from_millis(10));
    assert_eq!(call(KeReleaseSemaphore, &[s as u64, 1, 1, 0]), 0, "previous count");
    assert_eq!(waiter.join().unwrap(), 0);
    assert_eq!(call(KeReleaseSemaphore, &[s as u64, 1, 3, 0]), 0);
    // Past the limit: refused (the count stays 3).
    call(KeReleaseSemaphore, &[s as u64, 1, 1, 0]);
    assert_eq!(w(5), 0);
    assert_eq!(w(5), 0);
    assert_eq!(w(5), 0);
    assert_eq!(w(5), status::TIMEOUT as u64);
}

#[test]
fn mutants_are_owned() {
    runtime::test_init();
    let m = heap::alloc(0x20);
    unsafe {
        st8(m, 2);
        st32(m + 4, 1);
    }
    assert_eq!(call(KeWaitForSingleObject, &[m as u64, 0, 0, 0, timeout_ms(5)]), 0);
    assert_eq!(call(KeWaitForSingleObject, &[m as u64, 0, 0, 0, timeout_ms(5)]), 0, "recursive");
    let other = std::thread::spawn(move || call(KeWaitForSingleObject, &[m as u64, 0, 0, 0, timeout_ms(20)]));
    assert_eq!(other.join().unwrap(), status::TIMEOUT as u64, "owned by another thread");
    let o = super::objects::guest_object(m);
    assert_eq!(release_mutant(o.dobj().unwrap()), Ok(2));
    assert_eq!(release_mutant(o.dobj().unwrap()), Ok(1));
    let other = std::thread::spawn(move || call(KeWaitForSingleObject, &[m as u64, 0, 0, 0, timeout_ms(20)]));
    assert_eq!(other.join().unwrap(), 0, "free again");
}

#[test]
fn wait_multiple() {
    runtime::test_init();
    let a = guest_event(false, false);
    let b = guest_event(false, false);
    let list = heap::alloc(8);
    unsafe {
        st32(list, a);
        st32(list + 4, b);
    }
    let wait = |ty: u64, ms| call(KeWaitForMultipleObjects, &[2, list as u64, ty, 0, 0, 0, timeout_ms(ms), 0]);
    let waiter = std::thread::spawn(move || call(KeWaitForMultipleObjects, &[2, list as u64, 1, 0, 0, 0, 0, 0]));
    std::thread::sleep(Duration::from_millis(10));
    call(KeSetEvent, &[b as u64, 0, 0]);
    assert_eq!(waiter.join().unwrap(), 1, "wait any: index of the signaled one");
    call(KeSetEvent, &[a as u64, 0, 0]);
    assert_eq!(wait(0, 10), status::TIMEOUT as u64, "wait all: b isn't set");
    call(KeSetEvent, &[b as u64, 0, 0]);
    assert_eq!(wait(0, 10), 0, "wait all");
    assert_eq!(wait(1, 10), status::TIMEOUT as u64, "both auto-reset by the wait-all");
}

#[test]
fn timers() {
    runtime::test_init();
    let hp = heap::alloc(4);
    assert_eq!(call(NtCreateTimer, &[hp as u64, 0, 1]), 0);
    let h = unsafe { ld32(hp) };
    let t = Instant::now();
    assert_eq!(call(NtSetTimerEx, &[h as u64, timeout_ms(30), 0, 0, 0, 0, 0, 0]), 0);
    assert_eq!(call(NtWaitForSingleObjectEx, &[h as u64, 0, 0, timeout_ms(1000)]), 0);
    let e = t.elapsed();
    assert!(e >= Duration::from_millis(28) && e < Duration::from_millis(500), "{e:?}");
    assert_eq!(call(NtWaitForSingleObjectEx, &[h as u64, 0, 0, timeout_ms(50)]), status::TIMEOUT as u64, "fired once, auto-reset");
    // Periodic, then cancelled.
    call(NtSetTimerEx, &[h as u64, timeout_ms(10), 0, 0, 0, 0, 10, 0]);
    for _ in 0..3 {
        assert_eq!(call(NtWaitForSingleObjectEx, &[h as u64, 0, 0, timeout_ms(500)]), 0);
    }
    assert_eq!(call(NtCancelTimer, &[h as u64, 0]), 0);
    std::thread::sleep(Duration::from_millis(15));
    let _ = call(NtWaitForSingleObjectEx, &[h as u64, 0, 0, timeout_ms(1)]);
    assert_eq!(call(NtWaitForSingleObjectEx, &[h as u64, 0, 0, timeout_ms(40)]), status::TIMEOUT as u64, "cancelled");
}

static APC_HITS: AtomicU32 = AtomicU32::new(0);
static APC_CONTEXT: AtomicU32 = AtomicU32::new(0);
guest_import! {
    fn TestApcRoutine(context: u32, a1: u32, a2: u32) {
        APC_HITS.fetch_add(1, Ordering::SeqCst);
        APC_CONTEXT.store(context, Ordering::SeqCst);
    }
}
const APC_ROUTINE: u32 = 0x82FF_FF00;

#[test]
fn timer_apc_runs_in_alertable_wait() {
    runtime::test_init();
    unsafe { *abi::table_slot(APC_ROUTINE).unwrap() = Some(TestApcRoutine) };
    let r = std::thread::spawn(|| {
        super::thread::run_on_guest_context(0, |ctx| {
            let hp = heap::alloc(4);
            call(NtCreateTimer, &[hp as u64, 0, 0]);
            let h = unsafe { ld32(hp) };
            call(NtSetTimerEx, &[h as u64, timeout_ms(10), APC_ROUTINE as u64, 1, 0xC0FFEE, 0, 0, 0]);
            // A non-alertable sleep doesn't run it.
            ctx.r[3] = 0;
            ctx.r[4] = 0;
            ctx.r[5] = timeout_ms(30);
            unsafe { KeDelayExecutionThread(ctx) };
            assert_eq!(APC_HITS.load(Ordering::SeqCst), 0);
            let r1 = ctx.r[1];
            let t = Instant::now();
            ctx.r[3] = 0;
            ctx.r[4] = 1;
            ctx.r[5] = timeout_ms(2000);
            unsafe { KeDelayExecutionThread(ctx) };
            assert!(t.elapsed() < Duration::from_millis(500), "woken by the pending APC");
            assert_eq!(ctx.r[1], r1, "registers restored after the APC");
            ctx.r[3] as u32
        })
    })
    .join()
    .unwrap();
    assert_eq!(r, status::USER_APC);
    assert_eq!(APC_HITS.load(Ordering::SeqCst), 1);
    assert_eq!(APC_CONTEXT.load(Ordering::SeqCst), 0xC0FFEE);
}

#[test]
fn spin_locks() {
    runtime::test_init();
    let lock = heap::alloc(4);
    let counter = heap::alloc(4);
    let ts: Vec<_> = (0..4)
        .map(|_| {
            std::thread::spawn(move || {
                for _ in 0..5000 {
                    let irql = call(KfAcquireSpinLock, &[lock as u64]);
                    let v = unsafe { ld32(counter) };
                    unsafe { st32(counter, v + 1) };
                    call(KfReleaseSpinLock, &[lock as u64, irql]);
                }
            })
        })
        .collect();
    for t in ts {
        t.join().unwrap();
    }
    assert_eq!(unsafe { ld32(counter) }, 20000);
    assert_eq!(call(KeTryToAcquireSpinLockAtRaisedIrql, &[lock as u64]), 1);
    let other = std::thread::spawn(move || call(KeTryToAcquireSpinLockAtRaisedIrql, &[lock as u64]));
    assert_eq!(other.join().unwrap(), 0);
    call(KeReleaseSpinLockFromRaisedIrql, &[lock as u64]);
}

#[test]
fn tls_slots() {
    runtime::test_init();
    let i = call(KeTlsAlloc, &[]);
    assert!(i < 64);
    assert_eq!(call(KeTlsSetValue, &[i, 0xABCD]), 1);
    assert_eq!(call(KeTlsGetValue, &[i]), 0xABCD);
    assert_eq!(std::thread::spawn(move || call(KeTlsGetValue, &[i])).join().unwrap(), 0, "per thread");
    assert_eq!(call(KeTlsFree, &[i]), 1);
    let j = call(KeTlsAlloc, &[]);
    if j == i {
        assert_eq!(call(KeTlsGetValue, &[i]), 0, "a reallocated slot starts at 0");
    }
    assert_eq!(call(KeTlsGetValue, &[99]), 0);
}

static THREAD_ARG: AtomicU32 = AtomicU32::new(0);
guest_import! {
    fn TestThreadEntry(ctx; arg: u32) -> u32 {
        THREAD_ARG.store(arg, Ordering::SeqCst);
        // The guest context is set up: r13 is the PCR.
        assert_ne!(ctx.r[13], 0);
        arg + 1
    }
}
const THREAD_ENTRY: u32 = 0x82FF_FF10;

#[test]
fn threads_create_resume_wait() {
    runtime::test_init();
    unsafe { *abi::table_slot(THREAD_ENTRY).unwrap() = Some(TestThreadEntry) };
    let hp = heap::alloc(8);
    let r = call(ExCreateThread, &[hp as u64, 0x10000, (hp + 4) as u64, 0, THREAD_ENTRY as u64, 41, 1]);
    assert_eq!(r, 0);
    let h = unsafe { ld32(hp) };
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(THREAD_ARG.load(Ordering::SeqCst), 0, "created suspended");
    assert_eq!(call(NtWaitForSingleObjectEx, &[h as u64, 0, 0, timeout_ms(10)]), status::TIMEOUT as u64);
    let cnt = heap::alloc(4);
    assert_eq!(call(NtResumeThread, &[h as u64, cnt as u64]), 0);
    assert_eq!(unsafe { ld32(cnt) }, 1);
    assert_eq!(call(NtWaitForSingleObjectEx, &[h as u64, 0, 0, timeout_ms(2000)]), 0);
    assert_eq!(THREAD_ARG.load(Ordering::SeqCst), 41);
    let t = super::objects::get_as::<super::thread::GuestThread>(h).unwrap();
    assert_eq!(t.exit_code.load(Ordering::SeqCst), 42);
    // ObReferenceObjectByHandle -> a KTHREAD pointer that waits as the thread.
    let op = heap::alloc(4);
    assert_eq!(call(ObReferenceObjectByHandle, &[h as u64, 0, op as u64]), 0);
    let kthread = unsafe { ld32(op) };
    assert_eq!(kthread, t.kthread);
    assert_eq!(call(KeWaitForSingleObject, &[kthread as u64, 0, 0, 0, timeout_ms(10)]), 0);
    let dp = heap::alloc(4);
    assert_eq!(call(NtDuplicateObject, &[h as u64, dp as u64, 1]), 0);
    assert_eq!(call(NtClose, &[h as u64]), status::INVALID_HANDLE as u64, "closed by DUPLICATE_CLOSE_SOURCE");
    assert_eq!(call(NtClose, &[unsafe { ld32(dp) } as u64]), 0);
}
