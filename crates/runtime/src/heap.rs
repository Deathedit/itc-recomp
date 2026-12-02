//! Allocators for ranges of guest memory, with the bookkeeping on the host
//! (the game can't corrupt it).
//!
//!   user      0x00100000-0x40000000  kernel objects, thread stacks, pool, XamAlloc
//!   virtual   0x40000000-0x7F000000  NtAllocateVirtualMemory (below the GPU registers)
//!   physical  0xA0000000-0xC0000000  MmAllocatePhysicalMemoryEx (GPU address = & 0x1FFFFFFF)
//!
//! The XEX image (0x82000000) stays outside all three.

use std::collections::BTreeMap;
use std::sync::{Mutex, OnceLock};

pub struct GuestHeap {
    name: &'static str,
    begin: u32,
    end: u32,
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    free: BTreeMap<u32, u32>, // address -> size
    used: BTreeMap<u32, u32>,
    used_bytes: u64,
    peak: u64,
    failures: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct HeapStats {
    pub name: &'static str,
    pub size: u64,
    pub used: u64,
    pub peak: u64,
    pub allocations: usize,
    pub free_blocks: usize,
    pub largest_free: u64,
    pub failures: u64,
}

impl GuestHeap {
    pub fn new(name: &'static str, begin: u32, end: u32) -> GuestHeap {
        let mut inner = Inner::default();
        inner.free.insert(begin, end - begin);
        GuestHeap { name, begin, end, inner: Mutex::new(inner) }
    }

    pub fn name(&self) -> &'static str {
        self.name
    }

    pub fn contains(&self, a: u32) -> bool {
        a >= self.begin && a < self.end
    }

    fn carve(inner: &mut Inner, block: u32, address: u32, size: u32) {
        let bsize = inner.free.remove(&block).unwrap();
        let bend = block as u64 + bsize as u64;
        if address > block {
            inner.free.insert(block, address - block);
        }
        let aend = address as u64 + size as u64;
        if aend < bend {
            inner.free.insert(aend as u32, (bend - aend) as u32);
        }
        inner.used.insert(address, size);
        inner.used_bytes += size as u64;
        inner.peak = inner.peak.max(inner.used_bytes);
    }

    /// Zeroed memory, `alignment` (a power of two, at least 16). 0 when full.
    pub fn alloc(&self, size: u32, alignment: u32) -> u32 {
        if size > 0xFFFF_FFF0 {
            return 0;
        }
        let size = ((size + 15) & !15).max(16);
        let alignment = alignment.max(16) as u64;
        let mut inner = self.inner.lock().unwrap();
        let mut found = None;
        for (&b, &s) in inner.free.iter() {
            let aligned = (b as u64 + alignment - 1) & !(alignment - 1);
            if aligned + size as u64 <= b as u64 + s as u64 {
                found = Some((b, aligned as u32));
                break;
            }
        }
        let Some((block, address)) = found else {
            inner.failures += 1;
            let largest = inner.free.values().copied().max().unwrap_or(0);
            tracing::warn!(
                "[heap] {}: out of memory allocating {size:#x} (align {alignment:#x}); {} free blocks, the largest {largest:#x}",
                self.name,
                inner.free.len()
            );
            return 0;
        };
        Self::carve(&mut inner, block, address, size);
        drop(inner);
        crate::memory::zero(address, size as usize);
        address
    }

    /// Exactly at `address` (rounded down to 16) when that range is free; 0 otherwise.
    pub fn alloc_at(&self, address: u32, size: u32) -> u32 {
        if size > 0xFFFF_FFF0 || address & 15 != 0 {
            return 0;
        }
        let size = ((size + 15) & !15).max(16);
        let mut inner = self.inner.lock().unwrap();
        let Some((&b, &s)) = inner.free.range(..=address).next_back() else { return 0 };
        if address as u64 + size as u64 > b as u64 + s as u64 {
            return 0;
        }
        Self::carve(&mut inner, b, address, size);
        drop(inner);
        crate::memory::zero(address, size as usize);
        address
    }

