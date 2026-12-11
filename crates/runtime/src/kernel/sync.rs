//! Threads, waits, events, semaphores, mutants, handles, TLS, spin locks,
//! IRQL and time.

use super::dispatch::{self, DObj, DState, Deadline};
use super::objects::{self, KObject};
use super::thread::{self, GuestThread};
use super::status;
use crate::imports::ImportList;
use crate::memory::{ld32, st32, st64};
use abi::{PpcContext, guest_import};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

pub const TIMEBASE_FREQUENCY: u64 = 49_875_000;

// ---- waits ----

/// Waits on kernel objects; delivers APCs when an alertable wait returns
/// STATUS_USER_APC.
pub fn wait_objects(ctx: &mut PpcContext, objs: &[Arc<dyn KObject>], wait_all: bool, deadline: Deadline, alertable: bool) -> u32 {
    let mut ds = Vec::with_capacity(objs.len());
    for o in objs {
        match o.dobj() {
            Some(d) => ds.push(d),
            None => {
                tracing::warn!("[kernel] wait on a {} object, which isn't waitable", o.type_name());
                return status::INVALID_HANDLE;
            }
        }
    }
    let s = dispatch::wait(&ds, wait_all, deadline, alertable);
    if s == status::USER_APC {
        thread::deliver_apcs(ctx);
    }
    s
}

guest_import! {
    pub fn NtWaitForSingleObjectEx(ctx; handle: u32, mode: u32, alertable: bool, timeout: u32) -> u32 {
        let Some(o) = objects::get(handle) else {
            tracing::warn!("[kernel] NtWaitForSingleObjectEx on bad handle {handle:08X}");
            return status::INVALID_HANDLE;
        };
        wait_objects(ctx, &[o], false, dispatch::deadline_from_guest(timeout), alertable)
    }
}

guest_import! {
    pub fn KeWaitForSingleObject(ctx; object: u32, reason: u32, mode: u32, alertable: bool, timeout: u32) -> u32 {
        let o = objects::guest_object(object);
        wait_objects(ctx, &[o], false, dispatch::deadline_from_guest(timeout), alertable)
    }
}

guest_import! {
    pub fn KeWaitForMultipleObjects(ctx; count: u32, list: u32, wait_type: u32, reason: u32, mode: u32, alertable: bool, timeout: u32, blocks: u32) -> u32 {
        let objs: Vec<_> = (0..count).map(|i| objects::guest_object(unsafe { ld32(list + i * 4) })).collect();
        wait_objects(ctx, &objs, wait_type == 0, dispatch::deadline_from_guest(timeout), alertable)
    }
}

guest_import! {
    pub fn KeDelayExecutionThread(ctx; mode: u32, alertable: bool, interval: u32) -> u32 {
        let v = if interval != 0 { (unsafe { abi::mem::ld64(interval) }) as i64 } else { 0 };
        if alertable {
            let s = dispatch::wait(&[], false, Some(dispatch::deadline_from_interval(v)), true);
            if s == status::USER_APC {
                thread::deliver_apcs(ctx);
                return status::USER_APC;
            }
            return status::SUCCESS;
        }
        if v == 0 {
            std::thread::yield_now();
        } else {
            let d = dispatch::deadline_from_interval(v);
            std::thread::sleep(d.saturating_duration_since(std::time::Instant::now()));
        }
        status::SUCCESS
    }
}

// ---- events ----

fn set_event(d: &DObj, state: bool) -> u32 {
    let mut g = dispatch::lock();
    let prev = d.state.with(&mut g, |s| match s {
        DState::Event { signaled, .. } | DState::Timer { signaled, .. } => {
            let p = *signaled;
            *signaled = state;
            p as u32
        }
        other => {
            tracing::warn!("[kernel] set/reset event on a {other:?}");
            0
        }
    });
    if state {
        d.notify(&mut g);
    }
    prev
}

guest_import! {
    pub fn NtCreateEvent(handle_ptr: u32, attrs: u32, ty: u32, initial: bool) -> u32 {
        // Type 0: notification (manual reset); 1: synchronization.
        let h = objects::create_handle(Arc::new(DObj::event(ty == 0, initial)));
        unsafe { st32(handle_ptr, h) };
        status::SUCCESS
    }
}

guest_import! {
    pub fn NtSetEvent(handle: u32, prev_ptr: u32) -> u32 {
        let Some(o) = objects::get(handle) else { return status::INVALID_HANDLE };
        let Some(d) = o.dobj() else { return status::OBJECT_TYPE_MISMATCH };
        let p = set_event(d, true);
        if prev_ptr != 0 {
            unsafe { st32(prev_ptr, p) };
        }
        status::SUCCESS
    }
}

