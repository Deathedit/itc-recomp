//! Kernel objects behind guest handles, and the host objects behind the
//! dispatcher objects the guest keeps in its own memory (KEVENT,
//! KSEMAPHORE, ... made by inlined KeInitialize* calls), mapped lazily by
//! guest address.

use super::dispatch::{DObj, DState};
use crate::memory::{ld32, st8, st32};
use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub trait KObject: Any + Send + Sync {
    /// The waitable state, for objects that can be waited on.
    fn dobj(&self) -> Option<&DObj> {
        None
    }
    fn type_name(&self) -> &'static str;
    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync>;
}

/// Events, semaphores, mutants: just the dispatcher state.
impl KObject for DObj {
    fn dobj(&self) -> Option<&DObj> {
        Some(self)
    }
    fn type_name(&self) -> &'static str {
        "dispatcher"
    }
    fn into_any(self: Arc<Self>) -> Arc<dyn Any + Send + Sync> {
        self
    }
}

pub fn downcast<T: KObject>(o: Arc<dyn KObject>) -> Option<Arc<T>> {
    o.into_any().downcast::<T>().ok()
}

struct Handles {
    map: HashMap<u32, Arc<dyn KObject>>,
    next: u32,
}

static HANDLES: Mutex<Option<Handles>> = Mutex::new(None);

fn with_handles<R>(f: impl FnOnce(&mut Handles) -> R) -> R {
    let mut h = HANDLES.lock().unwrap();
    let h = h.get_or_insert_with(|| Handles { map: HashMap::new(), next: 0xF800_0004 });
    f(h)
}

/// Handles look like the console's: 0xF8000004 upwards, multiples of 4.
pub fn create_handle(o: Arc<dyn KObject>) -> u32 {
    with_handles(|h| {
        let handle = h.next;
        h.next += 4;
        h.map.insert(handle, o);
        handle
    })
}

pub fn get(handle: u32) -> Option<Arc<dyn KObject>> {
    if handle == super::CURRENT_THREAD_HANDLE {
        return Some(super::thread::current() as Arc<dyn KObject>);
    }
    with_handles(|h| h.map.get(&handle).cloned())
}

pub fn get_as<T: KObject>(handle: u32) -> Option<Arc<T>> {
    get(handle).and_then(downcast::<T>)
}

pub fn close(handle: u32) -> bool {
    let removed = with_handles(|h| h.map.remove(&handle));
    removed.is_some()
}

pub fn duplicate(handle: u32) -> Option<u32> {
    get(handle).map(create_handle)
}

pub fn handle_count() -> usize {
    with_handles(|h| h.map.len())
}

// ---- guest dispatcher objects ----

/// Written to a header's WaitListHead.Blink (+0xC) when its host object is
/// made. The guest setting the header up again (memory reused for a new
/// event) writes the list head over it: a new host object then.
pub const HOST_OBJECT_STAMP: u32 = 0x4954_4F42; // 'ITOB'

struct GuestObj {
    obj: Arc<dyn KObject>,
    from_handle: bool,
}

#[derive(Default)]
struct GuestObjects {
    by_addr: HashMap<u32, GuestObj>,
    by_ptr: HashMap<usize, u32>,
}

static GUEST_OBJECTS: Mutex<Option<GuestObjects>> = Mutex::new(None);

fn with_guest<R>(f: impl FnOnce(&mut GuestObjects) -> R) -> R {
    let mut g = GUEST_OBJECTS.lock().unwrap();
    f(g.get_or_insert_with(GuestObjects::default))
}

fn obj_key(o: &Arc<dyn KObject>) -> usize {
    Arc::as_ptr(o) as *const () as usize
}

/// A guest-visible stand-in for a handle's object (ObReferenceObjectByHandle):
/// a dispatcher header (with room behind it) that maps back to the object.
pub fn guest_address_of(o: &Arc<dyn KObject>) -> u32 {
    with_guest(|g| {
        if let Some(&a) = g.by_ptr.get(&obj_key(o)) {
            return a;
        }
        let a = crate::heap::alloc(0x200);
        let ty = match o.dobj().map(|d| d.snapshot()) {
            Some(DState::Event { manual: true, .. }) => 0,
            Some(DState::Event { manual: false, .. }) => 1,
            Some(DState::Mutant { .. }) => 2,
            Some(DState::Semaphore { .. }) => 5,
            Some(DState::Thread { .. }) => 6,
            Some(DState::Timer { manual, .. }) => {
                if manual {
                    8
                } else {
                    9
                }
            }
            _ => 0x7F,
        };
        unsafe {
            st8(a, ty);
            st32(a + 0xC, HOST_OBJECT_STAMP);
        }
        g.by_ptr.insert(obj_key(o), a);
        g.by_addr.insert(a, GuestObj { obj: o.clone(), from_handle: true });
        a
    })
}

/// The host object for a dispatcher header in guest memory, made from the
/// header on first use (or when the guest set it up again).
pub fn guest_object(addr: u32) -> Arc<dyn KObject> {
    with_guest(|g| {
        let stamp = unsafe { ld32(addr + 0xC) };
        if let Some(e) = g.by_addr.get(&addr) {
            if e.from_handle || stamp == HOST_OBJECT_STAMP {
                return e.obj.clone();
            }
        }
        let ty = unsafe { crate::memory::ld8(addr) };
        let signal = unsafe { ld32(addr + 4) } as i32;
        let state = match ty {
            0 | 1 => DState::Event { manual: ty == 0, signaled: signal != 0 },
            2 => DState::Mutant { owner: 0, recursion: 0 },
            5 => DState::Semaphore { count: signal, max: unsafe { ld32(addr + 0x10) } as i32 },
            8 | 9 => DState::Timer { manual: ty == 8, signaled: signal != 0 },
            _ => {
                tracing::warn!("[kernel] dispatcher object {addr:08X} of unsupported type {ty}: an event");
                DState::Event { manual: false, signaled: signal != 0 }
            }
        };
        let obj: Arc<dyn KObject> = Arc::new(DObj::new(state));
        unsafe { st32(addr + 0xC, HOST_OBJECT_STAMP) };
        g.by_addr.insert(addr, GuestObj { obj: obj.clone(), from_handle: false });
        obj
    })
}

/// The object behind a guest pointer that came from ObReferenceObjectByHandle.
pub fn object_at(addr: u32) -> Option<Arc<dyn KObject>> {
    with_guest(|g| g.by_addr.get(&addr).map(|e| e.obj.clone()))
}

/// Registers a fixed guest address for an object (a thread's KTHREAD).
pub fn register_guest_address(o: &Arc<dyn KObject>, addr: u32) {
    with_guest(|g| {
        g.by_ptr.insert(obj_key(o), addr);
        g.by_addr.insert(addr, GuestObj { obj: o.clone(), from_handle: true });
    })
}

pub fn unregister_guest_address(addr: u32) {
    with_guest(|g| {
        if let Some(e) = g.by_addr.remove(&addr) {
            g.by_ptr.remove(&obj_key(&e.obj));
        }
    })
}
