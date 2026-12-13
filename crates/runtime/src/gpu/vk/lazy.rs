//! Resolved textures that stay on the GPU (the D3D mirror, docs/plans/
//! d3d-mirror.md). A resolve writes the device-local shadow of guest memory;
//! copying it on to guest memory crosses PCIe, and almost nothing reads it
//! there. So the copy is put off: the range is remembered as lazy, and
//! textures over it are loaded from the shadow. It's written to guest memory
//! (`materialize`) only when something needs the bytes: D3D locking the
//! texture (`request`, from the hook on LockSurface), a swap reading the
//! front buffer, or a texture the GPU path can't load. Such a range is eager
//! from then on: its next resolves copy at once, as without the mirror.
//!
//! The range's pages are write-protected (`watch`), so a page the CPU has
//! written since the resolve is known and is never overwritten later.

use super::*;
use std::sync::{Condvar, Mutex};

#[derive(Clone, Copy)]
pub(super) struct Lazy {
    start: u32,
    end: u32,
    /// The write generation when the resolve was recorded.
    generation: u32,
}

#[derive(Default)]
pub(super) struct LazyRanges {
    ranges: Vec<Lazy>,
    eager: Vec<(u32, u32)>,
    pub(super) kept: u64,
    pub(super) written: u64,
}

/// The lazy ranges as other threads see them, and their requests.
struct Shared {
    lazy: Vec<(u32, u32)>,
    requests: Vec<(u32, u32)>,
    /// Requests served so far; a waiter sleeps until its number is reached.
    asked: u64,
    served: u64,
}

static SHARED: Mutex<Shared> = Mutex::new(Shared { lazy: Vec::new(), requests: Vec::new(), asked: 0, served: 0 });
static SERVED: Condvar = Condvar::new();
static PENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Guest thread, with the GPU work that wrote it done (D3D's lock has waited
/// on its fence): has the texture at physical `addr` written to guest memory
/// if it's still only on the GPU. Returns whether it was.
pub fn request(addr: u32) -> bool {
    let addr = addr & 0x1FFF_FFFF;
    let mut s = SHARED.lock().unwrap();
    let Some(&r) = s.lazy.iter().rev().find(|r| r.0 <= addr && addr < r.1) else {
        return false;
    };
    s.requests.push(r);
    s.asked += 1;
    let ticket = s.asked;
    PENDING.store(true, std::sync::atomic::Ordering::Release);
    let (s, timeout) = SERVED.wait_timeout_while(s, std::time::Duration::from_secs(2), |s| s.served < ticket).unwrap();
    drop(s);
    if timeout.timed_out() {
        tracing::warn!("[vk] the resolved texture at {addr:08X} wasn't written to guest memory in time");
    }
    true
}

/// Whether a guest thread waits in `request` (checked by the CP's loops).
#[inline]
pub fn requested() -> bool {
    PENDING.load(std::sync::atomic::Ordering::Acquire)
}

/// Who needs a lazy range in guest memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reader {
    /// D3D locking the texture.
    Lock,
    /// A texture the GPU path can't load, read from guest memory.
    CpuTexture,
    /// A swap whose front buffer isn't presented from the GPU.
    Present,
    /// A resolve over part of the range keeping the rest: guest memory
    /// fills the rest of the shadow. Only the GPU reads it, so the range
    /// isn't made eager (it was, and the 8 resolved textures whose memory
    /// race 2 reused were copied over PCIe every frame, ~0.8 ms at 2x).
    PartialResolve,
}

impl Renderer {
    /// Whether resolves may stay on the GPU.
    pub(super) fn lazy_resolves(&self) -> bool {
        crate::d3d::mirror() && self.imported && self.resolve_cs.is_some() && watch::enabled()
    }

    /// A resolve over [start, end) was recorded into the shadow: true if its
    /// copy to guest memory is put off.
    pub(super) fn keep_lazy(&mut self, start: u32, end: u32) -> bool {
        if !self.lazy_resolves() || self.lazy.eager.iter().any(|&(s, e)| s < end && start < e) {
            return false;
        }
        let generation = watch::snapshot();
        watch::protect(start, end);
        self.lazy.ranges.retain(|r| !(start <= r.start && r.end <= end));
        self.lazy.ranges.push(Lazy { start, end, generation });
        self.lazy.kept += 1;
        self.publish_lazy();
        true
    }

