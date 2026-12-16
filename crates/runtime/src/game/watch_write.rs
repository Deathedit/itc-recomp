//! ITC_WATCH_WRITE=path[:len][@frame],...: which code writes a guest address
//! (a debugging aid for finding per-frame state, docs/framerate.md).
//!
//! At game frame `frame` (default 0; counted by the frame tick of
//! game/framerate.rs) each path is resolved like an ITC_PEEK path
//! (`826C2E34*100` = the pointer at 826C2E34, + 0x100) and its host page is
//! made read-only (up to 8 watches). A write fault on such a page that lands
//! in [addr, addr+len) (len hex, default 4) records the host instruction
//! pointer and the guest back chain (LR and three return addresses); the
//! faulting instruction then runs once with the page open (trap flag), as
//! the XMA register page does. Every 5 s the log lists the writers per
//! watch, with pcs relative to the executable's load address (`addr2line -f
//! -e target/release/itc 0x...` names the host function). Linux x86-64 only.

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod imp {
    use std::cell::Cell;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

    static mut OLD: [core::mem::MaybeUninit<libc::sigaction>; 2] = [core::mem::MaybeUninit::uninit(), core::mem::MaybeUninit::uninit()];
    const WATCHES: usize = 8;
    static NWATCH: AtomicUsize = AtomicUsize::new(0);
    static PAGE: [AtomicUsize; WATCHES] = [const { AtomicUsize::new(0) }; WATCHES];
    static LO: [AtomicUsize; WATCHES] = [const { AtomicUsize::new(0) }; WATCHES];
    static HI: [AtomicUsize; WATCHES] = [const { AtomicUsize::new(0) }; WATCHES];
    static GUEST: [AtomicU32; WATCHES] = [const { AtomicU32::new(0) }; WATCHES];
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    static BUSY: AtomicBool = AtomicBool::new(false);
    const SLOTS: usize = 512;
    static PCS: [AtomicUsize; SLOTS] = [const { AtomicUsize::new(0) }; SLOTS];
    static WHICH: [AtomicUsize; SLOTS] = [const { AtomicUsize::new(0) }; SLOTS];
    static CHAINS: [[AtomicU32; 4]; SLOTS] = [const { [const { AtomicU32::new(0) }; 4] }; SLOTS];
    static COUNTS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
    static OTHER: AtomicU64 = AtomicU64::new(0);
    /// Range mode (`arm_range`): host pages [RLO, RHI) are watched as one,
    /// and only stores leaving a big-endian word in [VLO, VHI] are recorded.
    static RLO: AtomicUsize = AtomicUsize::new(0);
    static RHI: AtomicUsize = AtomicUsize::new(0);
    static VLO: AtomicU32 = AtomicU32::new(0);
    static VHI: AtomicU32 = AtomicU32::new(0);
    static RARMED: AtomicBool = AtomicBool::new(false);
    static RSEEN: AtomicU64 = AtomicU64::new(0);

    thread_local! {
        /// The page this thread opened for one instruction (0: none).
        static STEPPING: Cell<usize> = const { Cell::new(0) };
        /// Range mode: the faulting address, pc and chain, recorded after the step.
        static RPEND: Cell<(usize, usize, [u32; 4])> = const { Cell::new((0, 0, [0; 4])) };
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

    fn record(w: usize, pc: usize, chain: [u32; 4]) {
        // Called with BUSY held: no other thread records at the same time.
        let h = chain.iter().fold((pc >> 2) ^ w, |h, &a| h.wrapping_mul(31) ^ (a as usize >> 2));
        let mut i = h % SLOTS;
        let same = |i: usize| WHICH[i].load(Ordering::Relaxed) == w && (0..4).all(|k| CHAINS[i][k].load(Ordering::Relaxed) == chain[k]);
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
                WHICH[i].store(w, Ordering::Relaxed);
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
            let page = addr & !4095;
            if !uctx.is_null() && RARMED.load(Ordering::Acquire) && addr >= RLO.load(Ordering::Relaxed) && addr < RHI.load(Ordering::Relaxed) {
                while BUSY.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
                    core::hint::spin_loop();
                }
                let uc = uctx as *mut libc::ucontext_t;
                let pc = (*uc).uc_mcontext.gregs[libc::REG_RIP as usize] as usize;
                let ctx = crate::kernel::thread::current_ctx_if_any();
                let mut chain = [0u32; 4];
                if !ctx.is_null() {
                    for (k, a) in crate::debug::back_chain((*ctx).lr as u32, (*ctx).r[1] as u32, 3).into_iter().take(4).enumerate() {
                        chain[k] = a;
                    }
                }
                RPEND.with(|c| c.set((addr, pc, chain)));
                libc::mprotect(page as *mut _, 4096, libc::PROT_READ | libc::PROT_WRITE);
                STEPPING.with(|s| s.set(page));
                (*uc).uc_mcontext.gregs[libc::REG_EFL as usize] |= 0x100;
                return;
            }
            let n = NWATCH.load(Ordering::Acquire);
            if uctx.is_null() || !(0..n).any(|w| PAGE[w].load(Ordering::Relaxed) == page) {
                chain(0, sig, info, uctx);
                return;
            }
            while BUSY.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
                core::hint::spin_loop();
            }
            let uc = uctx as *mut libc::ucontext_t;
            let pc = (*uc).uc_mcontext.gregs[libc::REG_RIP as usize] as usize;
            let mut hit = false;
            for w in 0..n {
                if addr + 8 > LO[w].load(Ordering::Relaxed) && addr < HI[w].load(Ordering::Relaxed) {
                    let ctx = crate::kernel::thread::current_ctx_if_any();
                    let mut chain = [0u32; 4];
                    if !ctx.is_null() {
                        for (k, a) in crate::debug::back_chain((*ctx).lr as u32, (*ctx).r[1] as u32, 3).into_iter().take(4).enumerate() {
                            chain[k] = a;
                        }
                    }
                    record(w, pc, chain);
                    hit = true;
                }
            }
            if !hit {
                OTHER.fetch_add(1, Ordering::Relaxed);
            }
            libc::mprotect(page as *mut _, 4096, libc::PROT_READ | libc::PROT_WRITE);
            STEPPING.with(|s| s.set(page));
            (*uc).uc_mcontext.gregs[libc::REG_EFL as usize] |= 0x100;
        }
    }

    extern "C" fn on_trap(sig: libc::c_int, info: *mut libc::siginfo_t, uctx: *mut libc::c_void) {
        unsafe {
            let page = STEPPING.with(|s| s.get());
            if page == 0 || uctx.is_null() {
                chain(1, sig, info, uctx);
                return;
            }
            STEPPING.with(|s| s.set(0));
            let uc = uctx as *mut libc::ucontext_t;
            (*uc).uc_mcontext.gregs[libc::REG_EFL as usize] &= !0x100;
            let (addr, pc, chain) = RPEND.with(|c| c.replace((0, 0, [0; 4])));
            if addr != 0 {
                let w = u32::from_be(core::ptr::read_unaligned((addr & !3) as *const u32));
                RSEEN.fetch_add(1, Ordering::Relaxed);
                if w >= VLO.load(Ordering::Relaxed) && w <= VHI.load(Ordering::Relaxed) {
                    record(WATCHES - 1, pc, chain);
                }
                if RARMED.load(Ordering::Acquire) {
                    libc::mprotect(page as *mut _, 4096, libc::PROT_READ);
                }
                BUSY.store(false, Ordering::Release);
                return;
            }
            libc::mprotect(page as *mut _, 4096, libc::PROT_READ);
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
        let w = NWATCH.load(Ordering::Acquire);
        if w >= WATCHES {
            return;
        }
        let host = crate::memory::host(guest) as usize;
        LO[w].store(host, Ordering::Relaxed);
        HI[w].store(host + len as usize, Ordering::Relaxed);
        GUEST[w].store(guest, Ordering::Relaxed);
        PAGE[w].store(host & !4095, Ordering::Relaxed);
        NWATCH.store(w + 1, Ordering::Release);
        unsafe {
            if !INSTALLED.swap(true, Ordering::AcqRel) {
                for (idx, (sig, h)) in [(libc::SIGSEGV, on_segv as *const () as usize), (libc::SIGTRAP, on_trap as *const () as usize)].into_iter().enumerate() {
                    let mut sa: libc::sigaction = core::mem::zeroed();
                    sa.sa_sigaction = h;
                    sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_NODEFER;
                    libc::sigemptyset(&mut sa.sa_mask);
                    let old = (*core::ptr::addr_of_mut!(OLD))[idx].as_mut_ptr();
                    libc::sigaction(sig, &sa, old);
                }
                spawn_reporter();
            }
            libc::mprotect((host & !4095) as *mut _, 4096, libc::PROT_READ);
        }
        tracing::info!("[watch-write] #{w}: watching {guest:08X} (+{len:X})");
    }

    pub fn arm_range(guest_lo: u32, guest_hi: u32, vlo: u32, vhi: u32) {
        let lo = crate::memory::host(guest_lo) as usize & !4095;
        let hi = (crate::memory::host(guest_hi) as usize + 4095) & !4095;
        RLO.store(lo, Ordering::Relaxed);
        RHI.store(hi, Ordering::Relaxed);
        VLO.store(vlo, Ordering::Relaxed);
        VHI.store(vhi, Ordering::Relaxed);
        GUEST[WATCHES - 1].store(guest_lo, Ordering::Relaxed);
        unsafe {
            if !INSTALLED.swap(true, Ordering::AcqRel) {
                for (idx, (sig, h)) in [(libc::SIGSEGV, on_segv as *const () as usize), (libc::SIGTRAP, on_trap as *const () as usize)].into_iter().enumerate() {
                    let mut sa: libc::sigaction = core::mem::zeroed();
                    sa.sa_sigaction = h;
                    sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK | libc::SA_NODEFER;
                    libc::sigemptyset(&mut sa.sa_mask);
                    let old = (*core::ptr::addr_of_mut!(OLD))[idx].as_mut_ptr();
                    libc::sigaction(sig, &sa, old);
                }
                spawn_reporter();
            }
            RARMED.store(true, Ordering::Release);
            libc::mprotect(lo as *mut _, hi - lo, libc::PROT_READ);
        }
        tracing::info!("[watch-write] range {guest_lo:08X}-{guest_hi:08X}, values {vlo:08X}-{vhi:08X}");
    }

    pub fn disarm_range() {
        if !RARMED.swap(false, Ordering::AcqRel) {
            return;
        }
        while BUSY.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            core::hint::spin_loop();
        }
        let (lo, hi) = (RLO.load(Ordering::Relaxed), RHI.load(Ordering::Relaxed));
        unsafe { libc::mprotect(lo as *mut _, hi - lo, libc::PROT_READ | libc::PROT_WRITE) };
        BUSY.store(false, Ordering::Release);
        tracing::info!("[watch-write] range off after {} stores", RSEEN.load(Ordering::Relaxed));
    }

    fn spawn_reporter() {
        let bias = load_bias();
        let _ = std::thread::Builder::new().name("watch-write".into()).spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(5));
            let mut v: Vec<(usize, usize, [u32; 4], u64)> = (0..SLOTS)
                .filter_map(|i| {
                    let pc = PCS[i].load(Ordering::Relaxed);
                    let chain = core::array::from_fn(|k| CHAINS[i][k].load(Ordering::Relaxed));
                    (pc != 0).then(|| (WHICH[i].load(Ordering::Relaxed), pc, chain, COUNTS[i].load(Ordering::Relaxed)))
                })
                .collect();
            v.sort_by(|a, b| a.0.cmp(&b.0).then(b.3.cmp(&a.3)));
            let mut s = String::new();
            for (w, pc, chain, n) in v {
                let c: Vec<String> = chain.iter().filter(|&&a| a != 0).map(|&a| crate::debug::describe(a)).collect();
                s.push_str(&format!("\n    #{w} {:08X}: 0x{:x} x{n} < {}", GUEST[w].load(Ordering::Relaxed), pc - bias, c.join(" < ")));
            }
            tracing::info!("[watch-write] writers:{s}\n    (other writes on the pages: {})", OTHER.load(Ordering::Relaxed));
        });
    }
}

