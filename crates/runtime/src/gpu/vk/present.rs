//! Swaps without a CPU wait (the D3D mirror): the GPU untiles the front
//! buffer from the shadow into a host-visible buffer, and whoever shows the
//! frame waits for the GPU then, not the command processor.

use super::*;
use std::sync::Arc;

/// One host-visible, CPU-cached frame buffer.
pub(super) struct Slot {
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    ptr: *const u32,
    words: usize,
}

// The pointer is to persistently mapped memory that lives as long as the
// renderer (the rest of the process).
unsafe impl Send for Slot {}
unsafe impl Sync for Slot {}

/// Frames the window may hold or wait on at once, plus the one being drawn.
const SLOTS: usize = 4;

#[derive(Default)]
pub(super) struct PresentRing {
    slots: Vec<Arc<Slot>>,
}

/// A frame the GPU is still writing.
pub struct GpuFrame {
    pub width: u32,
    pub height: u32,
    slot: Arc<Slot>,
    device: ash::Device,
    timeline: vk::Semaphore,
    value: u64,
}

impl GpuFrame {
    /// Waits for the GPU and reads the frame: linear ARGB.
    pub fn read(&self) -> Frame {
        let (sems, values) = ([self.timeline], [self.value]);
        let info = vk::SemaphoreWaitInfo::default().semaphores(&sems).values(&values);
        if let Err(e) = unsafe { self.device.wait_semaphores(&info, 2_000_000_000) } {
            tracing::warn!("[vk] waiting for a frame: {e}");
        }
        let n = (self.width * self.height) as usize;
        let argb = unsafe { std::slice::from_raw_parts(self.slot.ptr, n.min(self.slot.words)) }.to_vec();
        Frame { width: self.width, height: self.height, argb }
    }
}

impl Renderer {
    /// Records and submits the copy of a front buffer whose bytes the shadow
    /// holds. None: the caller reads it from guest memory.
    pub(super) fn present_from_shadow(&mut self, f: &FrontBuffer) -> Result<Option<GpuFrame>> {
        self.present_rt = self.resolve_src.get(&(f.base & 0x1FFF_FFFF)).map(|&k| (k, f.width));
        if !self.lazy_resolves() || f.base & 3 != 0 {
            return Ok(None);
        }
        let end = f.base + f.pitch * f.height.next_multiple_of(32) * 4;
        // Linear rows end at the last one.
        let last = if f.tiled { end } else { f.base + (f.pitch * (f.height - 1) + f.width) * 4 };
        let resolved = self.shadow_valid.iter().any(|&(s, e)| s <= f.base && last <= e);
        if !self.lazy_covers(f.base, last) && !resolved {
            return Ok(None);
        }
        // At a resolution scale, the front buffer's scaled surface when it
        // has one (the frame at the scaled size).
        let scaled = (!self.scale.is_one())
            .then(|| self.scaled_surface(f.base))
            .flatten()
            .filter(|s| s.pitch == f.pitch && s.log_bpp == 2 && s.tiled == f.tiled && s.endian == f.endian && f.height <= s.rows && f.width <= s.pitch)
            .map(|s| (s.buffer, s.scale));
        // A scaled surface is linear and host-order already.
        let (src, q, src_word, tiled, endian) = match scaled {
            Some((buffer, q)) => (Some(buffer), q, 0, 0, 0),
            None => (None, Scale::ONE, f.base / 4, f.tiled as u32, f.endian),
        };
        let (width, height) = (q.w(f.width), q.h(f.height));
        let words = (width * height) as usize;
        let Some(slot) = self.present_slot(words)? else {
            return Ok(None);
        };
        self.ensure_ring(self.ubo_align + 64)?;
        self.begin()?;
        self.end_pass();
        self.mark(passes::Label::Present);
        self.barrier();
        unsafe { self.gpu.device.cmd_bind_pipeline(self.cmd, vk::PipelineBindPoint::COMPUTE, self.resolve_cs.as_ref().unwrap().untile_pipeline) };
        let params = UntileParams {
            src_word,
            pitch: q.w(f.pitch),
            width,
            height,
            tiled,
            endian,
            log_bpb: 2,
            row_blocks: width,
            ..Default::default()
        };
        match src {
            Some(buffer) => self.dispatch_untile_from(&params, buffer)?,
            None => self.dispatch_untile(&params)?,
        }
        self.barrier();
        let scratch = self.resolve_cs.as_ref().unwrap().scratch;
        let region = [vk::BufferCopy { src_offset: 0, dst_offset: 0, size: words as u64 * 4 }];
        let mb = [vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_WRITE).dst_access_mask(vk::AccessFlags::HOST_READ)];
        unsafe {
            let d = &self.gpu.device;
            d.cmd_copy_buffer(self.cmd, scratch, slot.buffer, &region);
            d.cmd_pipeline_barrier(self.cmd, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::HOST, vk::DependencyFlags::empty(), &mb, &[], &[]);
        }
        self.barrier();
        self.submit(false)?;
        Ok(Some(GpuFrame { width, height, slot, device: self.gpu.device.clone(), timeline: self.timeline, value: self.submitted }))
    }

    /// A slot nobody holds, big enough; None if they're all in use.
    fn present_slot(&mut self, words: usize) -> Result<Option<Arc<Slot>>> {
        let free = self.present.slots.iter().position(|s| Arc::strong_count(s) == 1 && s.words >= words);
        if let Some(i) = free {
            return Ok(Some(self.present.slots[i].clone()));
        }
        if self.present.slots.len() >= SLOTS {
            return Ok(None);
        }
        let (buffer, memory, ptr) = self.gpu.host_buffer(words as u64 * 4, vk::BufferUsageFlags::TRANSFER_DST, true)?;
        let slot = Arc::new(Slot { buffer, memory, ptr: ptr as *const u32, words });
        self.present.slots.push(slot.clone());
        Ok(Some(slot))
    }

    /// Frees the slots nobody holds (a resolution change: the next frames
    /// need bigger ones). The caller has waited for the GPU.
    pub(super) fn drop_free_present_slots(&mut self) {
        let d = &self.gpu.device;
        self.present.slots.retain(|s| {
            if Arc::strong_count(s) > 1 {
                return true;
            }
            unsafe {
                d.unmap_memory(s.memory);
                d.destroy_buffer(s.buffer, None);
                d.free_memory(s.memory, None);
            }
            false
        });
    }
}