    /// Whether the shadow holds [start, end) from a lazy resolve and the CPU
    /// hasn't written it since.
    pub(super) fn lazy_covers(&self, start: u32, end: u32) -> bool {
        self.lazy.ranges.iter().any(|r| r.start <= start && end <= r.end && !watch::cpu_written_since(start, end, r.generation))
    }

    pub(super) fn lazy_overlaps(&self, start: u32, end: u32) -> bool {
        self.lazy.ranges.iter().any(|r| r.start < end && start < r.end)
    }

    /// Records the copies that bring guest memory up to date over every lazy
    /// range that touches [start, end), leaving pages the CPU wrote since.
    pub(super) fn materialize(&mut self, start: u32, end: u32, why: Reader) -> Result<()> {
        if !self.lazy_overlaps(start, end) {
            return Ok(());
        }
        let (hit, rest): (Vec<Lazy>, Vec<Lazy>) = self.lazy.ranges.iter().partition(|r| r.start < end && start < r.end);
        self.lazy.ranges = rest;
        self.publish_lazy();
        self.begin()?;
        self.end_pass();
        self.barrier();
        let shadow = self.resolve_cs.as_ref().unwrap().shadow;
        for r in hit {
            let mut regions: Vec<vk::BufferCopy> = Vec::new();
            let mut a = r.start;
            while a < r.end {
                let b = ((a & !(watch::PAGE - 1)) + watch::PAGE).min(r.end);
                if !watch::cpu_written_since(a, b, r.generation) {
                    match regions.last_mut() {
                        Some(l) if l.src_offset + l.size == a as u64 => l.size += (b - a) as u64,
                        _ => regions.push(vk::BufferCopy { src_offset: a as u64, dst_offset: a as u64, size: (b - a) as u64 }),
                    }
                }
                a = b;
            }
            if !regions.is_empty() {
                self.copy_to_guest(shadow, &regions);
                self.pending.push((r.start, r.end, self.submitted + 1));
            }
            self.lazy.written += 1;
            if why != Reader::PartialResolve && !self.lazy.eager.contains(&(r.start, r.end)) {
                tracing::debug!("[vk] resolved texture {:08X}-{:08X} is read outside the GPU ({why:?}, {start:08X}-{end:08X}): copied from now on", r.start, r.end);
                self.lazy.eager.push((r.start, r.end));
            }
        }
        Ok(())
    }

    /// Copies shadow regions to guest memory, visible to the CPU once the
    /// batch is done.
    pub(super) fn copy_to_guest(&mut self, shadow: vk::Buffer, regions: &[vk::BufferCopy]) {
        self.mark(passes::Label::Lazy);
        unsafe { self.gpu.device.cmd_copy_buffer(self.cmd, shadow, self.physical, regions) };
        let mb = [vk::MemoryBarrier::default()
            .src_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .dst_access_mask(vk::AccessFlags::HOST_READ | vk::AccessFlags::MEMORY_READ | vk::AccessFlags::MEMORY_WRITE)];
        unsafe {
            self.gpu.device.cmd_pipeline_barrier(
                self.cmd,
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::HOST | vk::PipelineStageFlags::ALL_COMMANDS,
                vk::DependencyFlags::empty(),
                &mb,
                &[],
                &[],
            )
        };
    }

    /// Serves the guest threads waiting in `request`.
    pub(super) fn serve_lazy_requests(&mut self) -> Result<()> {
        let (requests, asked) = {
            let mut s = SHARED.lock().unwrap();
            PENDING.store(false, std::sync::atomic::Ordering::Release);
            (std::mem::take(&mut s.requests), s.asked)
        };
        let mut result = Ok(());
        for (a, b) in requests {
            result = result.and(self.wait_resolves(a, b, Reader::Lock));
        }
        SHARED.lock().unwrap().served = asked;
        SERVED.notify_all();
        result
    }

    fn publish_lazy(&self) {
        let mut s = SHARED.lock().unwrap();
        s.lazy.clear();
        s.lazy.extend(self.lazy.ranges.iter().map(|r| (r.start, r.end)));
    }
}
