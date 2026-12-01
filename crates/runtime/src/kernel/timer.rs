//! Timers (NtCreateTimer / NtSetTimerEx / NtCancelTimer): one host thread
//! fires them in deadline order, signals them and queues their APCs to the
//! thread that set them.

use super::dispatch::{self, DObj, DState};
use super::objects::{self, KObject};
use super::status;
use super::thread::{self, Apc, GuestThread};
use crate::imports::ImportList;
use crate::memory::st32;
use abi::guest_import;
use std::any::Any;
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Sched {
    generation: u64,
    period_ms: u32,
    apc: Option<(u32, u32, Weak<GuestThread>)>,
}

pub struct TimerObj {
    pub d: DObj,
    sched: Mutex<Sched>,
}

impl KObject for TimerObj {
    fn dobj(&self) -> Option<&DObj> {
        Some(&self.d)
    }
    fn type_name(&self) -> &'static str {
        "timer"
    }
    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

struct Pending {
    due: Instant,
    seq: u64,
    timer: Weak<TimerObj>,
    generation: u64,
}
impl PartialEq for Pending {
    fn eq(&self, o: &Self) -> bool {
        (self.due, self.seq) == (o.due, o.seq)
    }
}
impl Eq for Pending {}
impl PartialOrd for Pending {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Pending {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        (self.due, self.seq).cmp(&(o.due, o.seq))
    }
}

struct Queue {
    heap: BinaryHeap<Reverse<Pending>>,
    seq: u64,
    started: bool,
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue { heap: BinaryHeap::new(), seq: 0, started: false });
static CHANGED: Condvar = Condvar::new();

fn timer_thread() {
    let mut q = QUEUE.lock().unwrap();
    loop {
        let now = Instant::now();
        match q.heap.peek() {
            None => q = CHANGED.wait(q).unwrap(),
            Some(Reverse(p)) if p.due > now => {
                let left = p.due - now;
                q = CHANGED.wait_timeout(q, left).unwrap().0;
            }
            Some(_) => {
                let Reverse(p) = q.heap.pop().unwrap();
                let Some(t) = p.timer.upgrade() else { continue };
                let (fire, period, apc) = {
                    let s = t.sched.lock().unwrap();
                    (s.generation == p.generation, s.period_ms, s.apc.clone())
                };
                if !fire {
                    continue;
                }
                {
                    let mut g = dispatch::lock();
                    t.d.update(&mut g, |s| {
                        if let DState::Timer { signaled, .. } = s {
                            *signaled = true;
                        }
                    });
                }
                if let Some((routine, context, th)) = apc {
                    if let Some(th) = th.upgrade() {
                        let now = crate::platform::system_time();
                        th.queue_apc(Apc { routine, context, arg1: now as u32, arg2: (now >> 32) as u32 });
                    }
                }
                if period != 0 {
                    q.seq += 1;
                    let seq = q.seq;
                    q.heap.push(Reverse(Pending {
                        due: p.due + Duration::from_millis(period as u64),
                        seq,
                        timer: p.timer.clone(),
                        generation: p.generation,
                    }));
                }
            }
        }
    }
}

pub fn create(manual: bool) -> Arc<TimerObj> {
    Arc::new(TimerObj { d: DObj::new(DState::Timer { manual, signaled: false }), sched: Mutex::default() })
}

/// Arms the timer: due at `due`, then every `period_ms` (0: once). Returns
/// whether it was signaled before.
pub fn set(t: &Arc<TimerObj>, due: Instant, period_ms: u32, apc: Option<(u32, u32)>) -> bool {
    let generation = {
        let mut s = t.sched.lock().unwrap();
        s.generation += 1;
        s.period_ms = period_ms;
        s.apc = apc.map(|(r, c)| (r, c, Arc::downgrade(&thread::current())));
        s.generation
    };
    let prev = {
        let mut g = dispatch::lock();
        t.d.state.with(&mut g, |s| match s {
            DState::Timer { signaled, .. } => std::mem::replace(signaled, false),
            _ => false,
        })
    };
    let mut q = QUEUE.lock().unwrap();
    if !q.started {
        q.started = true;
        std::thread::Builder::new().name("timers".into()).spawn(timer_thread).expect("timer thread");
    }
    q.seq += 1;
    let seq = q.seq;
    q.heap.push(Reverse(Pending { due, seq, timer: Arc::downgrade(t), generation }));
    CHANGED.notify_all();
    prev
}

pub fn cancel(t: &TimerObj) -> bool {
    t.sched.lock().unwrap().generation += 1;
    matches!(t.d.snapshot(), DState::Timer { signaled: true, .. })
}

guest_import! {
    /// Type 0: notification timer (stays signaled); 1: synchronization.
    pub fn NtCreateTimer(handle_ptr: u32, attrs: u32, ty: u32) -> u32 {
        let h = objects::create_handle(create(ty == 0));
        unsafe { st32(handle_ptr, h) };
        status::SUCCESS
    }
}

guest_import! {
    pub fn NtSetTimerEx(handle: u32, due_ptr: u32, apc_routine: u32, apc_mode: u32, apc_context: u32, resume: u32, period: i32, prev_ptr: u32) -> u32 {
        let Some(t) = objects::get_as::<TimerObj>(handle) else { return status::INVALID_HANDLE };
        let due = dispatch::deadline_from_guest(due_ptr).unwrap_or_else(Instant::now);
        let apc = (apc_routine != 0).then_some((apc_routine, apc_context));
        let prev = set(&t, due, period.max(0) as u32, apc);
        if prev_ptr != 0 {
            unsafe { st32(prev_ptr, prev as u32) };
        }
        status::SUCCESS
    }
}

guest_import! {
    pub fn NtCancelTimer(handle: u32, prev_ptr: u32) -> u32 {
        let Some(t) = objects::get_as::<TimerObj>(handle) else { return status::INVALID_HANDLE };
        let prev = cancel(&t);
        if prev_ptr != 0 {
            unsafe { st32(prev_ptr, prev as u32) };
        }
        status::SUCCESS
    }
}

pub const IMPORTS: ImportList = crate::exports![NtCreateTimer, NtSetTimerEx, NtCancelTimer];