guest_import! {
    pub fn NtClearEvent(handle: u32) -> u32 {
        let Some(o) = objects::get(handle) else { return status::INVALID_HANDLE };
        let Some(d) = o.dobj() else { return status::OBJECT_TYPE_MISMATCH };
        set_event(d, false);
        status::SUCCESS
    }
}

guest_import! {
    pub fn KeSetEvent(event: u32, increment: u32, wait: u32) -> u32 {
        let o = objects::guest_object(event);
        o.dobj().map_or(0, |d| set_event(d, true))
    }
}

guest_import! {
    pub fn KeResetEvent(event: u32) -> u32 {
        let o = objects::guest_object(event);
        o.dobj().map_or(0, |d| set_event(d, false))
    }
}

// ---- semaphores ----

guest_import! {
    /// KSEMAPHORE: header type 5, SignalState = count, Limit at +0x10.
    pub fn KeInitializeSemaphore(sem: u32, count: i32, limit: i32) {
        unsafe {
            crate::memory::st8(sem, 5);
            crate::memory::st8(sem + 2, 5);
            st32(sem + 4, count as u32);
            st32(sem + 8, sem + 8);
            st32(sem + 0xC, sem + 8); // not the stamp: a new host object
            st32(sem + 0x10, limit as u32);
        }
        objects::guest_object(sem);
    }
}

pub fn release_semaphore(d: &DObj, n: i32) -> Result<i32, u32> {
    let mut g = dispatch::lock();
    let r = d.state.with(&mut g, |s| match s {
        DState::Semaphore { count, max } => {
            let prev = *count;
            if prev as i64 + n as i64 > *max as i64 {
                Err(status::SEMAPHORE_LIMIT_EXCEEDED)
            } else {
                *count += n;
                Ok(prev)
            }
        }
        _ => Err(status::OBJECT_TYPE_MISMATCH),
    });
    if r.is_ok() {
        d.notify(&mut g);
    }
    r
}

guest_import! {
    pub fn KeReleaseSemaphore(sem: u32, increment: i32, adjustment: i32, wait: u32) -> i32 {
        let o = objects::guest_object(sem);
        match o.dobj().map(|d| release_semaphore(d, adjustment)) {
            Some(Ok(prev)) => prev,
            _ => {
                tracing::warn!("[kernel] KeReleaseSemaphore({sem:08X}, {adjustment}) failed");
                0
            }
        }
    }
}

/// Releases a mutant held by the calling thread; the previous recursion count.
pub fn release_mutant(d: &DObj) -> Result<u32, u32> {
    let tid = thread::current_id();
    let mut g = dispatch::lock();
    let r = d.state.with(&mut g, |s| match s {
        DState::Mutant { owner, recursion } if *owner == tid && *recursion > 0 => {
            let prev = *recursion;
            *recursion -= 1;
            if *recursion == 0 {
                *owner = 0;
            }
            Ok(prev)
        }
        DState::Mutant { .. } => Err(status::MUTANT_NOT_OWNED),
        _ => Err(status::OBJECT_TYPE_MISMATCH),
    });
    if r.is_ok() {
        d.notify(&mut g);
    }
    r
}

// ---- threads ----

const CREATE_SUSPENDED: u32 = 1;

guest_import! {
    pub fn ExCreateThread(handle_ptr: u32, stack_size: u32, id_ptr: u32, xapi_startup: u32, start: u32, context: u32, flags: u32) -> u32 {
        // With an XAPI startup routine, it runs first: startup(start, context).
        let (entry, r3, r4) = if xapi_startup != 0 { (xapi_startup, start, context) } else { (start, context, 0) };
        tracing::info!("[thread] ExCreateThread(stack {stack_size:#x}, startup {xapi_startup:08X}, start {start:08X}, ctx {context:08X}, flags {flags:#x})");
        let Ok(t) = thread::spawn_guest(entry, r3, r4, stack_size, flags & CREATE_SUSPENDED != 0) else {
            return status::NO_MEMORY;
        };
        // Bits 24-29: the hardware threads it may run on (XAudio makes one
        // worker per hardware thread this way, created suspended).
        if flags >> 24 & 0x3F != 0 {
            thread::set_affinity(&t, flags >> 24 & 0x3F);
        }
        if handle_ptr != 0 {
            unsafe { st32(handle_ptr, objects::create_handle(t.clone())) };
        }
        if id_ptr != 0 {
            unsafe { st32(id_ptr, t.id) };
        }
        status::SUCCESS
    }
}

guest_import! {
    pub fn ExTerminateThread(code: u32) -> () {
        thread::exit_current(code)
    }
}

fn thread_at(kthread: u32) -> Option<Arc<GuestThread>> {
    objects::object_at(kthread).and_then(objects::downcast::<GuestThread>)
}

