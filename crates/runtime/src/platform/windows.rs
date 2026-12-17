//! Windows: VirtualAlloc2 placeholders split at the physical windows, one
//! pagefile section mapped into each, a vectored exception handler that
//! reports faults (`gpu::watch` and `apu::xma` put theirs in front of it).

use super::{Access, NULL_GUARD, PHYSICAL_SIZE, PHYSICAL_WINDOWS};
use anyhow::{Result, bail};
use std::sync::atomic::{AtomicPtr, Ordering};
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::Debug::{
    AddVectoredExceptionHandler, EXCEPTION_POINTERS, IsDebuggerPresent,
};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, MEM_COMMIT, MEM_PRESERVE_PLACEHOLDER, MEM_RELEASE, MEM_REPLACE_PLACEHOLDER,
    MEM_RESERVE, MEM_RESERVE_PLACEHOLDER, MapViewOfFile3, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE,
    VirtualAlloc2, VirtualFree, VirtualProtect,
};

fn host(guest: u64) -> *mut core::ffi::c_void {
    (abi::GUEST_BASE as u64 + guest) as *mut core::ffi::c_void
}

/// What is already mapped in [start, start + size): each region's base,
/// size, kind and allocation base (a failed reservation's report).
fn in_the_way(start: usize, size: usize) -> String {
    use windows_sys::Win32::System::Memory::{MEMORY_BASIC_INFORMATION, MEM_FREE, VirtualQuery};
    let mut out = Vec::new();
    let mut at = start;
    while at < start + size && out.len() < 16 {
        let mut m: MEMORY_BASIC_INFORMATION = unsafe { core::mem::zeroed() };
        if unsafe { VirtualQuery(at as *const _, &mut m, core::mem::size_of::<MEMORY_BASIC_INFORMATION>()) } == 0 || m.RegionSize == 0 {
            break;
        }
        if m.State != MEM_FREE {
            let kind = match m.Type {
                0x100_0000 => "image",
                0x4_0000 => "mapped",
                _ => "private",
            };
            out.push(format!("{:#x}+{:#x} {kind} (allocated at {:#x}, state {:#x})", m.BaseAddress as usize, m.RegionSize, m.AllocationBase as usize, m.State));
        }
        at = m.BaseAddress as usize + m.RegionSize;
    }
    if out.is_empty() { "nothing".into() } else { out.join(", ") }
}

pub fn reserve_address_space() -> Result<()> {
    let total = abi::FUNC_TABLE_BASE + abi::FUNC_TABLE_SIZE - abi::GUEST_BASE;
    unsafe {
        let base = VirtualAlloc2(
            core::ptr::null_mut(),
            host(0),
            total,
            MEM_RESERVE | MEM_RESERVE_PLACEHOLDER,
            PAGE_NOACCESS,
            core::ptr::null_mut(),
            0,
        );
        if base != host(0) {
            let error = GetLastError();
            bail!("can't reserve the guest address space at {:#x} (error {error}); in the way: {}", abi::GUEST_BASE, in_the_way(abi::GUEST_BASE, total));
        }
        // Split: [0, A0) [A0, C0) [C0, E0) [E0, 4G) [table].
        let mut ok = VirtualFree(host(0), PHYSICAL_WINDOWS[0] as usize, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER) != 0;
        for w in PHYSICAL_WINDOWS {
            ok = ok && VirtualFree(host(w as u64), PHYSICAL_SIZE, MEM_RELEASE | MEM_PRESERVE_PLACEHOLDER) != 0;
        }
        if !ok {
            bail!("can't split the guest placeholder (error {})", GetLastError());
        }
        let commit = |at: *mut core::ffi::c_void, size: usize| {
            VirtualAlloc2(
                core::ptr::null_mut(),
                at,
                size,
                MEM_RESERVE | MEM_COMMIT | MEM_REPLACE_PLACEHOLDER,
                PAGE_READWRITE,
                core::ptr::null_mut(),
                0,
            ) == at
        };
        if !commit(host(0), PHYSICAL_WINDOWS[0] as usize) {
            bail!("can't commit guest memory below the physical windows (error {})", GetLastError());
        }
        let section = CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            core::ptr::null(),
            PAGE_READWRITE,
            0,
            PHYSICAL_SIZE as u32,
            core::ptr::null(),
        );
        if section.is_null() {
            bail!("can't create the physical section (error {})", GetLastError());
        }
        for w in PHYSICAL_WINDOWS {
            let v = MapViewOfFile3(
                section,
                core::ptr::null_mut(),
                host(w as u64),
                0,
                PHYSICAL_SIZE,
                MEM_REPLACE_PLACEHOLDER,
                PAGE_READWRITE,
                core::ptr::null_mut(),
                0,
            );
            if v.Value != host(w as u64) {
                CloseHandle(section);
                bail!("can't map the physical window {w:#x} (error {})", GetLastError());
            }
        }
        CloseHandle(section);
        if !commit(abi::FUNC_TABLE_BASE as *mut _, abi::FUNC_TABLE_SIZE) {
            bail!("can't commit the function table (error {})", GetLastError());
        }
        let mut old = 0;
        VirtualProtect(host(0), NULL_GUARD, PAGE_NOACCESS, &mut old);
    }
    Ok(())
}