use std::sync::Mutex;

/// Range mode (debug; Linux x86-64 only): records stores into guest
/// `[lo, hi)` that leave a word in `[vlo, vhi]`, until `disarm_range`.
pub fn arm_range(lo: u32, hi: u32, vlo: u32, vhi: u32) {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    imp::arm_range(lo, hi, vlo, vhi);
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = (lo, hi, vlo, vhi);
}

pub fn disarm_range() {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    imp::disarm_range();
}

static PENDING: Mutex<Vec<(Vec<u32>, u32, u64)>> = Mutex::new(Vec::new());

/// Reads ITC_WATCH_WRITE; true when set.
pub fn init() -> bool {
    let Ok(spec) = std::env::var("ITC_WATCH_WRITE") else { return false };
    let mut v = Vec::new();
    for item in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let (s, frame) = match item.split_once('@') {
            Some((s, f)) => (s, f.parse().unwrap_or(0)),
            None => (item, 0),
        };
        let (path, len) = match s.split_once(':') {
            Some((p, l)) => (p, u32::from_str_radix(l.trim_start_matches("0x"), 16).unwrap_or(4)),
            None => (s, 4),
        };
        match path.split('*').map(|p| u32::from_str_radix(p.trim().trim_start_matches("0x"), 16).ok()).collect::<Option<Vec<u32>>>() {
            Some(parts) => v.push((parts, len, frame)),
            None => tracing::warn!("[watch-write] bad path {path}"),
        }
    }
    let any = !v.is_empty();
    *PENDING.lock().unwrap() = v;
    any
}

/// From the frame tick.
pub fn frame(n: u64) {
    let mut g = PENDING.lock().unwrap();
    if g.is_empty() {
        return;
    }
    g.retain(|(path, len, at)| {
        if n < *at {
            return true;
        }
        let mut a = Some(path[0]);
        for off in &path[1..] {
            a = a
                .filter(|&a| a & 3 == 0 && crate::memory::readable(a))
                .map(|a| unsafe { crate::memory::ld32(a) }.wrapping_add(*off));
        }
        let Some(a) = a.filter(|&a| crate::memory::readable(a)) else { return true };
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        imp::arm(a, *len);
        #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
        tracing::warn!("[watch-write] {a:08X}: only on Linux x86-64 ({len})");
        false
    });
}
