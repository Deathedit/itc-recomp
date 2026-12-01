//! The import registry: implemented imports by name, logging stubs for the
//! rest, and trampolines for --trace-imports / --break-import.
//!
//! A `GuestFn` is a plain function pointer, so a stub that knows its
//! import's name is one of `MAX` const-generic instances, each reading its
//! slot of a table filled at binding time.

use abi::{GuestFn, PpcContext};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, RwLock};

/// `exports![NtClose, KeSetEvent]` -> `&[("NtClose", NtClose as GuestFn), ...]`.
#[macro_export]
macro_rules! exports {
    ($($f:ident),* $(,)?) => {
        &[$( (stringify!($f), $f as abi::GuestFn) ),*]
    };
}

pub type ImportList = &'static [(&'static str, GuestFn)];

fn all_lists() -> Vec<ImportList> {
    vec![
        crate::kernel::memory::IMPORTS,
        crate::kernel::sync::IMPORTS,
        crate::kernel::timer::IMPORTS,
        crate::kernel::rtl::IMPORTS,
        crate::kernel::misc::IMPORTS,
        crate::kernel::file::IMPORTS,
        crate::xam::IMPORTS,
        crate::gpu::vd::IMPORTS,
        crate::apu::IMPORTS,
    ]
}

static IMPLEMENTED: OnceLock<HashMap<&'static str, GuestFn>> = OnceLock::new();

pub fn implemented() -> &'static HashMap<&'static str, GuestFn> {
    IMPLEMENTED.get_or_init(|| {
        let mut m = HashMap::new();
        for list in all_lists() {
            for &(name, f) in list {
                assert!(m.insert(name, f).is_none(), "import {name} implemented twice");
            }
        }
        m
    })
}

pub fn lookup(name: &str) -> Option<GuestFn> {
    implemented().get(name).copied()
}

pub static TRACE_ALL: AtomicBool = AtomicBool::new(false);

/// ITC_TRACE_FRAMES=from[:to]: trace every import call (as --trace-imports)
/// while the presented frame count is in [from, to), to look at one window
/// of a long run. Imports are bound through trampolines when it is set.
fn trace_window() -> Option<(u64, u64)> {
    static W: OnceLock<Option<(u64, u64)>> = OnceLock::new();
    *W.get_or_init(|| {
        let v = std::env::var("ITC_TRACE_FRAMES").ok()?;
        let (a, b) = v.split_once(':').unwrap_or((&v, ""));
        Some((a.trim().parse().ok()?, b.trim().parse().unwrap_or(u64::MAX)))
    })
}

fn tracing_now() -> bool {
    TRACE_ALL.load(Ordering::Relaxed) || trace_window().is_some_and(|(a, b)| (a..b).contains(&crate::gpu::frames()))
}
static BREAKS: RwLock<Option<HashSet<String>>> = RwLock::new(None);

pub fn set_breaks(names: &[String]) {
    *BREAKS.write().unwrap() = Some(names.iter().cloned().collect());
}

fn is_break(name: &str) -> bool {
    BREAKS.read().unwrap().as_ref().is_some_and(|s| s.contains(name))
}

pub fn any_breaks() -> bool {
    BREAKS.read().unwrap().as_ref().is_some_and(|s| !s.is_empty())
}

/// What an unimplemented import returns: the override table, then by
/// prefix: STATUS_NOT_IMPLEMENTED for Nt/Io/Ob/Xex*, SOCKET_ERROR for
/// NetDll_*, 0 otherwise.
pub fn default_result(name: &str) -> u64 {
    const OVERRIDES: &[(&str, u64)] = &[
        ("NetDll_WSAStartup", 0),
        ("NetDll_WSAGetLastError", 10050), // WSAENETDOWN
        ("NetDll_XNetGetTitleXnAddr", 1),  // XNET_GET_XNADDR_PENDING
        ("NetDll_XNetXnAddrToInAddr", 0x8000_4005),
        ("NetDll_XNetXnAddrToMachineId", 0x8000_4005),
        ("NetDll___WSAFDIsSet", 0),
        ("XexCheckExecutablePrivilege", 0),
    ];
    if let Some(&(_, v)) = OVERRIDES.iter().find(|(n, _)| *n == name) {
        return v;
    }
    if ["Nt", "Io", "Ob", "Xex"].iter().any(|p| name.starts_with(p)) {
        0xC000_0002
    } else if name.starts_with("NetDll") {
        0xFFFF_FFFF
    } else {
        0
    }
}

pub const MAX: usize = 512;

struct Entry {
    name: String,
    /// The implementation (traced) or None (a stub).
    f: Option<GuestFn>,
    result: u64,
    logged: AtomicBool,
    brk: bool,
}

static ENTRIES: [OnceLock<Entry>; MAX] = [const { OnceLock::new() }; MAX];
static NEXT: AtomicUsize = AtomicUsize::new(0);
static BY_KEY: Mutex<Option<HashMap<(String, bool), usize>>> = Mutex::new(None);

