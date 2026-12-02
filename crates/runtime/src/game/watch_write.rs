//! ITC_WATCH_WRITE=path[:len][@frame]: which code writes a guest address (a
//! debugging aid for finding per-frame state, docs/framerate.md).
//!
//! At game frame `frame` (default 0; counted by the frame tick of
//! game/framerate.rs) the path is resolved like an ITC_PEEK path
//! (`826C2E34*100` = the pointer at 826C2E34, + 0x100) and its host page is
//! made read-only. A write fault on that page that lands in [addr, addr+len)
//! (len default 4) records the host instruction pointer; the faulting
//! instruction then runs once with the page open (trap flag), as the XMA
//! register page does. Every 5 s the log lists `[watch-write] pc 0x... xN`
//! with pc relative to the executable's load address: `addr2line -f -e
//! target/release/itc 0x...` names the guest function and the line of
//! generated/guest-NN/src/lib.rs, whose `// ADDR: insn` comment above it is
//! the guest store. Linux x86-64 only.

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod imp {
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

    static mut OLD: [core::mem::MaybeUninit<libc::sigaction>; 2] = [core::mem::MaybeUninit::uninit(), core::mem::MaybeUninit::uninit()];
    static PAGE: AtomicUsize = AtomicUsize::new(0);
    static LO: AtomicUsize = AtomicUsize::new(0);
    static HI: AtomicUsize = AtomicUsize::new(0);
    static BUSY: AtomicBool = AtomicBool::new(false);
    const SLOTS: usize = 256;
    static PCS: [AtomicUsize; SLOTS] = [const { AtomicUsize::new(0) }; SLOTS];
    /// The guest LR at the write and the next return addresses up the back
    /// chain (the callers of the guest function that wrote).
    static CHAINS: [[AtomicU32; 4]; SLOTS] = [const { [const { AtomicU32::new(0) }; 4] }; SLOTS];
    static COUNTS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
    static OTHER: AtomicU64 = AtomicU64::new(0);

    thread_local! {
        static STEPPING: Cell<bool> = const { Cell::new(false) };
    }

    unsafe fn chain(idx: usize, sig: libc::c_int, info: *mut libc::siginfo_t, uctx: *mut libc::c_void) {
        unsafe {
            let old = (*core::ptr::addr_of!(OLD))[idx].assume_init_ref();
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
                libc::raise(sig);
            }
        }
    }

    fn record(pc: usize, chain: [u32; 4]) {
        // Called with BUSY held: no other thread records at the same time.
        let h = chain.iter().fold(pc >> 2, |h, &a| h.wrapping_mul(31) ^ (a as usize >> 2));
        let mut i = h % SLOTS;
        let same = |i: usize| (0..4).all(|k| CHAINS[i][k].load(Ordering::Relaxed) == chain[k]);
        for _ in 0..SLOTS {
            let cur = PCS[i].load(Ordering::Relaxed);
            if cur == pc && same(i) {
                COUNTS[i].fetch_add(1, Ordering::Relaxed);
                return;
            }
            if cur == 0 {
                for k in 0..4 {
                    CHAINS[i][k].store(chain[k], Ordering::Relaxed);
                }
                PCS[i].store(pc, Ordering::Relaxed);
                COUNTS[i].fetch_add(1, Ordering::Relaxed);
                return;
            }
            i = (i + 1) % SLOTS;
        }
    }

    extern "C" fn on_segv(sig: libc::c_int, info: *mut libc::siginfo_t, uctx: *mut libc::c_void) {
        unsafe {
            let addr = (*info).si_addr() as usize;
            let page = PAGE.load(Ordering::Relaxed);
            if page == 0 || addr < page || addr >= page + 4096 || uctx.is_null() {
                chain(0, sig, info, uctx);
                return;
            }
            while BUSY.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
                core::hint::spin_loop();
            }
            let uc = uctx as *mut libc::ucontext_t;
            let pc = (*uc).uc_mcontext.gregs[libc::REG_RIP as usize] as usize;
            if addr + 8 > LO.load(Ordering::Relaxed) && addr < HI.load(Ordering::Relaxed) {
                let ctx = crate::kernel::thread::current_ctx_if_any();
                let mut chain = [0u32; 4];
                if !ctx.is_null() {
                    for (k, a) in crate::debug::back_chain((*ctx).lr as u32, (*ctx).r[1] as u32, 3).into_iter().take(4).enumerate() {
                        chain[k] = a;
                    }
                }
                record(pc, chain);
            } else {
                OTHER.fetch_add(1, Ordering::Relaxed);
            }
            libc::mprotect(page as *mut _, 4096, libc::PROT_READ | libc::PROT_WRITE);
            STEPPING.with(|s| s.set(true));
            (*uc).uc_mcontext.gregs[libc::REG_EFL as usize] |= 0x100;
        }
    }

    extern "C" fn on_trap(sig: libc::c_int, info: *mut libc::siginfo_t, uctx: *mut libc::c_void) {
        unsafe {
            if !STEPPING.with(|s| s.get()) || uctx.is_null() {
                chain(1, sig, info, uctx);
                return;
            }
            STEPPING.with(|s| s.set(false));
            let uc = uctx as *mut libc::ucontext_t;
            (*uc).uc_mcontext.gregs[libc::REG_EFL as usize] &= !0x100;
            libc::mprotect(PAGE.load(Ordering::Relaxed) as *mut _, 4096, libc::PROT_READ);
            BUSY.store(false, Ordering::Release);
        }
    }

    /// The executable's load bias (its first mapping at file offset 0).
    fn load_bias() -> usize {
        let exe = std::fs::read_link("/proc/self/exe").unwrap_or_default();
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap_or_default();
        for l in maps.lines() {
            let f: Vec<&str> = l.split_whitespace().collect();
            if f.len() >= 6 && std::path::Path::new(f[5]) == exe && f[2] == "00000000" {
                if let Some((s, _)) = f[0].split_once('-') {
                    return usize::from_str_radix(s, 16).unwrap_or(0);
                }
            }
        }
        0
    }

    pub fn arm(guest: u32, len: u32) {
        let host = crate::memory::host(guest) as usize;
        LO.store(host, Ordering::Relaxed);
        HI.store(host + len as usize, Ordering::Relaxed);
        unsafe {
            for (idx, (sig, h)) in [(libc::SIGSEGV, on_segv as *const () as usize), (libc::SIGTRAP, on_trap as *const () as usize)].into_iter().enumerate() {
                let mut sa: libc::sigaction = core::mem::zeroed();
                sa.sa_sigaction = h;
                sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_NODEFER;
                libc::sigemptyset(&mut sa.sa_mask);
                let old = (*core::ptr::addr_of_mut!(OLD))[idx].as_mut_ptr();
                libc::sigaction(sig, &sa, old);
            }
            let page = host & !4095;
            PAGE.store(page, Ordering::Release);
            libc::mprotect(page as *mut _, 4096, libc::PROT_READ);
        }
        let bias = load_bias();
        tracing::info!("[watch-write] watching {guest:08X} (+{len}); pcs relative to {bias:#x}");
        let _ = std::thread::Builder::new().name("watch-write".into()).spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(5));
            let mut v: Vec<(usize, [u32; 4], u64)> = (0..SLOTS)
                .filter_map(|i| {
                    let pc = PCS[i].load(Ordering::Relaxed);
                    let chain = core::array::from_fn(|k| CHAINS[i][k].load(Ordering::Relaxed));
                    (pc != 0).then(|| (pc, chain, COUNTS[i].load(Ordering::Relaxed)))
                })
                .collect();
            v.sort_by(|a, b| b.2.cmp(&a.2));
            let list: Vec<String> = v
                .iter()
                .map(|(pc, chain, n)| {
                    let c: Vec<String> = chain.iter().filter(|&&a| a != 0).map(|&a| crate::debug::describe(a)).collect();
                    format!("\n    0x{:x} x{n} < {}", pc - bias, c.join(" < "))
                })
                .collect();
            tracing::info!(
                "[watch-write] {guest:08X}: {}\n    (other writes on the page: {})",
                list.join(""),
                OTHER.load(Ordering::Relaxed)
            );
        });
    }
}