guest_import! {
    pub fn NtResumeThread(handle: u32, count_ptr: u32) -> u32 {
        let Some(t) = objects::get_as::<GuestThread>(handle) else { return status::INVALID_HANDLE };
        let prev = thread::resume(&t);
        if count_ptr != 0 {
            unsafe { st32(count_ptr, prev as u32) };
        }
        status::SUCCESS
    }
}

guest_import! {
    pub fn KeResumeThread(kthread: u32) -> i32 {
        thread_at(kthread).map_or(0, |t| thread::resume(&t))
    }
}

guest_import! {
    /// A thread suspending itself blocks until another thread resumes it
    /// (the movie decoder threads idle this way). Another *running* thread
    /// can't be stopped mid-guest-code: its count is raised (so resume
    /// counts stay right) and that's logged once.
    pub fn NtSuspendThread(handle: u32, count_ptr: u32) -> u32 {
        let Some(t) = objects::get_as::<GuestThread>(handle) else { return status::INVALID_HANDLE };
        let me = thread::current();
        let prev;
        {
            let mut g = dispatch::lock();
            prev = t.suspend_count.fetch_add(1, Ordering::AcqRel);
            if count_ptr != 0 {
                unsafe { st32(count_ptr, prev as u32) };
            }
            if Arc::ptr_eq(&t, &me) {
                while t.suspend_count.load(Ordering::Acquire) > 0 {
                    dispatch::block(&mut g, None);
                }
            } else if !t.ctx.load(Ordering::Acquire).is_null()
                && !t.suspend_warned.swap(true, Ordering::Relaxed)
            {
                tracing::warn!("[thread] NtSuspendThread on running thread {} from thread {}: not stopped", t.id, me.id);
            }
        }
        status::SUCCESS
    }
}

guest_import! {
    pub fn KeSetAffinityThread(kthread: u32, affinity: u32, prev_ptr: u32) -> u32 {
        let prev = thread_at(kthread).map_or(0x3F, |t| thread::set_affinity(&t, affinity));
        if prev_ptr != 0 {
            unsafe { st32(prev_ptr, prev) };
        }
        status::SUCCESS
    }
}

guest_import! {
    pub fn KeSetBasePriorityThread(kthread: u32, increment: i32) -> i32 {
        thread_at(kthread).map_or(0, |t| t.priority.swap(increment, Ordering::Relaxed))
    }
}

guest_import! { pub fn KeEnterCriticalRegion() {} }
guest_import! { pub fn KeLeaveCriticalRegion() {} }
guest_import! { pub fn KeRaiseIrqlToDpcLevel() -> u32 { 0 } }
guest_import! { pub fn KfLowerIrql(irql: u32) {} }
guest_import! { pub fn KeLockL2() -> u32 { 0 } }
guest_import! { pub fn KeUnlockL2() {} }
guest_import! { pub fn KiApcNormalRoutineNop() {} }

// ---- handles ----

guest_import! {
    pub fn NtClose(handle: u32) -> u32 {
        if objects::close(handle) { status::SUCCESS } else { status::INVALID_HANDLE }
    }
}

guest_import! {
    pub fn NtDuplicateObject(handle: u32, new_ptr: u32, options: u32) -> u32 {
        let Some(h) = objects::duplicate(handle) else { return status::INVALID_HANDLE };
        unsafe { st32(new_ptr, h) };
        if options & 1 != 0 {
            objects::close(handle); // DUPLICATE_CLOSE_SOURCE
        }
        status::SUCCESS
    }
}

guest_import! {
    pub fn ObReferenceObjectByHandle(handle: u32, ty: u32, out: u32) -> u32 {
        let Some(o) = objects::get(handle) else { return status::INVALID_HANDLE };
        if out != 0 {
            unsafe { st32(out, objects::guest_address_of(&o)) };
        }
        status::SUCCESS
    }
}

guest_import! { pub fn ObDereferenceObject(object: u32) {} }

// ---- TLS ----

const TLS_SLOTS: usize = 64;
static TLS_USED: AtomicU64 = AtomicU64::new(0);
/// A slot reallocated starts at 0 in every thread: each allocation is a
/// generation, and a thread's value counts only if set in the current one.
static TLS_GEN: [AtomicU32; TLS_SLOTS] = [const { AtomicU32::new(0) }; TLS_SLOTS];

thread_local! {
    static TLS_VALUES: std::cell::RefCell<[(u32, u32); TLS_SLOTS]> = const { std::cell::RefCell::new([(0, 0); TLS_SLOTS]) };
}

pub fn tls_alloc() -> u32 {
    loop {
        let used = TLS_USED.load(Ordering::Acquire);
        let free = (!used).trailing_zeros() as usize;
        if free >= TLS_SLOTS {
            return 0xFFFF_FFFF;
        }
        if TLS_USED.compare_exchange(used, used | 1 << free, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            TLS_GEN[free].fetch_add(1, Ordering::AcqRel);
            return free as u32;
        }
    }
}