fn log_call(e: &Entry, ctx: &PpcContext, tag: &str) {
    tracing::info!(
        "[{tag}] {}(r3={:08X} r4={:08X} r5={:08X} r6={:08X}) lr {}",
        e.name,
        ctx.r[3] as u32,
        ctx.r[4] as u32,
        ctx.r[5] as u32,
        ctx.r[6] as u32,
        crate::debug::describe(ctx.lr as u32)
    );
}

fn do_break(e: &Entry, ctx: &PpcContext) {
    tracing::warn!("[break] {} called; back chain: {}", e.name, crate::debug::backtrace(ctx));
    crate::log::flush();
    crate::platform::breakpoint();
}

unsafe extern "C-unwind" fn trampoline<const N: usize>(ctx: &mut PpcContext) {
    let e = ENTRIES[N].get().expect("import trampoline without an entry");
    match e.f {
        Some(f) => {
            let trace = tracing_now();
            if trace {
                log_call(e, ctx, "import");
            }
            if e.brk {
                do_break(e, ctx);
            }
            unsafe { f(ctx) };
            if trace {
                tracing::info!("[import] {} -> {:08X}", e.name, ctx.r[3] as u32);
            }
        }
        None => {
            if !e.logged.swap(true, Ordering::Relaxed) || tracing_now() {
                log_call(e, ctx, "stub");
            }
            if e.brk {
                do_break(e, ctx);
            }
            ctx.r[3] = e.result;
        }
    }
}

macro_rules! push8 {
    ($v:ident, $b:expr) => {
        $v.push(trampoline::<{ $b }> as GuestFn);
        $v.push(trampoline::<{ $b + 1 }> as GuestFn);
        $v.push(trampoline::<{ $b + 2 }> as GuestFn);
        $v.push(trampoline::<{ $b + 3 }> as GuestFn);
        $v.push(trampoline::<{ $b + 4 }> as GuestFn);
        $v.push(trampoline::<{ $b + 5 }> as GuestFn);
        $v.push(trampoline::<{ $b + 6 }> as GuestFn);
        $v.push(trampoline::<{ $b + 7 }> as GuestFn);
    };
}
macro_rules! push64 {
    ($v:ident, $b:expr) => {
        push8!($v, $b);
        push8!($v, $b + 8);
        push8!($v, $b + 16);
        push8!($v, $b + 24);
        push8!($v, $b + 32);
        push8!($v, $b + 40);
        push8!($v, $b + 48);
        push8!($v, $b + 56);
    };
}

fn trampolines() -> &'static [GuestFn] {
    static T: OnceLock<Vec<GuestFn>> = OnceLock::new();
    T.get_or_init(|| {
        let mut v = Vec::with_capacity(MAX);
        push64!(v, 0);
        push64!(v, 64);
        push64!(v, 128);
        push64!(v, 192);
        push64!(v, 256);
        push64!(v, 320);
        push64!(v, 384);
        push64!(v, 448);
        v
    })
}

fn entry_fn(name: &str, f: Option<GuestFn>) -> GuestFn {
    let mut keys = BY_KEY.lock().unwrap();
    let keys = keys.get_or_insert_with(HashMap::new);
    let key = (name.to_string(), f.is_some());
    let idx = match keys.get(&key) {
        Some(&i) => i,
        None => {
            let i = NEXT.fetch_add(1, Ordering::Relaxed);
            assert!(i < MAX, "more than {MAX} import trampolines");
            let _ = ENTRIES[i].set(Entry {
                name: name.to_string(),
                f,
                result: default_result(name),
                logged: AtomicBool::new(false),
                brk: is_break(name),
            });
            keys.insert(key, i);
            i
        }
    };
    trampolines()[idx]
}

/// The function to bind for an import: its implementation (through a
/// trampoline when traced or broken on), or a logging stub.
pub fn bind(name: &str) -> (GuestFn, bool) {
    match lookup(name) {
        Some(f) if !TRACE_ALL.load(Ordering::Relaxed) && trace_window().is_none() && !is_break(name) => (f, true),
        Some(f) => (entry_fn(name, Some(f)), true),
        None => (entry_fn(name, None), false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stubs_know_their_names() {
        let (a, ia) = bind("NtTotallyMissing");
        let (b, ib) = bind("NetDll_missing");
        let (c, _) = bind("XamMissing");
        assert!(!ia && !ib);
        let mut ctx = PpcContext::default();
        unsafe { a(&mut ctx) };
        assert_eq!(ctx.r[3], 0xC000_0002);
        unsafe { b(&mut ctx) };
        assert_eq!(ctx.r[3], 0xFFFF_FFFF);
        ctx.r[3] = 5;
        unsafe { c(&mut ctx) };
        assert_eq!(ctx.r[3], 0);
        assert_eq!(bind("NtTotallyMissing").0 as usize, a as usize, "one stub per name");
    }

    #[test]
    fn registry_has_no_duplicates() {
        assert!(implemented().len() >= 170);
        assert!(lookup("NtClose").is_some());
    }
}
