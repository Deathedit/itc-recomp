//! Linux: mmap with MAP_FIXED_NOREPLACE, a memfd for the physical windows,
//! a SIGSEGV/SIGBUS handler that names guest addresses.

use super::{Access, NULL_GUARD, PHYSICAL_SIZE, PHYSICAL_WINDOWS};
use anyhow::{Result, bail};
use std::sync::atomic::{AtomicPtr, AtomicUsize, Ordering};

fn host(guest: u64) -> *mut libc::c_void {
    (abi::GUEST_BASE as u64 + guest) as *mut libc::c_void
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// Reserves `[GUEST_BASE, FUNC_TABLE_BASE + FUNC_TABLE_SIZE)` at its fixed
/// address and maps it: ordinary memory below 0xA0000000, one 512 MiB memfd
/// in each physical window (so writes through one show in the others), the
/// function table zeroed, and the first 64 KiB closed.
pub fn reserve_address_space() -> Result<()> {
    let total = abi::FUNC_TABLE_BASE + abi::FUNC_TABLE_SIZE - abi::GUEST_BASE;
    unsafe {
        let at = libc::mmap(
            abi::GUEST_BASE as *mut libc::c_void,
            total,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | libc::MAP_FIXED_NOREPLACE,
            -1,
            0,
        );
        if at == libc::MAP_FAILED {
            bail!("can't reserve the guest address space at {:#x} (errno {})", abi::GUEST_BASE, errno());
        }
        if at as usize != abi::GUEST_BASE {
            // An old kernel without MAP_FIXED_NOREPLACE treats it as a hint.
            libc::munmap(at, total);
            bail!("the guest address space landed at {at:p}, not {:#x}", abi::GUEST_BASE);
        }
        let rw = libc::PROT_READ | libc::PROT_WRITE;
        let anon = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | libc::MAP_FIXED;
        if libc::mmap(host(0), PHYSICAL_WINDOWS[0] as usize, rw, anon, -1, 0) != host(0) {
            bail!("can't map guest memory below the physical windows (errno {})", errno());
        }
        let fd = libc::memfd_create(c"itc-physical".as_ptr(), libc::MFD_CLOEXEC);
        if fd < 0 {
            bail!("memfd_create failed (errno {})", errno());
        }
        if libc::ftruncate(fd, PHYSICAL_SIZE as libc::off_t) != 0 {
            libc::close(fd);
            bail!("ftruncate of the physical memfd failed (errno {})", errno());
        }
        for w in PHYSICAL_WINDOWS {
            let p = host(w as u64);
            if libc::mmap(p, PHYSICAL_SIZE, rw, libc::MAP_SHARED | libc::MAP_FIXED, fd, 0) != p {
                let e = errno();
                libc::close(fd);
                bail!("can't map the physical window {w:#x} (errno {e})");
            }
        }
        libc::close(fd); // the mappings keep it
        let table = abi::FUNC_TABLE_BASE as *mut libc::c_void;
        if libc::mmap(table, abi::FUNC_TABLE_SIZE, rw, anon, -1, 0) != table {
            bail!("can't map the function table (errno {})", errno());
        }
        if libc::mprotect(host(0), NULL_GUARD, libc::PROT_NONE) != 0 {
            bail!("can't close the null page (errno {})", errno());
        }
    }
    Ok(())
}

pub fn protect(guest: u32, size: usize, access: Access) -> bool {
    let prot = match access {
        Access::None => libc::PROT_NONE,
        Access::Read => libc::PROT_READ,
        Access::ReadWrite => libc::PROT_READ | libc::PROT_WRITE,
    };
    unsafe { libc::mprotect(host(guest as u64), size, prot) == 0 }
}

/// What the fault handler tells the runtime: the host address and, inside
/// guest memory, the guest address.
pub struct Fault {
    pub host: usize,
    pub guest: Option<u32>,
    pub signal: i32,
    /// Host instruction pointer, if known.
    pub pc: usize,
}

pub type FaultReporter = fn(&Fault);

static REPORTER: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());
static OLD_SEGV: AtomicUsize = AtomicUsize::new(0);
static OLD_BUS: AtomicUsize = AtomicUsize::new(0);
static mut OLD_ACTIONS: [core::mem::MaybeUninit<libc::sigaction>; 2] =
    [core::mem::MaybeUninit::uninit(), core::mem::MaybeUninit::uninit()];