pub fn tls_get(i: u32) -> u32 {
    let i = i as usize;
    if i >= TLS_SLOTS {
        return 0;
    }
    let generation = TLS_GEN[i].load(Ordering::Acquire);
    TLS_VALUES.with(|v| {
        let (g, val) = v.borrow()[i];
        if g == generation { val } else { 0 }
    })
}

pub fn tls_set(i: u32, value: u32) -> bool {
    let i = i as usize;
    if i >= TLS_SLOTS {
        return false;
    }
    let generation = TLS_GEN[i].load(Ordering::Acquire);
    TLS_VALUES.with(|v| v.borrow_mut()[i] = (generation, value));
    true
}

guest_import! { pub fn KeTlsAlloc() -> u32 { tls_alloc() } }
guest_import! {
    pub fn KeTlsFree(i: u32) -> bool {
        if i as usize >= TLS_SLOTS {
            return false;
        }
        TLS_USED.fetch_and(!(1u64 << i), Ordering::AcqRel);
        true
    }
}
guest_import! { pub fn KeTlsGetValue(i: u32) -> u32 { tls_get(i) } }
guest_import! { pub fn KeTlsSetValue(i: u32, v: u32) -> bool { tls_set(i, v) } }

// ---- spin locks: a guest word, 0 free, else the owner's KTHREAD ----

fn lock_word(addr: u32) -> &'static AtomicU32 {
    unsafe { &*(crate::memory::host(addr) as *const AtomicU32) }
}

fn owner_tag() -> u32 {
    let t = thread::current();
    (if t.kthread != 0 { t.kthread } else { t.id }).to_be()
}

pub fn spin_acquire(addr: u32) {
    let w = lock_word(addr);
    let me = owner_tag();
    let mut spins = 0u32;
    while w.compare_exchange_weak(0, me, Ordering::Acquire, Ordering::Relaxed).is_err() {
        spins += 1;
        if spins > 64 {
            std::thread::yield_now();
        } else {
            std::hint::spin_loop();
        }
    }
}

pub fn spin_release(addr: u32) {
    lock_word(addr).store(0, Ordering::Release);
}

guest_import! { pub fn KfAcquireSpinLock(lock: u32) -> u32 { spin_acquire(lock); 0 } }
guest_import! { pub fn KfReleaseSpinLock(lock: u32, irql: u32) { spin_release(lock) } }
guest_import! { pub fn KeAcquireSpinLockAtRaisedIrql(lock: u32) { spin_acquire(lock) } }
guest_import! { pub fn KeReleaseSpinLockFromRaisedIrql(lock: u32) { spin_release(lock) } }
guest_import! {
    pub fn KeTryToAcquireSpinLockAtRaisedIrql(lock: u32) -> bool {
        lock_word(lock).compare_exchange(0, owner_tag(), Ordering::Acquire, Ordering::Relaxed).is_ok()
    }
}

// ---- time ----

guest_import! { pub fn KeQueryPerformanceFrequency() -> u64 { TIMEBASE_FREQUENCY } }
guest_import! {
    pub fn KeQuerySystemTime(ptr: u32) {
        if ptr != 0 {
            let t = if crate::loader::frame_clock() { crate::loader::frame_clock_time(crate::d3d::trace::frame()) } else { crate::platform::system_time() };
            unsafe { st64(ptr, t) };
        }
    }
}

pub const IMPORTS: ImportList = crate::exports![
    NtWaitForSingleObjectEx,
    KeWaitForSingleObject,
    KeWaitForMultipleObjects,
    KeDelayExecutionThread,
    NtCreateEvent,
    NtSetEvent,
    NtClearEvent,
    KeSetEvent,
    KeResetEvent,
    KeInitializeSemaphore,
    KeReleaseSemaphore,
    ExCreateThread,
    ExTerminateThread,
    NtResumeThread,
    KeResumeThread,
    NtSuspendThread,
    KeSetAffinityThread,
    KeSetBasePriorityThread,
    KeEnterCriticalRegion,
    KeLeaveCriticalRegion,
    KeRaiseIrqlToDpcLevel,
    KfLowerIrql,
    KeLockL2,
    KeUnlockL2,
    KiApcNormalRoutineNop,
    NtClose,
    NtDuplicateObject,
    ObReferenceObjectByHandle,
    ObDereferenceObject,
    KeTlsAlloc,
    KeTlsFree,
    KeTlsGetValue,
    KeTlsSetValue,
    KfAcquireSpinLock,
    KfReleaseSpinLock,
    KeAcquireSpinLockAtRaisedIrql,
    KeReleaseSpinLockFromRaisedIrql,
    KeTryToAcquireSpinLockAtRaisedIrql,
    KeQueryPerformanceFrequency,
    KeQuerySystemTime,
];
