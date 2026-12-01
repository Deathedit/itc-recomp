//! The dispatcher: one lock over every waitable object's state. A waiting
//! thread sleeps on its own condition variable, registered with the objects
//! it waits for; a signal queues a wake for only those threads, sent once
//! the lock is released (woken under it, they would wake into a held lock).

use super::status;
use std::cell::{RefCell, UnsafeCell};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

static LOCK: Mutex<()> = Mutex::new(());

/// Every thread in a wait, for wakes that aren't about one object (APCs
/// queued, threads resumed).
static WAITING: Mutex<Vec<Arc<Waiter>>> = Mutex::new(Vec::new());

thread_local! {
    static WAKES: RefCell<Vec<Arc<Waiter>>> = const { RefCell::new(Vec::new()) };
}

/// A thread's wake-up call. Made once per thread and kept: a wake may arrive
/// after the thread has moved on (it's then spurious; waits recheck).
#[derive(Default)]
pub struct Waiter {
    cv: Condvar,
}

impl Waiter {
    pub fn new() -> Arc<Waiter> {
        Arc::new(Waiter::default())
    }
}

/// The dispatcher lock. The wakes queued while it's held go out on drop.
pub struct Guard {
    g: Option<MutexGuard<'static, ()>>,
}

pub fn lock() -> Guard {
    Guard { g: Some(LOCK.lock().unwrap_or_else(|e| e.into_inner())) }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.g.take();
        WAKES.with(|w| {
            for waiter in w.borrow_mut().drain(..) {
                waiter.cv.notify_one();
            }
        });
    }
}

fn queue_wake(w: &Arc<Waiter>) {
    WAKES.with(|v| {
        let mut v = v.borrow_mut();
        if !v.iter().any(|x| Arc::ptr_eq(x, w)) {
            v.push(w.clone());
        }
    });
}

/// State only touched with the dispatcher lock held: access takes the
/// guard mutably, so two accesses can't overlap.
pub struct DCell<T>(UnsafeCell<T>);
unsafe impl<T: Send> Sync for DCell<T> {}
unsafe impl<T: Send> Send for DCell<T> {}

