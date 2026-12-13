//! Swaps without a CPU wait (the D3D mirror): the GPU writes the front
//! buffer, and whoever shows the frame waits for the GPU then, not the
//! command processor.
//!
//! A frame goes to a present slot. When the device can export memory
//! (VK_KHR_external_memory_fd), the slot is a device-local image the window's
//! own Vulkan device imports and blits from (same GPU: no copies through
//! host memory). The host-visible copy is made only for whoever reads the
//! frame on the CPU (tests, frame dumps, a window that can't import):
//! `gpu::consumer`.

use super::*;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

pub use super::device::physical_uuids;

/// Format, create flags and usage of a present image: the importer creates
/// its image the same way. Written through an R32_UINT view (B8G8R8A8 may
/// not allow storage), so the frame's ARGB words land as BGRA bytes.
pub const IMAGE_FORMAT: vk::Format = vk::Format::B8G8R8A8_UNORM;
pub const IMAGE_FLAGS: vk::ImageCreateFlags = vk::ImageCreateFlags::from_raw(vk::ImageCreateFlags::MUTABLE_FORMAT.as_raw() | vk::ImageCreateFlags::EXTENDED_USAGE.as_raw());
pub const IMAGE_USAGE: vk::ImageUsageFlags = vk::ImageUsageFlags::from_raw(vk::ImageUsageFlags::STORAGE.as_raw() | vk::ImageUsageFlags::TRANSFER_SRC.as_raw());

/// The create info of a present image of `width` x `height` (without the
/// external-memory chain).
pub fn image_info(width: u32, height: u32) -> vk::ImageCreateInfo<'static> {
    vk::ImageCreateInfo::default()
        .flags(IMAGE_FLAGS)
        .image_type(vk::ImageType::TYPE_2D)
        .format(IMAGE_FORMAT)
        .extent(vk::Extent3D { width, height, depth: 1 })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::OPTIMAL)
        .usage(IMAGE_USAGE)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
}

static SLOT_IDS: AtomicU64 = AtomicU64::new(1);

/// The exportable image of a slot.
struct SharedImage {
    image: vk::Image,
    memory: vk::DeviceMemory,
    /// R32_UINT storage view.
    view: vk::ImageView,
    size: u64,
}

/// One frame buffer: a host-visible, CPU-cached copy, and the shared image
/// when the device exports memory.
pub(super) struct Slot {
    id: u64,
    width: u32,
    height: u32,
    buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    ptr: *const u32,
    image: Option<SharedImage>,
}

// The pointer is to persistently mapped memory that lives as long as the
// slot (freed only once nobody holds it and the GPU is done with it).
unsafe impl Send for Slot {}
unsafe impl Sync for Slot {}

/// Frames the window may hold or wait on at once, plus the one being drawn.
const SLOTS: usize = 4;

#[derive(Default)]
pub(super) struct PresentRing {
    slots: Vec<Arc<Slot>>,
    /// Slots of another size waiting for the GPU: (timeline value, slot).
    dead: Vec<(u64, Slot)>,
}

/// What the window needs to import a frame's image.
pub struct Export {
    /// The slot's id: the same image for every frame with this id.
    pub id: u64,
    /// An OPAQUE_FD handle to the image's memory (the import owns it).
    pub fd: i32,
    pub size: u64,
}

/// A frame the GPU is still writing.
pub struct GpuFrame {
    pub width: u32,
    pub height: u32,
    slot: Arc<Slot>,
    device: ash::Device,
    timeline: vk::Semaphore,
    value: u64,
    /// The host copy was made (`read` works).
    host: bool,
    /// The image was written (and released to an external queue family).
    shared: bool,
    memory_fd: Option<ash::khr::external_memory_fd::Device>,
    uuids: ([u8; 16], [u8; 16]),
}

impl GpuFrame {
    /// Waits until the GPU has written the frame.
    pub fn wait(&self) {
        let (sems, values) = ([self.timeline], [self.value]);
        let info = vk::SemaphoreWaitInfo::default().semaphores(&sems).values(&values);
        if let Err(e) = unsafe { self.device.wait_semaphores(&info, 2_000_000_000) } {
            tracing::warn!("[vk] waiting for a frame: {e}");
        }
    }

