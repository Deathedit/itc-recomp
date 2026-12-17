//! Write tracking for guest physical memory that cached textures come from,
//! so the renderer re-reads a texture only after something wrote it instead
//! of hashing every texture every frame.
//!
//! - **CPU writes.** The pages of a checked texture are made read-only in all
//!   three physical windows. The first write to one faults; the handler marks
//!   the page written (a new generation), opens it again in every window and
//!   returns, so the store runs again and lands. Any thread, guest or host.
//! - **GPU writes** (resolves into guest memory, fences) don't fault (DMA):
//!   the renderer marks their ranges when it records them (`mark_written`).
//! - **Syscalls** can't write a closed page (an error instead of a fault):
//!   file reads go through a host buffer (`kernel::file`).
//!
//! A texture remembers the generation it was checked at (`snapshot`, then
//! `protect`, then read the bytes). It's stale once a page of its range has a
//! newer write (`written_since`). Generations come from one counter, so a
//! write after the snapshot always compares newer.
//!
//! Linux (SIGSEGV) and Windows (a vectored exception handler), x86_64 only;
//! elsewhere (or `ITC_TEXTURE_WATCH=0`) `enabled()` is false and the renderer
//! hashes textures every frame as before.

use crate::platform::{PHYSICAL_SIZE, PHYSICAL_WINDOWS};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};

pub const PAGE: u32 = 4096;
const PAGES: usize = PHYSICAL_SIZE / PAGE as usize;

/// Page closed by us (read-only in every window).
static WATCHED: [AtomicU8; PAGES] = [const { AtomicU8::new(0) }; PAGES];
/// Generation of the page's last write (CPU or GPU), and of its last CPU write.
static WRITTEN: [AtomicU32; PAGES] = [const { AtomicU32::new(0) }; PAGES];
static CPU_WRITTEN: [AtomicU32; PAGES] = [const { AtomicU32::new(0) }; PAGES];
/// The next generation (a write takes one; a snapshot reads it).
static GEN: AtomicU32 = AtomicU32::new(1);
/// The newest generation any write took (fast path: nothing written since).
static LAST_WRITE: AtomicU32 = AtomicU32::new(0);
/// Protect/unprotect and the watched flags change together under this lock
/// (a spin lock: the fault handler takes it).
static LOCK: AtomicBool = AtomicBool::new(false);
static INSTALLED: AtomicBool = AtomicBool::new(false);

/// Counters (renderer stats): faults taken, pages closed, mprotect calls.
pub static FAULTS: AtomicU64 = AtomicU64::new(0);
pub static PROTECTED_PAGES: AtomicU64 = AtomicU64::new(0);
pub static PROTECT_CALLS: AtomicU64 = AtomicU64::new(0);

fn lock() {
    while LOCK.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
        core::hint::spin_loop();
    }
}

fn unlock() {
    LOCK.store(false, Ordering::Release);
}

/// The pages [first, last] a physical byte range touches.
fn pages(start: u32, end: u32) -> std::ops::Range<usize> {
    let start = start & 0x1FFF_FFFF;
    let end = (end.max(start)).min(PHYSICAL_SIZE as u32);
    (start / PAGE) as usize..end.div_ceil(PAGE) as usize
}

/// Whether write tracking is on (installed, not turned off).
pub fn enabled() -> bool {
    INSTALLED.load(Ordering::Acquire)
}

/// Installs the fault handler (once). False: not supported here, or
/// `ITC_TEXTURE_WATCH=0`.
pub fn install() -> bool {
    static ONCE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ONCE.get_or_init(|| {
        if std::env::var("ITC_TEXTURE_WATCH").is_ok_and(|v| v == "0") {
            tracing::info!("[gpu] ITC_TEXTURE_WATCH=0: textures are hashed every frame");
            return false;
        }
        let ok = sys::install();
        INSTALLED.store(ok, Ordering::Release);
        if ok {
            tracing::info!("[gpu] texture write tracking on (pages of cached textures read-only until written)");
        }
        ok
    })
}

/// The generation a check starts at: take it before `protect` and before
/// reading the bytes.
pub fn snapshot() -> u32 {
    GEN.load(Ordering::SeqCst)
}

