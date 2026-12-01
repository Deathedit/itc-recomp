//! Memory imports: virtual (NtAllocateVirtualMemory), physical
//! (MmAllocatePhysicalMemoryEx), XamAlloc, queries.

use super::status;
use crate::heap::{self, heap_of};
use crate::imports::ImportList;
use crate::memory::{self, ld32, st32};
use abi::guest_import;

const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_DECOMMIT: u32 = 0x4000;
const MEM_RELEASE: u32 = 0x8000;
const MEM_FREE: u32 = 0x10000;
const MEM_PRIVATE: u32 = 0x20000;
const MEM_LARGE_PAGES: u32 = 0x2000_0000;
const PAGE_READWRITE: u32 = 0x04;

/// NtAllocateVirtualMemory(*base, *size, type, protect, debug). 64 KiB
/// aligned; a requested address gets exactly that range; committing pages
/// inside an earlier reservation succeeds (the memory is already there).
pub fn allocate_virtual(base_ptr: u32, size_ptr: u32, ty: u32) -> u32 {
    let page: u64 = if ty & MEM_LARGE_PAGES != 0 { 0x10000 } else { 0x1000 };
    let req_size = unsafe { ld32(size_ptr) } as u64;
    let rounded = (req_size + page - 1) & !(page - 1);
    if rounded == 0 || rounded > 0xFFFF_FFFF || ty & (MEM_COMMIT | MEM_RESERVE) == 0 {
        return status::INVALID_PARAMETER;
    }
    let size = rounded as u32;
    let requested = unsafe { ld32(base_ptr) } & !(page as u32 - 1);
    let v = heap::virt();
    if requested != 0 {
        if let Some((rb, rs)) = v.allocation_of(requested) {
            if requested as u64 + size as u64 > rb as u64 + rs as u64 {
                tracing::warn!(
                    "[memory] NtAllocateVirtualMemory({requested:08X}, {size:#x}) past the end of its reservation {rb:08X}+{rs:#x}"
                );
            }
            unsafe {
                st32(base_ptr, requested);
                st32(size_ptr, size);
            }
            return status::SUCCESS;
        }
    }
    let addr = if requested != 0 {
        let a = v.alloc_at(requested, size);
        if a == 0 && !v.contains(requested) {
            // Outside the virtual range: anywhere will do.
            v.alloc(size, 0x10000)
        } else {
            a
        }
    } else {
        v.alloc(size, 0x10000)
    };
    if addr == 0 {
        tracing::warn!("[memory] NtAllocateVirtualMemory({requested:08X}, {size:#x}, {ty:#x}) failed");
        return status::NO_MEMORY;
    }
    unsafe {
        st32(base_ptr, addr);
        st32(size_ptr, size);
    }
    status::SUCCESS
}

pub fn free_virtual(base_ptr: u32, size_ptr: u32, ty: u32) -> u32 {
    let addr = unsafe { ld32(base_ptr) };
    let v = heap::virt();
    let Some((base, asize)) = v.allocation_of(addr) else { return status::MEMORY_NOT_ALLOCATED };
    if ty & MEM_RELEASE != 0 {
        if addr & !0xFFF != base {
            return status::FREE_VM_NOT_AT_BASE;
        }
        if size_ptr != 0 {
            unsafe { st32(size_ptr, asize) };
        }
        v.free(base);
        return status::SUCCESS;
    }
    if ty & MEM_DECOMMIT != 0 {
        // The pages stay mapped; zeroed now, as a later commit gets them.
        let start = addr & !0xFFF;
        let req = if size_ptr != 0 { unsafe { ld32(size_ptr) } } else { 0 };
        let end_alloc = base as u64 + asize as u64;
        let end = if req != 0 { ((addr as u64 + req as u64 + 0xFFF) & !0xFFF).min(end_alloc) } else { end_alloc };
        if end > start as u64 {
            memory::zero(start, (end - start as u64) as usize);
        }
        return status::SUCCESS;
    }
    status::INVALID_PARAMETER
}

guest_import! {
    pub fn NtAllocateVirtualMemory(base_ptr: u32, size_ptr: u32, ty: u32, protect: u32, debug: u32) -> u32 {
        allocate_virtual(base_ptr, size_ptr, ty)
    }
}

guest_import! {
    pub fn NtFreeVirtualMemory(base_ptr: u32, size_ptr: u32, ty: u32, debug: u32) -> u32 {
        free_virtual(base_ptr, size_ptr, ty)
    }
}

guest_import! {
    /// NtQueryVirtualMemory(base, MEMORY_BASIC_INFORMATION*): base,
    /// allocation base, allocation protect, region size, state, protect, type.
    pub fn NtQueryVirtualMemory(addr: u32, info: u32) -> u32 {
        let (base, size, state, prot) = match heap_of(addr).and_then(|h| h.allocation_of(addr)) {
            Some((b, s)) => (b, s, MEM_COMMIT, PAGE_READWRITE),
            None => (addr & !0xFFF, 0x1000, MEM_FREE, 0),
        };
        unsafe {
            st32(info, addr & !0xFFF);
            st32(info + 4, base);
            st32(info + 8, prot);
            st32(info + 12, base + size - (addr & !0xFFF));
            st32(info + 16, state);
            st32(info + 20, prot);
            st32(info + 24, if state == MEM_FREE { 0 } else { MEM_PRIVATE });
        }
        status::SUCCESS
    }
}