pub fn protect(guest: u32, size: usize, access: Access) -> bool {
    let p = match access {
        Access::None => PAGE_NOACCESS,
        Access::Read => PAGE_READONLY,
        Access::ReadWrite => PAGE_READWRITE,
    };
    let mut old = 0;
    unsafe { VirtualProtect(host(guest as u64), size, p, &mut old) != 0 }
}

pub struct Fault {
    pub host: usize,
    pub guest: Option<u32>,
    pub signal: i32,
    pub pc: usize,
}

pub type FaultReporter = fn(&Fault);
static REPORTER: AtomicPtr<()> = AtomicPtr::new(core::ptr::null_mut());

unsafe extern "system" fn on_exception(info: *mut EXCEPTION_POINTERS) -> i32 {
    unsafe {
        let rec = &*(*info).ExceptionRecord;
        if rec.ExceptionCode as u32 == 0xC0000005 && rec.NumberParameters >= 2 {
            let addr = rec.ExceptionInformation[1];
            if addr >= abi::GUEST_BASE && addr < abi::GUEST_BASE + abi::GUEST_SIZE {
                let r = REPORTER.load(Ordering::Acquire);
                if !r.is_null() {
                    let f: FaultReporter = core::mem::transmute(r);
                    f(&Fault {
                        host: addr,
                        guest: Some((addr - abi::GUEST_BASE) as u32),
                        signal: 11,
                        pc: rec.ExceptionAddress as usize,
                    });
                }
            }
        }
    }
    0 // EXCEPTION_CONTINUE_SEARCH
}

pub fn install_fault_handler(report: FaultReporter) {
    REPORTER.store(report as *mut (), Ordering::Release);
    unsafe {
        AddVectoredExceptionHandler(1, Some(on_exception));
    }
}

pub fn raw_stderr(s: &str) {
    use std::io::Write;
    let _ = std::io::stderr().write_all(s.as_bytes());
}

pub fn debugger_attached() -> bool {
    unsafe { IsDebuggerPresent() != 0 }
}

/// Nowhere for messages to go but a message box (`show_error`).
static NO_CONSOLE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Release builds are Windows programs, without a console of their own
/// (main.rs). Started from a terminal, the log lines go to that terminal's
/// console; started from Explorer there's none, and output that wasn't
/// redirected goes nowhere: errors are shown in a message box then.
pub fn attach_console() {
    use windows_sys::Win32::System::Console::{ATTACH_PARENT_PROCESS, AttachConsole, GetConsoleWindow, GetStdHandle, STD_ERROR_HANDLE};
    unsafe {
        if !GetConsoleWindow().is_null() {
            return; // a console program (debug builds), or attached already
        }
        let stderr = GetStdHandle(STD_ERROR_HANDLE);
        let redirected = !stderr.is_null() && stderr != INVALID_HANDLE_VALUE;
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 && !redirected {
            NO_CONSOLE.store(true, Ordering::Relaxed);
        }
    }
}

/// An error that ends the program, for someone who can't see the log: a
/// message box when there's no console (`attach_console`).
pub fn show_error(text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    if !NO_CONSOLE.load(Ordering::Relaxed) {
        return;
    }
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (text, title) = (wide(text), wide("Import Tuner Challenge"));
    unsafe { MessageBoxW(core::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR) };
}

pub fn breakpoint() {
    if debugger_attached() {
        unsafe { windows_sys::Win32::System::Diagnostics::Debug::DebugBreak() }
    }
}

/// Where the module (the program or a library) holding `pc` is loaded.
pub fn module_base(pc: usize) -> Option<usize> {
    use windows_sys::Win32::System::LibraryLoader::{
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleHandleExW,
    };
    let flags = GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
    let mut module = core::ptr::null_mut();
    let found = pc != 0 && unsafe { GetModuleHandleExW(flags, pc as *const u16, &mut module) } != 0 && !module.is_null();
    found.then_some(module as usize)
}

pub fn exit_now(code: i32) -> ! {
    unsafe { windows_sys::Win32::System::Threading::ExitProcess(code as u32) }
}

pub fn wake_all(word: &std::sync::atomic::AtomicU32) {
    unsafe { windows_sys::Win32::System::Threading::WakeByAddressAll(word.as_ptr() as *const _) }
}

pub fn wait_while_equal(word: &std::sync::atomic::AtomicU32, value: u32, timeout_ms: u32) {
    unsafe {
        windows_sys::Win32::System::Threading::WaitOnAddress(
            word.as_ptr() as *const _,
            &value as *const u32 as *const _,
            4,
            timeout_ms,
        );
    }
}
