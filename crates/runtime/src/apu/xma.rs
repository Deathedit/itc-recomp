//! The XMA decoder hardware: 320 contexts of 64 bytes in physical memory
//! and the APU registers at 0x7FEA0000.

use crate::memory;
use abi::guest_import;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

pub const CONTEXT_COUNT: u32 = 320;
pub const CONTEXT_SIZE: u32 = 64;
pub const REGISTERS: u32 = 0x7FEA_0000;
pub const REG_CONTEXT_ARRAY: u32 = 0x600;

/// Guest address of context 0 (in the physical heap).
static ARRAY: AtomicU32 = AtomicU32::new(0);
static ALLOCATED: Mutex<[bool; CONTEXT_COUNT as usize]> = Mutex::new([false; CONTEXT_COUNT as usize]);

fn reg_addr(r: u32) -> u32 {
    REGISTERS + r * 4
}

pub fn init() {
    let heap = crate::heap::physical();
    let mut a = heap.alloc(CONTEXT_COUNT * CONTEXT_SIZE, 256);
    if memory::physical(a) == 0 {
        // Not at physical 0 (a null address to the HAL).
        let b = heap.alloc(CONTEXT_COUNT * CONTEXT_SIZE, 256);
        heap.free(a);
        a = b;
    }
    ARRAY.store(a, Ordering::Release);
    // The HAL reads it with lwbrx: host (little-endian) order.
    memory::write_bytes(reg_addr(REG_CONTEXT_ARRAY), &memory::physical(a).to_le_bytes());
    tracing::info!("[xma] {CONTEXT_COUNT} contexts at {a:08X}");
}

pub fn create_context() -> u32 {
    let array = ARRAY.load(Ordering::Acquire);
    let mut alloc = ALLOCATED.lock().unwrap();
    let Some(i) = alloc.iter().position(|a| !a) else { return 0 };
    alloc[i] = true;
    let addr = array + i as u32 * CONTEXT_SIZE;
    memory::zero(addr, CONTEXT_SIZE as usize);
    addr
}

pub fn release_context(addr: u32) {
    let array = ARRAY.load(Ordering::Acquire);
    if addr < array || addr >= array + CONTEXT_COUNT * CONTEXT_SIZE {
        return;
    }
    let i = (addr - array) / CONTEXT_SIZE;
    ALLOCATED.lock().unwrap()[i as usize] = false;
    memory::zero(array + i * CONTEXT_SIZE, CONTEXT_SIZE as usize);
}

guest_import! {
    pub fn XMACreateContext(out: u32) -> u32 {
        let c = create_context();
        if out != 0 {
            unsafe { memory::st32(out, c) };
        }
        if c != 0 { 0 } else { 0xC000_0017 }
    }
}

guest_import! { pub fn XMAReleaseContext(c: u32) -> u32 { release_context(c); 0 } }