impl<T> DCell<T> {
    pub const fn new(v: T) -> Self {
        DCell(UnsafeCell::new(v))
    }
    pub fn with<R>(&self, _g: &mut Guard, f: impl FnOnce(&mut T) -> R) -> R {
        f(unsafe { &mut *self.0.get() })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DState {
    /// manual: a notification event (stays signaled); else synchronization.
    Event { manual: bool, signaled: bool },
    Semaphore { count: i32, max: i32 },
    /// owner: guest thread id, 0 = free.
    Mutant { owner: u32, recursion: u32 },
    Timer { manual: bool, signaled: bool },
    Thread { finished: bool },
    /// Always signaled (file handles: their I/O is done when the call returns).
    Signaled,
}

impl DState {
    fn is_signaled(&self, tid: u32) -> bool {
        match *self {
            DState::Event { signaled, .. } | DState::Timer { signaled, .. } => signaled,
            DState::Semaphore { count, .. } => count > 0,
            DState::Mutant { owner, .. } => owner == 0 || owner == tid,
            DState::Thread { finished } => finished,
            DState::Signaled => true,
        }
    }
    fn acquire(&mut self, tid: u32) {
        match self {
            DState::Event { manual: false, signaled } | DState::Timer { manual: false, signaled } => {
                *signaled = false
            }
            DState::Semaphore { count, .. } => *count -= 1,
            DState::Mutant { owner, recursion } => {
                *owner = tid;
                *recursion += 1;
            }
            _ => {}
        }
    }
}

/// A waitable object's state and the threads waiting on it.
pub struct DObj {
    pub state: DCell<DState>,
    waiters: DCell<Vec<Arc<Waiter>>>,
}

impl DObj {
    pub fn new(s: DState) -> DObj {
        DObj { state: DCell::new(s), waiters: DCell::new(Vec::new()) }
    }
    pub fn event(manual: bool, signaled: bool) -> DObj {
        DObj::new(DState::Event { manual, signaled })
    }
    /// Reads the state (lock taken here).
    pub fn snapshot(&self) -> DState {
        let mut g = lock();
        self.state.with(&mut g, |s| *s)
    }
    /// Changes the state and wakes the waiters to recheck.
    pub fn update<R>(&self, g: &mut Guard, f: impl FnOnce(&mut DState) -> R) -> R {
        let r = self.state.with(g, f);
        self.notify(g);
        r
    }
    /// Queues wakes for this object's waiters (lock held).
    pub fn notify(&self, g: &mut Guard) {
        self.waiters.with(g, |w| w.iter().for_each(queue_wake));
    }
}

/// Wakes every waiting thread to recheck (an APC queued, a thread resumed).
pub fn notify_all(_g: &mut Guard) {
    for w in WAITING.lock().unwrap().iter() {
        queue_wake(w);
    }
}

/// A specific thread's waiter (an APC queued to it).
pub fn wake(_g: &mut Guard, w: &Arc<Waiter>) {
    queue_wake(w);
}

pub type Deadline = Option<Instant>;

/// A guest timeout (a LARGE_INTEGER pointer, 100 ns units): null waits
/// forever, negative or zero is relative, positive an absolute system time.
pub fn deadline_from_guest(timeout_ptr: u32) -> Deadline {
    if timeout_ptr == 0 {
        return None;
    }
    let v = unsafe { abi::mem::ld64(timeout_ptr) } as i64;
    Some(deadline_from_interval(v))
}

pub fn deadline_from_interval(v: i64) -> Instant {
    let now = Instant::now();
    if v <= 0 {
        now + Duration::from_nanos(v.unsigned_abs().saturating_mul(100))
    } else {
        let cur = crate::platform::system_time() as i64;
        now + Duration::from_nanos((v - cur).max(0) as u64 * 100)
    }
}

pub fn deadline_from_ms(ms: u32) -> Deadline {
    (ms != 0xFFFF_FFFF).then(|| Instant::now() + Duration::from_millis(ms as u64))
}

/// Waits for the objects. Returns STATUS_WAIT_0 + index (0 for wait-all),
/// STATUS_TIMEOUT, or STATUS_USER_APC when `alertable` and the calling
/// thread has APCs pending (the caller delivers them).
pub fn wait(objects: &[&DObj], wait_all: bool, deadline: Deadline, alertable: bool) -> u32 {
    let me = super::thread::current();
    let tid = me.id;
    let waiter = me.waiter.clone();

    let check = |g: &mut Guard| -> Option<u32> {
        if alertable && me.has_apcs() {
            return Some(status::USER_APC);
        }
        if wait_all {
            let all = objects.iter().all(|o| o.state.with(g, |s| s.is_signaled(tid)));
            if all && !objects.is_empty() {
                for o in objects {
                    o.state.with(g, |s| s.acquire(tid));
                }
                return Some(0);
            }
        } else {
            for (i, o) in objects.iter().enumerate() {
                if o.state.with(g, |s| s.is_signaled(tid)) {
                    o.state.with(g, |s| s.acquire(tid));
                    return Some(i as u32);
                }
            }
        }
        None
    };

    let mut g = lock();
    if let Some(s) = check(&mut g) {
        return s;
    }
    if let Some(d) = deadline {
        if Instant::now() >= d {
            return status::TIMEOUT;
        }
    }
    for o in objects {
        o.waiters.with(&mut g, |w| w.push(waiter.clone()));
    }
    WAITING.lock().unwrap().push(waiter.clone());

    let result = loop {
        let mg = g.g.take().unwrap();
        let (mg, timed_out) = match deadline {
            None => (waiter.cv.wait(mg).unwrap_or_else(|e| e.into_inner()), false),
            Some(d) => {
                let left = d.saturating_duration_since(Instant::now());
                let (mg, r) = waiter.cv.wait_timeout(mg, left).unwrap_or_else(|e| e.into_inner());
                (mg, r.timed_out() || Instant::now() >= d)
            }
        };
        g.g = Some(mg);
        if let Some(s) = check(&mut g) {
            break s;
        }
        if timed_out {
            break status::TIMEOUT;
        }
    };

    for o in objects {
        o.waiters.with(&mut g, |w| {
            if let Some(i) = w.iter().position(|x| Arc::ptr_eq(x, &waiter)) {
                w.swap_remove(i);
            }
        });
    }
    let mut all = WAITING.lock().unwrap();
    if let Some(i) = all.iter().position(|x| Arc::ptr_eq(x, &waiter)) {
        all.swap_remove(i);
    }
    result
}

/// Sleeps on the dispatcher until notified or `deadline` (for loops that
/// wait on state other than objects: a suspended thread). The guard is
/// released while asleep.
pub fn block(g: &mut Guard, deadline: Deadline) {
    let me = super::thread::current();
    let waiter = me.waiter.clone();
    WAITING.lock().unwrap().push(waiter.clone());
    let mg = g.g.take().unwrap();
    let mg = match deadline {
        None => waiter.cv.wait(mg).unwrap_or_else(|e| e.into_inner()),
        Some(d) => {
            let left = d.saturating_duration_since(Instant::now());
            waiter.cv.wait_timeout(mg, left).unwrap_or_else(|e| e.into_inner()).0
        }
    };
    g.g = Some(mg);
    let mut all = WAITING.lock().unwrap();
    if let Some(i) = all.iter().position(|x| Arc::ptr_eq(x, &waiter)) {
        all.swap_remove(i);
    }
}