guest_import! {
    pub fn MmAllocatePhysicalMemoryEx(flags: u32, size: u32, protect: u32, min: u32, max: u32, alignment: u32) -> u32 {
        let a = heap::physical().alloc(size, alignment.max(0x1000));
        tracing::debug!("[memory] MmAllocatePhysicalMemoryEx({flags:#x}, {size:#x}, prot {protect:#x}, {min:#x}-{max:#x}, align {alignment:#x}) = {a:08X}");
        if a == 0 {
            tracing::warn!("[memory] MmAllocatePhysicalMemoryEx({size:#x}) failed");
        }
        a
    }
}

guest_import! {
    pub fn MmFreePhysicalMemory(ty: u32, addr: u32) {
        let p = memory::physical_to_guest(memory::physical(addr));
        let base = heap::physical().base_of(p);
        heap::physical().free(base);
    }
}

guest_import! {
    pub fn MmGetPhysicalAddress(addr: u32) -> u32 { memory::physical(addr) }
}

guest_import! {
    pub fn MmQueryAddressProtect(addr: u32) -> u32 {
        if heap_of(addr).is_some() || (abi::TABLE_GUEST_BASE..abi::TABLE_GUEST_BASE + abi::TABLE_SPAN).contains(&addr) {
            PAGE_READWRITE
        } else {
            0
        }
    }
}

guest_import! {
    pub fn MmQueryAllocationSize(addr: u32) -> u32 {
        heap_of(addr).map_or(0, |h| h.size_of(addr))
    }
}

guest_import! {
    /// MM_STATISTICS (0x68 bytes): 512 MiB, the physical heap's pages in use.
    pub fn MmQueryStatistics(stats: u32) -> u32 {
        if stats == 0 || unsafe { ld32(stats) } != 0x68 {
            return status::INVALID_PARAMETER;
        }
        const TOTAL: u32 = 0x20000;
        const KERNEL: u32 = 0x300;
        let phys = ((heap::physical().used_bytes() + 0xFFF) >> 12).min((TOTAL - KERNEL) as u64) as u32;
        let words: [u32; 25] = [
            0x68, TOTAL, KERNEL,
            // title
            TOTAL - KERNEL - phys, 0x2FFE_0000, 0x0016_0000, phys, 0x800, 0x100, 0x800, 0x800, 0x800, 0x800, 0x80,
            // system
            0, 0x2FFF_0000, 0, 0x300, 0x100, 0x100, 0x100, 0, 0, 0, 0,
        ];
        for (i, w) in words.iter().enumerate() {
            unsafe { st32(stats + i as u32 * 4, *w) };
        }
        unsafe { st32(stats + 0x64, 0x1FFFF) };
        status::SUCCESS
    }
}

guest_import! {
    pub fn XamAlloc(flags: u32, size: u32, out: u32) -> u32 {
        let a = heap::alloc(size);
        if out != 0 {
            unsafe { st32(out, a) };
        }
        if a != 0 { 0 } else { 0x8007_000E }
    }
}

guest_import! {
    pub fn XamFree(addr: u32) -> u32 {
        heap::user().free(addr);
        0
    }
}

guest_import! {
    pub fn RtlFillMemoryUlong(dst: u32, len: u32, pattern: u32) {
        for i in 0..len / 4 {
            unsafe { st32(dst + i * 4, pattern) };
        }
    }
}

guest_import! {
    pub fn RtlCompareMemoryUlong(src: u32, len: u32, pattern: u32) -> u32 {
        let mut i = 0;
        while i < len / 4 && unsafe { ld32(src + i * 4) } == pattern {
            i += 1;
        }
        i * 4
    }
}

pub const IMPORTS: ImportList = crate::exports![
    NtAllocateVirtualMemory,
    NtFreeVirtualMemory,
    NtQueryVirtualMemory,
    MmAllocatePhysicalMemoryEx,
    MmFreePhysicalMemory,
    MmGetPhysicalAddress,
    MmQueryAddressProtect,
    MmQueryAllocationSize,
    MmQueryStatistics,
    XamAlloc,
    XamFree,
    RtlFillMemoryUlong,
    RtlCompareMemoryUlong,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_allocations() {
        crate::runtime::test_init();
        let p = heap::alloc(8);
        unsafe {
            st32(p, 0);
            st32(p + 4, 0x12345);
        }
        assert_eq!(allocate_virtual(p, p + 4, MEM_RESERVE), 0);
        let base = unsafe { ld32(p) };
        assert_eq!(base & 0xFFFF, 0);
        assert_eq!(unsafe { ld32(p + 4) }, 0x13000);
        // Commit inside the reservation: success, same address.
        unsafe {
            st32(p, base + 0x2000);
            st32(p + 4, 0x1000);
        }
        assert_eq!(allocate_virtual(p, p + 4, MEM_COMMIT), 0);
        assert_eq!(unsafe { ld32(p) }, base + 0x2000);
        // Release from inside: refused; from the base: done.
        assert_eq!(free_virtual(p, p + 4, MEM_RELEASE), status::FREE_VM_NOT_AT_BASE);
        unsafe { st32(p, base) };
        assert_eq!(free_virtual(p, p + 4, MEM_RELEASE), 0);
        assert_eq!(unsafe { ld32(p + 4) }, 0x13000);
        // At a requested free address.
        unsafe {
            st32(p, 0x7E00_0000);
            st32(p + 4, 0x10000);
        }
        assert_eq!(allocate_virtual(p, p + 4, MEM_RESERVE | MEM_COMMIT), 0);
        assert_eq!(unsafe { ld32(p) }, 0x7E00_0000);
        unsafe { st32(p, 0x7E00_0000) };
        assert_eq!(free_virtual(p, 0, MEM_RELEASE), 0);
        heap::user().free(p);
    }
}