extern "C" fn on_fault(sig: libc::c_int, info: *mut libc::siginfo_t, uctx: *mut libc::c_void) {
    unsafe {
        let addr = (*info).si_addr() as usize;
        let guest = (addr >= abi::GUEST_BASE && addr < abi::GUEST_BASE + abi::GUEST_SIZE)
            .then(|| (addr - abi::GUEST_BASE) as u32);
        let mut pc = 0usize;
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        if !uctx.is_null() {
            let uc = uctx as *mut libc::ucontext_t;
            pc = (*uc).uc_mcontext.gregs[libc::REG_RIP as usize] as usize;
        }
        let _ = uctx;
        let idx = if sig == libc::SIGSEGV { 0 } else { 1 };
        let set = if idx == 0 { &OLD_SEGV } else { &OLD_BUS };
        let r = REPORTER.load(Ordering::Acquire);
        if guest.is_some() && !r.is_null() {
            let f: FaultReporter = core::mem::transmute(r);
            f(&Fault { host: addr, guest, signal: sig, pc });
        }
        // Back to the previous handler (std's stack-overflow check, or the
        // default): the faulting instruction runs again and ends the process.
        if set.load(Ordering::Acquire) != 0 {
            let old = (*core::ptr::addr_of!(OLD_ACTIONS))[idx].assume_init_ref();
            if guest.is_none() && old.sa_flags & libc::SA_SIGINFO != 0 && old.sa_sigaction > 1 {
                let h: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
                    core::mem::transmute(old.sa_sigaction);
                h(sig, info, uctx);
                return;
            }
        }
        let mut dfl: libc::sigaction = core::mem::zeroed();
        dfl.sa_sigaction = libc::SIG_DFL;
        libc::sigaction(sig, &dfl, core::ptr::null_mut());
    }
}

/// Installs the SIGSEGV/SIGBUS handler. `report` runs (in the signal
/// handler) for faults inside guest memory.
pub fn install_fault_handler(report: FaultReporter) {
    REPORTER.store(report as *mut (), Ordering::Release);
    unsafe {
        for (idx, sig) in [libc::SIGSEGV, libc::SIGBUS].into_iter().enumerate() {
            let mut sa: libc::sigaction = core::mem::zeroed();
            sa.sa_sigaction = on_fault as *const () as usize;
            sa.sa_flags = libc::SA_SIGINFO | libc::SA_ONSTACK;
            libc::sigemptyset(&mut sa.sa_mask);
            let old = (*core::ptr::addr_of_mut!(OLD_ACTIONS))[idx].as_mut_ptr();
            if libc::sigaction(sig, &sa, old) == 0 {
                if idx == 0 { &OLD_SEGV } else { &OLD_BUS }.store(1, Ordering::Release);
            }
        }
    }
}

/// Writes straight to stderr (async-signal-safe).
pub fn raw_stderr(s: &str) {
    unsafe {
        libc::write(2, s.as_ptr() as *const libc::c_void, s.len());
    }
}

pub fn debugger_attached() -> bool {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("TracerPid:"))
                .map(|l| l["TracerPid:".len()..].trim() != "0")
        })
        .unwrap_or(false)
}

/// Stops in the debugger, if one is attached.
pub fn breakpoint() {
    if debugger_attached() {
        unsafe {
            libc::raise(libc::SIGTRAP);
        }
    }
}

/// Where the module (the program or a library) holding `pc` is loaded.
pub fn module_base(pc: usize) -> Option<usize> {
    let mut info: libc::Dl_info = unsafe { core::mem::zeroed() };
    let found = pc != 0 && unsafe { libc::dladdr(pc as *const libc::c_void, &mut info) } != 0 && !info.dli_fbase.is_null();
    found.then_some(info.dli_fbase as usize)
}

/// Ends the process now, without running destructors under live threads.
/// Windows only (a release build has no console of its own).
pub fn attach_console() {}

/// Windows only: a message box when there's no console.
pub fn show_error(_text: &str) {}

pub fn exit_now(code: i32) -> ! {
    unsafe { libc::_exit(code) }
}

/// Wakes threads in `wait_while_equal` on this word.
pub fn wake_all(word: &std::sync::atomic::AtomicU32) {
    unsafe {
        libc::syscall(libc::SYS_futex, word.as_ptr(), 1 | 128, i32::MAX);
    }
}

/// Sleeps while `*word == value` (or until `timeout_ms`, or spuriously).
pub fn wait_while_equal(word: &std::sync::atomic::AtomicU32, value: u32, timeout_ms: u32) {
    let ts = libc::timespec {
        tv_sec: (timeout_ms / 1000) as libc::time_t,
        tv_nsec: ((timeout_ms % 1000) * 1_000_000) as libc::c_long,
    };
    unsafe {
        libc::syscall(libc::SYS_futex, word.as_ptr(), 128, value, &ts);
    }
}