fn take_gen() -> u32 {
    let g = GEN.fetch_add(1, Ordering::SeqCst);
    LAST_WRITE.fetch_max(g, Ordering::SeqCst);
    g
}

/// Whether any page of [start, end) (physical) was written at or after `since`.
pub fn written_since(start: u32, end: u32, since: u32) -> bool {
    if LAST_WRITE.load(Ordering::SeqCst) < since {
        return false;
    }
    pages(start, end).any(|p| WRITTEN[p].load(Ordering::Acquire) >= since)
}

/// The generation of the last write to physical page `page` (0: none seen).
pub fn last_written(page: u32) -> u32 {
    WRITTEN[page as usize].load(Ordering::Acquire)
}

/// The same for CPU writes only.
pub fn cpu_written_since(start: u32, end: u32, since: u32) -> bool {
    if LAST_WRITE.load(Ordering::SeqCst) < since {
        return false;
    }
    pages(start, end).any(|p| CPU_WRITTEN[p].load(Ordering::Acquire) >= since)
}

/// Marks [start, end) (physical) written by the GPU (no fault happens):
/// textures over it are stale. Lock-free.
pub fn mark_written(start: u32, end: u32) {
    if !enabled() || end <= start {
        return;
    }
    let g = take_gen();
    for p in pages(start, end) {
        WRITTEN[p].fetch_max(g, Ordering::AcqRel);
    }
}

/// Closes the pages of [start, end) (physical) not closed yet: the next CPU
/// write to each faults once and marks it written.
pub fn protect(start: u32, end: u32) {
    if !enabled() || end <= start {
        return;
    }
    let r = pages(start, end);
    lock();
    let mut run: Option<usize> = None;
    for p in r.start..=r.end {
        let open = p < r.end && WATCHED[p].load(Ordering::Relaxed) == 0;
        match (open, run) {
            (true, None) => run = Some(p),
            (false, Some(s)) => {
                for q in s..p {
                    WATCHED[q].store(1, Ordering::Relaxed);
                }
                sys::set(s, p - s, false);
                PROTECTED_PAGES.fetch_add((p - s) as u64, Ordering::Relaxed);
                PROTECT_CALLS.fetch_add(1, Ordering::Relaxed);
                run = None;
            }
            _ => {}
        }
    }
    unlock();
}

/// A write fault at physical page `p`: opens it, marks it written. False
/// if we hadn't closed it (another thread just opened it: retry).
fn on_write_fault(p: usize) -> bool {
    lock();
    let ours = WATCHED[p].load(Ordering::Relaxed) != 0;
    if ours {
        let g = take_gen();
        WRITTEN[p].fetch_max(g, Ordering::AcqRel);
        CPU_WRITTEN[p].fetch_max(g, Ordering::AcqRel);
        WATCHED[p].store(0, Ordering::Relaxed);
        sys::set(p, 1, true);
        FAULTS.fetch_add(1, Ordering::Relaxed);
    }
    unlock();
    ours
}

/// Whether the fault handler opened page `p` within the last few writes.
fn recently_opened(p: usize) -> bool {
    let w = CPU_WRITTEN[p].load(Ordering::Acquire);
    w != 0 && GEN.load(Ordering::Acquire).wrapping_sub(w) < 256
}

thread_local! {
    /// The last address that faulted outside our closed pages and how often
    /// in a row (a fault we don't own repeats forever: pass it on then).
    static RETRY: Cell<(usize, u32)> = const { Cell::new((0, 0)) };
}

/// The physical page of a host address in a physical window.
fn page_of(addr: usize) -> Option<usize> {
    for w in PHYSICAL_WINDOWS {
        let base = crate::memory::host(w) as usize;
        if addr >= base && addr < base + PHYSICAL_SIZE {
            return Some((addr - base) / PAGE as usize);
        }
    }
    None
}

/// The fault handlers' decision for a fault at host address `addr`. True:
/// run the store again. False: the fault isn't ours.
fn on_fault(addr: usize) -> bool {
    let Some(p) = page_of(addr) else { return false };
    if on_write_fault(p) {
        RETRY.with(|r| r.set((0, 0)));
        return true;
    }
    // Not closed by us now. If we opened it moments ago (another thread's
    // fault won the lock), retry the store; otherwise it's someone else's
    // fault (ITC_WATCH_WRITE, a real bug).
    let n = RETRY.with(|r| {
        let (a, n) = r.get();
        let n = if a == addr { n + 1 } else { 1 };
        r.set((addr, n));
        n
    });
    recently_opened(p) && n < 1000
}