    /// Frees the allocation that starts at `address`. False if there's none.
    pub fn free(&self, address: u32) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let Some(size) = inner.used.remove(&address) else {
            if address != 0 {
                tracing::warn!("[heap] {}: free of {address:08X}, which isn't an allocation", self.name);
            }
            return false;
        };
        inner.used_bytes -= size as u64;
        let (mut base, mut size) = (address, size);
        let end = base as u64 + size as u64;
        if end <= u32::MAX as u64 {
            if let Some(ns) = inner.free.remove(&(end as u32)) {
                size += ns;
            }
        }
        if let Some((&pb, &ps)) = inner.free.range(..base).next_back() {
            if pb as u64 + ps as u64 == base as u64 {
                inner.free.remove(&pb);
                base = pb;
                size += ps;
            }
        }
        inner.free.insert(base, size);
        true
    }

    /// The allocation containing `address`: (base, size).
    pub fn allocation_of(&self, address: u32) -> Option<(u32, u32)> {
        let inner = self.inner.lock().unwrap();
        let (&b, &s) = inner.used.range(..=address).next_back()?;
        ((address as u64) < b as u64 + s as u64).then_some((b, s))
    }

    pub fn base_of(&self, address: u32) -> u32 {
        self.allocation_of(address).map_or(0, |a| a.0)
    }

    pub fn size_of(&self, address: u32) -> u32 {
        self.allocation_of(address).map_or(0, |a| a.1)
    }

    /// Every allocation: (base, size).
    pub fn allocations(&self) -> Vec<(u32, u32)> {
        self.inner.lock().unwrap().used.iter().map(|(&b, &s)| (b, s)).collect()
    }

    pub fn used_bytes(&self) -> u64 {
        self.inner.lock().unwrap().used_bytes
    }

    pub fn stats(&self) -> HeapStats {
        let inner = self.inner.lock().unwrap();
        HeapStats {
            name: self.name,
            size: (self.end - self.begin) as u64,
            used: inner.used_bytes,
            peak: inner.peak,
            allocations: inner.used.len(),
            free_blocks: inner.free.len(),
            largest_free: inner.free.values().copied().max().unwrap_or(0) as u64,
            failures: inner.failures,
        }
    }
}

pub struct Heaps {
    pub user: GuestHeap,
    pub virt: GuestHeap,
    pub physical: GuestHeap,
}

static HEAPS: OnceLock<Heaps> = OnceLock::new();

pub fn heaps() -> &'static Heaps {
    HEAPS.get_or_init(|| Heaps {
        user: GuestHeap::new("user", 0x0010_0000, 0x4000_0000),
        virt: GuestHeap::new("virtual", 0x4000_0000, 0x7F00_0000),
        physical: GuestHeap::new("physical", 0xA000_0000, 0xC000_0000),
    })
}

pub fn user() -> &'static GuestHeap {
    &heaps().user
}
pub fn virt() -> &'static GuestHeap {
    &heaps().virt
}
pub fn physical() -> &'static GuestHeap {
    &heaps().physical
}

/// The heap holding `address` (any of the three windows' aliases of the
/// physical heap count as the physical heap).
pub fn heap_of(address: u32) -> Option<&'static GuestHeap> {
    let h = heaps();
    if h.user.contains(address) {
        Some(&h.user)
    } else if h.virt.contains(address) {
        Some(&h.virt)
    } else if h.physical.contains(address) {
        Some(&h.physical)
    } else {
        None
    }
}

