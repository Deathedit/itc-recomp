//! The guest's 4 GiB address space at `abi::GUEST_BASE`, and helpers for
//! runtime code that reads and writes guest memory (big-endian).

use crate::platform;
use anyhow::Result;
use std::sync::OnceLock;

pub use abi::mem::{ld8, ld16, ld32, ld64, st8, st16, st32, st64};

/// The GPU's registers as the CPU sees them (big-endian dwords).
pub const GPU_MMIO_BASE: u32 = 0x7FC8_0000;

static INIT: OnceLock<std::result::Result<(), String>> = OnceLock::new();

/// Reserves and maps the guest address space (once per process; later calls
/// return the first result). Exits are the caller's business.
pub fn init() -> Result<()> {
    INIT.get_or_init(|| platform::reserve_address_space().map_err(|e| format!("{e:#}")))
        .clone()
        .map_err(anyhow::Error::msg)
}

pub fn is_initialized() -> bool {
    matches!(INIT.get(), Some(Ok(())))
}

/// Host pointer to a guest address.
#[inline]
pub fn host(ea: u32) -> *mut u8 {
    abi::mem::host(ea)
}

/// The guest address of a host pointer into guest memory.
#[inline]
pub fn guest_of(p: *const u8) -> u32 {
    (p as usize - abi::GUEST_BASE) as u32
}

pub fn in_guest(p: usize) -> bool {
    p >= abi::GUEST_BASE && p < abi::GUEST_BASE + abi::GUEST_SIZE
}

/// Whether reading a guest word can't fault (all but the null guard).
pub fn readable(ea: u32) -> bool {
    ea as usize >= platform::NULL_GUARD && ea <= 0xFFFF_FFFC
}

/// A guest byte slice. The caller keeps it short-lived.
pub unsafe fn slice<'a>(ea: u32, len: usize) -> &'a [u8] {
    unsafe { std::slice::from_raw_parts(host(ea), len) }
}

pub unsafe fn slice_mut<'a>(ea: u32, len: usize) -> &'a mut [u8] {
    unsafe { std::slice::from_raw_parts_mut(host(ea), len) }
}

pub fn write_bytes(ea: u32, data: &[u8]) {
    unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), host(ea), data.len()) }
}

pub fn read_bytes(ea: u32, len: usize) -> Vec<u8> {
    unsafe { slice(ea, len).to_vec() }
}

pub fn zero(ea: u32, len: usize) {
    unsafe { std::ptr::write_bytes(host(ea), 0, len) }
}

/// A NUL-terminated guest string (at most `max` bytes), lossily as UTF-8.
pub fn read_cstr(ea: u32, max: usize) -> String {
    if ea == 0 {
        return String::new();
    }
    let mut v = Vec::new();
    for i in 0..max as u32 {
        let b = unsafe { ld8(ea.wrapping_add(i)) };
        if b == 0 {
            break;
        }
        v.push(b);
    }
    String::from_utf8_lossy(&v).into_owned()
}

/// Writes a NUL-terminated string.
pub fn write_cstr(ea: u32, s: &str) {
    write_bytes(ea, s.as_bytes());
    unsafe { st8(ea + s.len() as u32, 0) };
}

/// A big-endian UTF-16 string of `chars` characters.
pub fn read_utf16(ea: u32, chars: usize) -> String {
    let v: Vec<u16> = (0..chars as u32).map(|i| unsafe { ld16(ea + i * 2) }).collect();
    String::from_utf16_lossy(&v)
}

/// A guest ANSI_STRING { u16 Length, u16 MaximumLength, u32 Buffer }.
pub fn read_ansi_string(ea: u32) -> String {
    if ea == 0 {
        return String::new();
    }
    let len = unsafe { ld16(ea) } as usize;
    let buf = unsafe { ld32(ea + 4) };
    if buf == 0 {
        return String::new();
    }
    String::from_utf8_lossy(&read_bytes(buf, len)).into_owned()
}

/// A CPU address as physical (the GPU's view): the low 29 bits.
#[inline]
pub fn physical(addr: u32) -> u32 {
    addr & 0x1FFF_FFFF
}

/// A physical (GPU) address through the 0xA0000000 window.
#[inline]
pub fn physical_to_guest(p: u32) -> u32 {
    0xA000_0000 | (p & 0x1FFF_FFFF)
}