/// Opens the closed pages of [start, end) (tests).
#[cfg(test)]
pub fn unprotect(start: u32, end: u32) {
    lock();
    for p in pages(start, end) {
        if WATCHED[p].load(Ordering::Relaxed) != 0 {
            WATCHED[p].store(0, Ordering::Relaxed);
            sys::set(p, 1, true);
        }
    }
    unlock();
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod sys {
    use super::*;

    static mut OLD: core::mem::MaybeUninit<libc::sigaction> = core::mem::MaybeUninit::uninit();

    /// Pages [p, p + n) in every window: read-only, or read-write.
    pub fn set(p: usize, n: usize, write: bool) {
        let prot = if write { libc::PROT_READ | libc::PROT_WRITE } else { libc::PROT_READ };
        for w in PHYSICAL_WINDOWS {
            let host = crate::memory::host(w + (p as u32) * PAGE);
            unsafe { libc::mprotect(host as *mut libc::c_void, n * PAGE as usize, prot) };
        }
    }

    unsafe fn chain(sig: libc::c_int, info: *mut libc::siginfo_t, uctx: *mut libc::c_void) {
        unsafe {
            let old = (*core::ptr::addr_of!(OLD)).assume_init_ref();
            if old.sa_flags & libc::SA_SIGINFO != 0 && old.sa_sigaction > 1 {
                let h: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) = core::mem::transmute(old.sa_sigaction);
                h(sig, info, uctx);
            } else if old.sa_sigaction > 1 {
                let h: extern "C" fn(libc::c_int) = core::mem::transmute(old.sa_sigaction);
                h(sig);
            } else {
                let mut dfl: libc::sigaction = core::mem::zeroed();
                dfl.sa_sigaction = libc::SIG_DFL;
                libc::sigaction(sig, &dfl, core::ptr::null_mut());
            }
        }
    }

    extern "C" fn on_segv(sig: libc::c_int, info: *mut libc::siginfo_t, uctx: *mut libc::c_void) {
        unsafe {
            if on_fault((*info).si_addr() as usize) {
                return;
            }
            chain(sig, info, uctx);
        }
    }

    pub fn install() -> bool {
        unsafe {
            let mut sa: libc::sigaction = core::mem::zeroed();
            sa.sa_sigaction = on_segv as *const () as usize;
            sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_NODEFER;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(libc::SIGSEGV, &sa, (*core::ptr::addr_of_mut!(OLD)).as_mut_ptr()) == 0
        }
    }
}

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
mod sys {
    use super::*;
    use windows_sys::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
    use windows_sys::Win32::System::Diagnostics::Debug::{AddVectoredExceptionHandler, EXCEPTION_POINTERS};
    use windows_sys::Win32::System::Memory::{PAGE_READONLY, PAGE_READWRITE, VirtualProtect};

    const CONTINUE_EXECUTION: i32 = -1;
    const CONTINUE_SEARCH: i32 = 0;

    /// Pages [p, p + n) in every window: read-only, or read-write.
    pub fn set(p: usize, n: usize, write: bool) {
        let prot = if write { PAGE_READWRITE } else { PAGE_READONLY };
        for w in PHYSICAL_WINDOWS {
            let host = crate::memory::host(w + (p as u32) * PAGE);
            let mut old = 0;
            unsafe { VirtualProtect(host as *const _, n * PAGE as usize, prot, &mut old) };
        }
    }

    unsafe extern "system" fn on_exception(info: *mut EXCEPTION_POINTERS) -> i32 {
        // Every exception of the process passes here (Rust panics too): only
        // writes ([0] is 1) that were refused can be ours.
        let rec = unsafe { &*(*info).ExceptionRecord };
        let write = rec.ExceptionCode == EXCEPTION_ACCESS_VIOLATION && rec.NumberParameters >= 2 && rec.ExceptionInformation[0] == 1;
        if write && on_fault(rec.ExceptionInformation[1]) { CONTINUE_EXECUTION } else { CONTINUE_SEARCH }
    }