/// Allocates in the user heap (16-byte aligned).
pub fn alloc(size: u32) -> u32 {
    user().alloc(size, 16)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory;

    // Test heaps live in 0x80000000-0x82000000, which no real heap covers.
    fn heap(lo: u32, hi: u32) -> GuestHeap {
        memory::init().unwrap();
        GuestHeap::new("test", lo, hi)
    }

    #[test]
    fn alloc_free_merge() {
        let h = heap(0x8000_0000, 0x8010_0000);
        let a = h.alloc(10, 16);
        let b = h.alloc(0x100, 16);
        let c = h.alloc(0x20, 16);
        assert_eq!(a, 0x8000_0000);
        assert_eq!(b, 0x8000_0010);
        assert_eq!(c, 0x8000_0110);
        assert_eq!(h.size_of(b + 5), 0x100);
        assert_eq!(h.base_of(b + 0xFF), b);
        assert_eq!(h.base_of(c + 0x20), 0);
        assert!(h.free(b));
        assert!(!h.free(b));
        assert!(h.free(a));
        assert!(h.free(c));
        let s = h.stats();
        assert_eq!(s.free_blocks, 1, "neighbours merge back into one block");
        assert_eq!(s.used, 0);
        assert_eq!(s.largest_free, 0x10_0000);
    }

    #[test]
    fn zeroed_and_aligned() {
        let h = heap(0x8020_0000, 0x8040_0000);
        let a = h.alloc(0x40, 16);
        let b = h.alloc(0x40, 0x1000);
        assert_eq!(b, a + 0x1000, "aligned past the first block");
        memory::write_bytes(a, &[0xAA; 0x40]);
        h.free(a);
        let c = h.alloc(0x40, 16);
        assert_eq!(c, a, "first fit reuses the freed block");
        assert!(memory::read_bytes(c, 0x40).iter().all(|&x| x == 0));
        let big = h.alloc(0x1_0000, 0x1_0000);
        assert_eq!(big & 0xFFFF, 0);
    }

    #[test]
    fn alloc_at_and_exhaustion() {
        let h = heap(0x8050_0000, 0x8051_0000);
        assert_eq!(h.alloc_at(0x8050_8000, 0x1000), 0x8050_8000);
        assert_eq!(h.alloc_at(0x8050_8800, 0x10), 0, "inside an allocation");
        assert_eq!(h.alloc_at(0x8050_7FF0, 0x20), 0, "overlaps one");
        assert_eq!(h.alloc_at(0x8050_0000, 0x8000), 0x8050_0000);
        assert_eq!(h.alloc(0x8000, 16), 0, "no block that big");
        assert_eq!(h.alloc(0x7000, 16), 0x8050_9000);
        assert_eq!(h.alloc(0x10, 16), 0, "full");
        assert_eq!(h.stats().failures, 2);
        assert!(h.free(0x8050_8000));
        assert_eq!(h.alloc(0x1000, 16), 0x8050_8000);
    }

    #[test]
    fn physical_windows_alias() {
        memory::init().unwrap();
        let p = physical().alloc(0x1000, 0x1000);
        assert!(p >= 0xA000_0000 && p < 0xC000_0000);
        unsafe {
            memory::st32(p, 0xDEADBEEF);
            assert_eq!(memory::ld32(p - 0xA000_0000 + 0xC000_0000), 0xDEADBEEF);
            assert_eq!(memory::ld32(p - 0xA000_0000 + 0xE000_0000), 0xDEADBEEF);
            memory::st32(p - 0xA000_0000 + 0xE000_0000 + 4, 0x12345678);
            assert_eq!(memory::ld32(p + 4), 0x12345678);
            assert_eq!(memory::ld32(memory::physical_to_guest(memory::physical(p))), 0xDEADBEEF);
        }
        physical().free(p);
    }

    #[test]
    fn real_heaps_ranges() {
        memory::init().unwrap();
        let u = alloc(0x20);
        assert!(user().contains(u));
        let v = virt().alloc(0x1_0000, 0x1_0000);
        assert!(v >= 0x4000_0000 && v < 0x7F00_0000);
        assert!(std::ptr::eq(heap_of(v).unwrap(), virt()));
        user().free(u);
        virt().free(v);
    }
}