    /// Waits for the GPU and reads the frame: linear ARGB.
    pub fn read(&self) -> Frame {
        self.wait();
        let n = (self.width * self.height) as usize;
        if !self.host {
            tracing::warn!("[vk] a frame without a host copy was read");
            return Frame { width: self.width, height: self.height, argb: vec![0; n] };
        }
        let argb = unsafe { std::slice::from_raw_parts(self.slot.ptr, n) }.to_vec();
        Frame { width: self.width, height: self.height, argb }
    }

    /// The renderer's device and driver UUIDs, if this frame's image can be
    /// imported (another device may only if its UUIDs match).
    pub fn shared_uuids(&self) -> Option<([u8; 16], [u8; 16])> {
        (self.shared && self.memory_fd.is_some()).then_some(self.uuids)
    }

    /// The slot's id (imports are cached by it).
    pub fn slot_id(&self) -> u64 {
        self.slot.id
    }

    /// A new handle to the image's memory, for an import.
    pub fn export(&self) -> Result<Export> {
        let (Some(fd_fn), Some(img)) = (self.memory_fd.as_ref(), self.slot.image.as_ref()) else {
            return Err(anyhow!("no shared image"));
        };
        let fd = unsafe { fd_fn.get_memory_fd(&vk::MemoryGetFdInfoKHR::default().memory(img.memory).handle_type(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD))? };
        Ok(Export { id: self.slot.id, fd, size: img.size })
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
        if !self.scale.is_one() {
            self.repair_scaled(f.base)?;
        }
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
        let Some(slot) = self.present_slot(width, height)? else {
            return Ok(None);
        };
        let mode = super::super::consumer::get();
        let dumped = super::super::next_frame_dumped();
        let shared = slot.image.is_some() && mode != super::super::consumer::NONE;
        let host = dumped || mode == super::super::consumer::HOST || (mode == super::super::consumer::SHARED && !shared);
        self.ensure_ring(2 * (self.ubo_align + 64))?;
        self.begin()?;
        self.end_pass();
        self.mark(passes::Label::Present);
        self.barrier();
        let scratch = self.resolve_cs.as_ref().unwrap().scratch;
        // Linear rows: the scaled surface as it is, else untiled into the
        // scratch (and always there for the host copy).
        let (rows, rows_pitch) = match src {
            Some(buffer) if !host => (buffer, q.w(f.pitch)),
            _ => {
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
                (scratch, width)
            }
        };
        if host {
            let region = [vk::BufferCopy { src_offset: 0, dst_offset: 0, size: width as u64 * height as u64 * 4 }];
            let mb = [vk::MemoryBarrier::default().src_access_mask(vk::AccessFlags::TRANSFER_WRITE).dst_access_mask(vk::AccessFlags::HOST_READ)];
            unsafe {
                let d = &self.gpu.device;
                d.cmd_copy_buffer(self.cmd, scratch, slot.buffer, &region);
                d.cmd_pipeline_barrier(self.cmd, vk::PipelineStageFlags::TRANSFER, vk::PipelineStageFlags::HOST, vk::DependencyFlags::empty(), &mb, &[], &[]);
            }
        }
        if shared {
            let img = slot.image.as_ref().unwrap();
            let range = vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1);
            // Its old contents don't matter (no ownership transfer back).
            let to_general = [vk::ImageMemoryBarrier::default()
                .image(img.image)
                .old_layout(vk::ImageLayout::UNDEFINED)
                .new_layout(vk::ImageLayout::GENERAL)
                .dst_access_mask(vk::AccessFlags::SHADER_WRITE)
                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                .subresource_range(range)];
            unsafe {
                self.gpu.device.cmd_pipeline_barrier(
                    self.cmd,
                    vk::PipelineStageFlags::TOP_OF_PIPE,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &to_general,
                )
            };
            self.dispatch_store(0, rows, img.view, rows_pitch, width, height, 0)?;
            // Released to the window's device.
            let release = [vk::ImageMemoryBarrier::default()
                .image(img.image)
                .old_layout(vk::ImageLayout::GENERAL)
                .new_layout(vk::ImageLayout::GENERAL)
                .src_access_mask(vk::AccessFlags::SHADER_WRITE)
                .src_queue_family_index(self.gpu.family)
                .dst_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
                .subresource_range(range)];
            unsafe {
                self.gpu.device.cmd_pipeline_barrier(
                    self.cmd,
                    vk::PipelineStageFlags::COMPUTE_SHADER,
                    vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &release,
                )
            };
        }
        self.barrier();
        self.submit(false)?;
        Ok(Some(GpuFrame {
            width,
            height,
            slot,
            device: self.gpu.device.clone(),
            timeline: self.timeline,
            value: self.submitted,
            host,
            shared,
            memory_fd: self.gpu.memory_fd.clone(),
            uuids: self.gpu.uuids,
        }))
    }

    /// A slot of this size nobody holds; None if they're all in use.
    fn present_slot(&mut self, width: u32, height: u32) -> Result<Option<Arc<Slot>>> {
        let done = self.completed();
        let dead = std::mem::take(&mut self.present.dead);
        for (value, s) in dead {
            if value <= done {
                self.free_slot(s);
            } else {
                self.present.dead.push((value, s));
            }
        }
        let free = |s: &Arc<Slot>| Arc::strong_count(s) == 1;
        if let Some(i) = self.present.slots.iter().position(|s| free(s) && s.width == width && s.height == height) {
            return Ok(Some(self.present.slots[i].clone()));
        }
        if self.present.slots.len() >= SLOTS {
            // A free slot of another size (21:9 races between 16:9 menus) makes room.
            let Some(i) = self.present.slots.iter().position(free) else { return Ok(None) };
            let old = Arc::into_inner(self.present.slots.swap_remove(i)).unwrap();
            self.present.dead.push((self.submitted + 1, old));
        }
        let slot = Arc::new(self.new_slot(width, height)?);
        self.present.slots.push(slot.clone());
        Ok(Some(slot))
    }

    fn new_slot(&mut self, width: u32, height: u32) -> Result<Slot> {
        let (buffer, memory, ptr) = self.gpu.host_buffer(width as u64 * height as u64 * 4, vk::BufferUsageFlags::TRANSFER_DST, true)?;
        let image = if self.gpu.memory_fd.is_some() && self.resolve_cs.is_some() {
            match self.shared_image(width, height) {
                Ok(i) => Some(i),
                Err(e) => {
                    self.log_once(format!("present images can't be shared: {e:#}"));
                    None
                }
            }
        } else {
            None
        };
        Ok(Slot { id: SLOT_IDS.fetch_add(1, Ordering::Relaxed), width, height, buffer, memory, ptr: ptr as *const u32, image })
    }

    /// A device-local image whose memory can be exported (dedicated).
    fn shared_image(&self, width: u32, height: u32) -> Result<SharedImage> {
        let d = &self.gpu.device;
        unsafe {
            let mut ext = vk::ExternalMemoryImageCreateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
            let image = d.create_image(&image_info(width, height).push_next(&mut ext), None)?;
            let req = d.get_image_memory_requirements(image);
            let mut export = vk::ExportMemoryAllocateInfo::default().handle_types(vk::ExternalMemoryHandleTypeFlags::OPAQUE_FD);
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
            let ty = self.gpu.memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL, vk::MemoryPropertyFlags::empty())?;
            let memory = match d.allocate_memory(
                &vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty).push_next(&mut export).push_next(&mut dedicated),
                None,
            ) {
                Ok(m) => m,
                Err(e) => {
                    d.destroy_image(image, None);
                    return Err(e.into());
                }
            };
            d.bind_image_memory(image, memory, 0)?;
            let mut usage = vk::ImageViewUsageCreateInfo::default().usage(vk::ImageUsageFlags::STORAGE);
            let view = d.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .push_next(&mut usage)
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(vk::Format::R32_UINT)
                    .subresource_range(vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1)),
                None,
            )?;
            Ok(SharedImage { image, memory, view, size: req.size })
        }
    }

    fn free_slot(&self, s: Slot) {
        let d = &self.gpu.device;
        unsafe {
            d.unmap_memory(s.memory);
            d.destroy_buffer(s.buffer, None);
            d.free_memory(s.memory, None);
            if let Some(i) = s.image {
                d.destroy_image_view(i.view, None);
                d.destroy_image(i.image, None);
                d.free_memory(i.memory, None);
            }
        }
    }

    /// Frees the slots nobody holds (a resolution change: the next frames
    /// need other sizes). The caller has waited for the GPU.
    pub(super) fn drop_free_present_slots(&mut self) {
        let slots = std::mem::take(&mut self.present.slots);
        for s in slots {
            match Arc::try_unwrap(s) {
                Ok(s) => self.free_slot(s),
                Err(s) => self.present.slots.push(s),
            }
        }
        for (_, s) in std::mem::take(&mut self.present.dead) {
            self.free_slot(s);
        }
    }
}
