//! What differs between Linux and Windows: the guest address space (a fixed
//! reservation with the physical windows aliasing one section), page
//! protection, the fault handler, FPU flags, and small process helpers.

#[cfg(unix)]
mod linux;
#[cfg(unix)]
pub use linux::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

/// The console's 512 MiB of physical memory, seen through three windows.
pub const PHYSICAL_SIZE: usize = 0x2000_0000;
pub const PHYSICAL_WINDOWS: [u32; 3] = [0xA000_0000, 0xC000_0000, 0xE000_0000];
/// Guest null pointers fault: the first 64 KiB are closed.
pub const NULL_GUARD: usize = 0x1_0000;

/// Page access for `protect`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    None,
    Read,
    ReadWrite,
}

/// Sets MXCSR DAZ (bit 6) and FTZ (bit 15) for the calling thread, as the
/// guest's VMX unit flushes denormals. The rounding mode is left alone.
pub fn set_guest_fpu_flags() {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        let mut csr: u32 = 0;
        core::arch::asm!("stmxcsr [{}]", in(reg) &mut csr, options(nostack));
        csr |= (1 << 6) | (1 << 15);
        core::arch::asm!("ldmxcsr [{}]", in(reg) &csr, options(nostack));
    }
}

/// The calling thread's MXCSR (tests).
pub fn mxcsr() -> u32 {
    #[cfg(target_arch = "x86_64")]
    unsafe {
        let mut csr: u32 = 0;
        core::arch::asm!("stmxcsr [{}]", in(reg) &mut csr, options(nostack));
        csr
    }
    #[cfg(not(target_arch = "x86_64"))]
    0
}

/// 100 ns intervals since 1601-01-01 (a FILETIME), the console's system time.
pub fn system_time() -> u64 {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    116_444_736_000_000_000u64 + now.as_nanos() as u64 / 100
}