use std::sync::Mutex;

static PENDING: Mutex<Option<(Vec<u32>, u32, u64)>> = Mutex::new(None);

/// Reads ITC_WATCH_WRITE; true when set.
pub fn init() -> bool {
    let Ok(spec) = std::env::var("ITC_WATCH_WRITE") else { return false };
    let (spec, frame) = match spec.split_once('@') {
        Some((s, f)) => (s.to_string(), f.parse().unwrap_or(0)),
        None => (spec, 0),
    };
    let (path, len) = match spec.split_once(':') {
        Some((p, l)) => (p.to_string(), u32::from_str_radix(l.trim_start_matches("0x"), 16).unwrap_or(4)),
        None => (spec, 4),
    };
    let Some(parts) = path.split('*').map(|p| u32::from_str_radix(p.trim().trim_start_matches("0x"), 16).ok()).collect::<Option<Vec<u32>>>()
    else {
        tracing::warn!("[watch-write] bad path {path}");
        return false;
    };
    *PENDING.lock().unwrap() = Some((parts, len, frame));
    true
}

/// From the frame tick.
pub fn frame(n: u64) {
    let mut g = PENDING.lock().unwrap();
    let Some((path, len, at)) = g.as_ref() else { return };
    if n < *at {
        return;
    }
    let mut a = Some(path[0]);
    for off in &path[1..] {
        a = a
            .filter(|&a| a & 3 == 0 && crate::memory::readable(a))
            .map(|a| unsafe { crate::memory::ld32(a) }.wrapping_add(*off));
    }
    let Some(a) = a.filter(|&a| crate::memory::readable(a)) else { return };
    let len = *len;
    *g = None;
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    imp::arm(a, len);
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    tracing::warn!("[watch-write] {a:08X}: only on Linux x86-64 ({len})");
}