    /// In front of the handlers there are (the platform's fault reporter).
    pub fn install() -> bool {
        unsafe { !AddVectoredExceptionHandler(1, Some(on_exception)).is_null() }
    }
}

#[cfg(not(all(any(target_os = "linux", target_os = "windows"), target_arch = "x86_64")))]
mod sys {
    pub fn set(_p: usize, _n: usize, _write: bool) {}
    pub fn install() -> bool {
        false
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "windows"), target_arch = "x86_64"))]
mod tests {
    use super::*;
    use crate::memory::{self, physical, st8, st32};

    /// Page-aligned physical memory nothing else shares (pages: n).
    fn pages_alloc(n: u32) -> u32 {
        memory::init().unwrap();
        crate::heap::physical().alloc(n * PAGE, PAGE)
    }

    #[test]
    fn cpu_writes_mark_pages_until_protected_again() {
        assert!(install());
        let a = pages_alloc(4);
        let (s, e) = (physical(a), physical(a) + 4 * PAGE);
        // A texture over pages 1..3 (straddling: starts mid page 1, ends mid page 3).
        let (ts, te) = (s + PAGE + 100, s + 3 * PAGE - 100);
        let g = snapshot();
        protect(ts, te);
        assert!(!written_since(ts, te, g));
        // Writes outside its pages don't count.
        unsafe { st32(a, 1) };
        unsafe { st32(a + 3 * PAGE + 8, 2) };
        assert!(!written_since(ts, te, g));
        // The first write to a closed page faults, lands, and marks it.
        unsafe { st32(a + PAGE + 4, 0x1234_5678) };
        assert_eq!(unsafe { memory::ld32(a + PAGE + 4) }, 0x1234_5678);
        assert!(written_since(ts, te, g));
        assert!(cpu_written_since(ts, te, g));
        // Through another physical window, the same page.
        let g2 = snapshot();
        protect(ts, te);
        let other = 0xE000_0000 | physical(a);
        assert_ne!(other, a);
        unsafe { st8(other + 2 * PAGE + 7, 0xAB) };
        assert_eq!(unsafe { memory::ld8(a + 2 * PAGE + 7) }, 0xAB);
        assert!(written_since(ts, te, g2));
        // Re-protected and untouched: clean again.
        let g3 = snapshot();
        protect(ts, te);
        assert!(!written_since(ts, te, g3));
        // An unaligned store straddling pages 0/1 (page 1 closed).
        unsafe { std::ptr::write_unaligned(memory::host(a + PAGE - 2) as *mut u32, 0xDEAD_BEEF) };
        assert!(written_since(ts, te, g3));
        assert!(written_since(s, e, g3));
        unprotect(s, e);
        crate::heap::physical().free(a);
    }

    #[test]
    fn other_threads_and_gpu_marks() {
        assert!(install());
        let a = pages_alloc(2);
        let (s, e) = (physical(a), physical(a) + 2 * PAGE);
        let g = snapshot();
        protect(s, e);
        let addr = a;
        std::thread::spawn(move || {
            for i in 0..64u32 {
                unsafe { st32(addr + PAGE + i * 4, i) };
            }
        })
        .join()
        .unwrap();
        assert!(written_since(s, e, g));
        assert_eq!(unsafe { memory::ld32(a + PAGE + 63 * 4) }, 63);
        // Many threads hammering the same closed page at once.
        let g = snapshot();
        protect(s, e);
        let hs: Vec<_> = (0..8u32)
            .map(|t| {
                std::thread::spawn(move || {
                    for i in 0..256u32 {
                        unsafe { st32(addr + (i % 1024) * 4, t) };
                    }
                })
            })
            .collect();
        for h in hs {
            h.join().unwrap();
        }
        assert!(written_since(s, s + PAGE, g));
        // GPU writes (no fault) are marked by the renderer, not as CPU writes.
        let g = snapshot();
        protect(s, e);
        assert!(!written_since(s, e, g));
        mark_written(s + PAGE + 16, s + PAGE + 32);
        assert!(written_since(s, e, g));
        assert!(!cpu_written_since(s, e, g));
        assert!(!written_since(s, s + PAGE, g));
        unprotect(s, e);
        crate::heap::physical().free(a);
    }
}
