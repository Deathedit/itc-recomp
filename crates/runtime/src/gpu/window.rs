//! The SDL3 window and its Vulkan (ash) swapchain. Each front buffer is
//! blitted, letterboxed, to the swapchain image: straight from the
//! renderer's present image when this device can import it (same GPU,
//! `vk::present`), else uploaded from the CPU to an image of its size. The
//! keyboard drives the pad.

use super::cp::{Frame, Presented};
use super::vk::present::{self as shared, GpuFrame};
use super::vk::share;
use crate::input::{self, Pad, buttons};
use anyhow::{Context, Result, anyhow};
use ash::vk;
use sdl3::event::{Event, WindowEvent};
use sdl3::keyboard::Scancode;
use std::ffi::{CStr, CString};

pub struct Window {
    _sdl: sdl3::Sdl,
    _video: sdl3::VideoSubsystem,
    window: sdl3::video::Window,
    events: sdl3::EventPump,
    _entry: ash::Entry,
    instance: ash::Instance,
    surface_fn: ash::khr::surface::Instance,
    surface: vk::SurfaceKHR,
    physical: vk::PhysicalDevice,
    device: ash::Device,
    queue: vk::Queue,
    swapchain_fn: ash::khr::swapchain::Device,
    swapchain: vk::SwapchainKHR,
    images: Vec<vk::Image>,
    extent: vk::Extent2D,
    format: vk::Format,
    pool: vk::CommandPool,
    cmd: vk::CommandBuffer,
    acquired: vk::Semaphore,
    rendered: Vec<vk::Semaphore>,
    fence: vk::Fence,
    source: Option<Source>,
    last: Option<Shown>,
    dirty: bool,
    /// Overlay hook: the runtime overlay, drawn over the blitted frame.
    overlay: Option<crate::overlay::vk::OverlayRenderer>,
    /// ITC_DUMP_WINDOW: copies of the presented image (overlay included).
    dump: Option<crate::overlay::vk::WindowDump>,
    family: u32,
    /// Memory import (`vk::share`) and this device's UUIDs: the renderer's
    /// present images can be imported when they match its own.
    share: bool,
    uuids: ([u8; 16], [u8; 16]),
    /// Imported present images by slot id, with the present count they were
    /// last used at.
    imports: std::collections::HashMap<u64, Imported>,
    /// An import failed: frames come through host memory from now on.
    import_failed: bool,
    presents: u64,
}

/// A renderer present image, imported.
struct Imported {
    image: vk::Image,
    memory: vk::DeviceMemory,
    used: u64,
}

/// What the window shows (and redraws after a resize).
enum Shown {
    Frame(Frame),
    /// A renderer frame in an imported image; `acquired` once its queue
    /// family ownership came over.
    Gpu { frame: GpuFrame, acquired: bool },
}

/// The frame-sized image and its staging buffer.
struct Source {
    width: u32,
    height: u32,
    image: vk::Image,
    image_memory: vk::DeviceMemory,
    buffer: vk::Buffer,
    buffer_memory: vk::DeviceMemory,
    mapped: *mut u32,
}

pub enum Poll {
    Running,
    Closed,
}

fn memory_type(instance: &ash::Instance, pd: vk::PhysicalDevice, bits: u32, flags: vk::MemoryPropertyFlags) -> Result<u32> {
    let props = unsafe { instance.get_physical_device_memory_properties(pd) };
    (0..props.memory_type_count)
        .find(|&i| bits & (1 << i) != 0 && props.memory_types[i as usize].property_flags.contains(flags))
        .ok_or_else(|| anyhow!("no Vulkan memory type {flags:?}"))
}

impl Window {
    pub fn new(title: &str, width: u32, height: u32) -> Result<Window> {
        let _init = super::VULKAN_INIT.lock().unwrap_or_else(|e| e.into_inner());
        let sdl = sdl3::init().map_err(|e| anyhow!("SDL_Init: {e}"))?;
        let video = sdl.video().map_err(|e| anyhow!("SDL video: {e}"))?;
        let window = video.window(title, width, height).vulkan().resizable().build().context("SDL window")?;
        let events = sdl.event_pump().map_err(|e| anyhow!("SDL events: {e}"))?;
        let entry = unsafe { ash::Entry::load() }.context("loading Vulkan")?;
        let ext_names: Vec<CString> = window
            .vulkan_instance_extensions()
            .map_err(|e| anyhow!("SDL_Vulkan_GetInstanceExtensions: {e}"))?
            .into_iter()
            .map(|s| CString::new(s).unwrap())
            .collect();
        let ext_ptrs: Vec<*const i8> = ext_names.iter().map(|s| s.as_ptr()).collect();
        let app = vk::ApplicationInfo::default()
            .application_name(c"Import Tuner Challenge")
            .engine_name(c"itc-runtime")
            .api_version(vk::make_api_version(0, 1, 1, 0));
        // ITC_VK_VALIDATION covers the window's device too (the overlay draws here).
        let layers = [c"VK_LAYER_KHRONOS_validation".as_ptr()];
        let mut info = vk::InstanceCreateInfo::default().application_info(&app).enabled_extension_names(&ext_ptrs);
        if std::env::var("ITC_VK_VALIDATION").is_ok_and(|v| v != "0") {
            info = info.enabled_layer_names(&layers);
        }
        let instance = unsafe { entry.create_instance(&info, None) }.context("vkCreateInstance")?;
        let surface = unsafe { window.vulkan_create_surface(instance.handle()) }.map_err(|e| anyhow!("SDL_Vulkan_CreateSurface: {e}"))?;
        let surface_fn = ash::khr::surface::Instance::new(&entry, &instance);

        let mut chosen = None;
        for pd in unsafe { instance.enumerate_physical_devices()? } {
            let families = unsafe { instance.get_physical_device_queue_family_properties(pd) };
            for (i, f) in families.iter().enumerate() {
                let present = unsafe { surface_fn.get_physical_device_surface_support(pd, i as u32, surface) }.unwrap_or(false);
                if present && f.queue_flags.contains(vk::QueueFlags::GRAPHICS) {
                    let discrete = unsafe { instance.get_physical_device_properties(pd) }.device_type == vk::PhysicalDeviceType::DISCRETE_GPU;
                    if chosen.is_none() || discrete {
                        chosen = Some((pd, i as u32));
                    }
                    break;
                }
            }
        }
        let (physical, family) = chosen.ok_or_else(|| anyhow!("no Vulkan device can present to the window"))?;
        let props = unsafe { instance.get_physical_device_properties(physical) };
        let name = unsafe { CStr::from_ptr(props.device_name.as_ptr()) }.to_string_lossy().into_owned();
        let priorities = [1.0f32];
        let queues = [vk::DeviceQueueCreateInfo::default().queue_family_index(family).queue_priorities(&priorities)];
        let exts = unsafe { instance.enumerate_device_extension_properties(physical)? };
        let has = |n: &CStr| exts.iter().any(|e| unsafe { CStr::from_ptr(e.extension_name.as_ptr()) } == n);
        let share = share::wanted(has);
        let mut dev_exts = vec![ash::khr::swapchain::NAME.as_ptr()];
        if share {
            dev_exts.push(share::EXTENSION.as_ptr());
        }
        let uuids = shared::physical_uuids(&instance, physical);
        let device = unsafe {
            instance.create_device(physical, &vk::DeviceCreateInfo::default().queue_create_infos(&queues).enabled_extension_names(&dev_exts), None)
        }
        .context("vkCreateDevice")?;
        let queue = unsafe { device.get_device_queue(family, 0) };
        let swapchain_fn = ash::khr::swapchain::Device::new(&instance, &device);
        let pool = unsafe {
            device.create_command_pool(
                &vk::CommandPoolCreateInfo::default().queue_family_index(family).flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER),
                None,
            )?
        };
        let cmd = unsafe {
            device.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(pool).command_buffer_count(1))?[0]
        };
        let acquired = unsafe { device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)? };
        let fence = unsafe { device.create_fence(&vk::FenceCreateInfo::default().flags(vk::FenceCreateFlags::SIGNALED), None)? };
        let mut w = Window {
            _sdl: sdl,
            _video: video,
            window,
            events,
            _entry: entry,
            instance,
            surface_fn,
            surface,
            physical,
            device,
            queue,
            swapchain_fn,
            swapchain: vk::SwapchainKHR::null(),
            images: Vec::new(),
            extent: vk::Extent2D::default(),
            format: vk::Format::B8G8R8A8_UNORM,
            pool,
            cmd,
            acquired,
            rendered: Vec::new(),
            fence,
            source: None,
            last: None,
            dirty: true,
            overlay: None,
            dump: crate::overlay::vk::WindowDump::from_env(),
            family,
            share,
            uuids,
            imports: Default::default(),
            import_failed: false,
            presents: 0,
        };
        if crate::overlay::borderless() {
            w.set_borderless(true);
        }
        w.create_swapchain()?;
        // Overlay hook: its pipeline for the swapchain's format.
        match crate::overlay::vk::OverlayRenderer::new(&w.instance, w.physical, &w.device, w.format, vk::ImageLayout::PRESENT_SRC_KHR) {
            Ok(mut o) => match o.set_targets(&w.images, w.format, w.extent) {
                Ok(()) => w.overlay = Some(o),
                Err(e) => {
                    o.destroy();
                    tracing::warn!("[window] no overlay: {e:#}");
                }
            },
            Err(e) => tracing::warn!("[window] no overlay: {e:#}"),
        }
        tracing::info!("[window] {width}x{height}, Vulkan on {name}, swapchain {:?} {}x{}", w.format, w.extent.width, w.extent.height);
        Ok(w)
    }

    fn create_swapchain(&mut self) -> Result<()> {
        unsafe {
            self.device.device_wait_idle()?;
            let caps = self.surface_fn.get_physical_device_surface_capabilities(self.physical, self.surface)?;
            let formats = self.surface_fn.get_physical_device_surface_formats(self.physical, self.surface)?;
            let format = formats
                .iter()
                .find(|f| f.format == vk::Format::B8G8R8A8_UNORM)
                .or_else(|| formats.iter().find(|f| f.format == vk::Format::R8G8B8A8_UNORM))
                .unwrap_or(&formats[0]);
            let (pw, ph) = self.window.size_in_pixels();
            let extent = if caps.current_extent.width != u32::MAX {
                caps.current_extent
            } else {
                vk::Extent2D {
                    width: pw.clamp(caps.min_image_extent.width, caps.max_image_extent.width),
                    height: ph.clamp(caps.min_image_extent.height, caps.max_image_extent.height),
                }
            };
            if extent.width == 0 || extent.height == 0 {
                return Ok(()); // minimised
            }
            let count = if caps.max_image_count == 0 { caps.min_image_count + 1 } else { (caps.min_image_count + 1).min(caps.max_image_count) };
            let old = self.swapchain;
            // Overlay hook: Settings › VSync off = mailbox (or immediate) when available.
            let modes = self.surface_fn.get_physical_device_surface_present_modes(self.physical, self.surface).unwrap_or_default();
            let present_mode = if crate::overlay::vsync() {
                vk::PresentModeKHR::FIFO
            } else {
                [vk::PresentModeKHR::MAILBOX, vk::PresentModeKHR::IMMEDIATE].into_iter().find(|m| modes.contains(m)).unwrap_or(vk::PresentModeKHR::FIFO)
            };
            let info = vk::SwapchainCreateInfoKHR::default()
                .surface(self.surface)
                .min_image_count(count)
                .image_format(format.format)
                .image_color_space(format.color_space)
                .image_extent(extent)
                .image_array_layers(1)
                .image_usage(
                    vk::ImageUsageFlags::TRANSFER_DST
                        | vk::ImageUsageFlags::COLOR_ATTACHMENT
                        | if self.dump.is_some() { vk::ImageUsageFlags::TRANSFER_SRC } else { vk::ImageUsageFlags::empty() },
                )
                .pre_transform(caps.current_transform)
                .composite_alpha(vk::CompositeAlphaFlagsKHR::OPAQUE)
                .present_mode(present_mode)
                .clipped(true)
                .old_swapchain(old);
            self.swapchain = self.swapchain_fn.create_swapchain(&info, None).context("vkCreateSwapchainKHR")?;
            if old != vk::SwapchainKHR::null() {
                self.swapchain_fn.destroy_swapchain(old, None);
            }
            self.images = self.swapchain_fn.get_swapchain_images(self.swapchain)?;
            for s in self.rendered.drain(..) {
                self.device.destroy_semaphore(s, None);
            }
            for _ in &self.images {
                self.rendered.push(self.device.create_semaphore(&vk::SemaphoreCreateInfo::default(), None)?);
            }
            self.extent = extent;
            super::vk::set_window_size(extent.width, extent.height);
            self.format = format.format;
            self.dirty = true;
            if let Some(o) = self.overlay.as_mut() {
                o.set_targets(&self.images, self.format, extent)?; // overlay hook
            }
        }
        Ok(())
    }

    fn ensure_source(&mut self, width: u32, height: u32) -> Result<()> {
        if self.source.as_ref().is_some_and(|s| s.width == width && s.height == height) {
            return Ok(());
        }
        unsafe {
            self.device.device_wait_idle()?;
            if let Some(s) = self.source.take() {
                self.destroy_source(s);
            }
            let d = &self.device;
            let image = d.create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(vk::Format::B8G8R8A8_UNORM)
                    .extent(vk::Extent3D { width, height, depth: 1 })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC),
                None,
            )?;
            let req = d.get_image_memory_requirements(image);
            let image_memory = d.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(memory_type(&self.instance, self.physical, req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL)?),
                None,
            )?;
            d.bind_image_memory(image, image_memory, 0)?;
            let size = (width * height * 4) as u64;
            let buffer = d.create_buffer(&vk::BufferCreateInfo::default().size(size).usage(vk::BufferUsageFlags::TRANSFER_SRC), None)?;
            let req = d.get_buffer_memory_requirements(buffer);
            let buffer_memory = d.allocate_memory(
                &vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(memory_type(
                    &self.instance,
                    self.physical,
                    req.memory_type_bits,
                    vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT,
                )?),
                None,
            )?;
            d.bind_buffer_memory(buffer, buffer_memory, 0)?;
            let mapped = d.map_memory(buffer_memory, 0, size, vk::MemoryMapFlags::empty())? as *mut u32;
            self.source = Some(Source { width, height, image, image_memory, buffer, buffer_memory, mapped });
        }
        Ok(())
    }

    unsafe fn destroy_source(&self, s: Source) {
        unsafe {
            self.device.unmap_memory(s.buffer_memory);
            self.device.destroy_buffer(s.buffer, None);
            self.device.free_memory(s.buffer_memory, None);
            self.device.destroy_image(s.image, None);
            self.device.free_memory(s.image_memory, None);
        }
    }

    /// Shows a frame (ARGB words, which are BGRA bytes in host order).
    pub fn present(&mut self, frame: Frame) -> Result<()> {
        self.show(Shown::Frame(frame))
    }

    /// Shows a presented frame: from the renderer's image when it can be
    /// imported, else read through host memory.
    pub fn present_frame(&mut self, p: Presented) -> Result<()> {
        let shown = match p {
            Presented::Ready(f) => Shown::Frame(f),
            Presented::Gpu(g) => {
                if self.import(&g) {
                    g.wait();
                    Shown::Gpu { frame: g, acquired: false }
                } else {
                    Shown::Frame(g.read())
                }
            }
        };
        self.show(shown)
    }

    fn show(&mut self, shown: Shown) -> Result<()> {
        // The last frame's image may still be in use by our last submit:
        // its slot goes back to the renderer only after that.
        unsafe { self.device.wait_for_fences(&[self.fence], true, u64::MAX)? };
        self.last = Some(shown);
        self.dirty = true;
        self.presents += 1;
        self.redraw()
    }

    /// Imports `g`'s present image if needed. False: show it through host
    /// memory.
    fn import(&mut self, g: &GpuFrame) -> bool {
        if self.import_failed || !self.share {
            return false;
        }
        if g.shared_uuids() != Some(self.uuids) {
            if g.shared_uuids().is_some() {
                self.import_failed = true;
                tracing::info!("[window] the renderer is on another GPU: frames come through host memory");
            }
            return false;
        }
        let id = g.slot_id();
        if let Some(i) = self.imports.get_mut(&id) {
            i.used = self.presents;
            return true;
        }
        match self.import_image(g) {
            Ok(i) => {
                if self.imports.is_empty() {
                    tracing::info!("[window] showing the renderer's present images directly (no copies through host memory)");
                    super::consumer::set(super::consumer::SHARED);
                }
                self.imports.insert(id, i);
                self.evict_imports();
                true
            }
            Err(e) => {
                tracing::warn!("[window] importing a present image: {e:#}; frames come through host memory");
                self.import_failed = true;
                super::consumer::set(super::consumer::HOST);
                false
            }
        }
    }

    fn import_image(&self, g: &GpuFrame) -> Result<Imported> {
        let e = g.export()?;
        let d = &self.device;
        unsafe {
            let mut ext = vk::ExternalMemoryImageCreateInfo::default().handle_types(share::HANDLE_TYPE);
            let image = d.create_image(&shared::image_info(g.width, g.height).push_next(&mut ext), None)?;
            let req = d.get_image_memory_requirements(image);
            let ty = match memory_type(&self.instance, self.physical, req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL) {
                Ok(t) => t,
                Err(err) => {
                    d.destroy_image(image, None);
                    return Err(err);
                }
            };
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
            match share::import(d, e.handle, vk::MemoryAllocateInfo::default().allocation_size(e.size).memory_type_index(ty).push_next(&mut dedicated)) {
                Ok(memory) => {
                    if let Err(err) = d.bind_image_memory(image, memory, 0) {
                        d.destroy_image(image, None);
                        d.free_memory(memory, None);
                        return Err(err.into());
                    }
                    Ok(Imported { image, memory, used: self.presents })
                }
                Err(err) => {
                    d.destroy_image(image, None);
                    Err(err)
                }
            }
        }
    }

    /// Keeps the 8 most recently used imports (the renderer has 4 slots,
    /// more across a resolution change).
    fn evict_imports(&mut self) {
        if self.imports.len() <= 8 {
            return;
        }
        let mut used: Vec<u64> = self.imports.values().map(|i| i.used).collect();
        used.sort_unstable();
        let cut = used[used.len() - 8];
        unsafe {
            let _ = self.device.device_wait_idle();
        }
        let old: Vec<u64> = self.imports.iter().filter(|(_, i)| i.used < cut).map(|(id, _)| *id).collect();
        for id in old {
            let i = self.imports.remove(&id).unwrap();
            unsafe {
                self.device.destroy_image(i.image, None);
                self.device.free_memory(i.memory, None);
            }
        }
    }

    fn redraw(&mut self) -> Result<()> {
        let Some(mut shown) = self.last.take() else { return Ok(()) };
        let r = self.draw(&mut shown);
        self.last = Some(shown);
        r
    }

    fn draw(&mut self, shown: &mut Shown) -> Result<()> {
        if self.swapchain == vk::SwapchainKHR::null() || self.extent.width == 0 {
            self.create_swapchain()?;
            if self.swapchain == vk::SwapchainKHR::null() {
                return Ok(());
            }
        }
        if let Shown::Frame(frame) = shown {
            self.ensure_source(frame.width, frame.height)?;
        }
        let d = &self.device;
        unsafe {
            d.wait_for_fences(&[self.fence], true, u64::MAX)?;
            // The image to blit from: uploaded, or the renderer's.
            let (src_image, src_layout, src_w, src_h) = match &*shown {
                Shown::Frame(frame) => {
                    let src = self.source.as_ref().unwrap();
                    std::ptr::copy_nonoverlapping(frame.argb.as_ptr(), src.mapped, frame.argb.len());
                    (src.image, vk::ImageLayout::TRANSFER_SRC_OPTIMAL, src.width, src.height)
                }
                Shown::Gpu { frame, .. } => (self.imports[&frame.slot_id()].image, vk::ImageLayout::GENERAL, frame.width, frame.height),
            };
            let index = match self.swapchain_fn.acquire_next_image(self.swapchain, u64::MAX, self.acquired, vk::Fence::null()) {
                Ok((i, _)) => i,
                Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => {
                    self.create_swapchain()?;
                    return Ok(());
                }
                Err(e) => return Err(e.into()),
            };
            d.reset_fences(&[self.fence])?;
            let target = self.images[index as usize];
            let cmd = self.cmd;
            d.reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())?;
            d.begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default().flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT))?;
            let range = vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1);
            let barrier = |image, old, new, src_access, dst_access| {
                vk::ImageMemoryBarrier::default()
                    .image(image)
                    .old_layout(old)
                    .new_layout(new)
                    .src_access_mask(src_access)
                    .dst_access_mask(dst_access)
                    .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                    .subresource_range(range)
            };
            let layers = vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1);
            let to_dst = barrier(target, vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::AccessFlags::empty(), vk::AccessFlags::TRANSFER_WRITE);
            match shown {
                Shown::Frame(_) => {
                    let src = self.source.as_ref().unwrap();
                    d.cmd_pipeline_barrier(
                        cmd,
                        vk::PipelineStageFlags::TOP_OF_PIPE,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &[barrier(src.image, vk::ImageLayout::UNDEFINED, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::AccessFlags::empty(), vk::AccessFlags::TRANSFER_WRITE), to_dst],
                    );
                    d.cmd_copy_buffer_to_image(
                        cmd,
                        src.buffer,
                        src.image,
                        vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                        &[vk::BufferImageCopy::default()
                            .image_subresource(layers)
                            .image_extent(vk::Extent3D { width: src.width, height: src.height, depth: 1 })],
                    );
                    d.cmd_pipeline_barrier(
                        cmd,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::PipelineStageFlags::TRANSFER,
                        vk::DependencyFlags::empty(),
                        &[],
                        &[],
                        &[barrier(
                            src.image,
                            vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                            vk::AccessFlags::TRANSFER_WRITE,
                            vk::AccessFlags::TRANSFER_READ,
                        )],
                    );
                }
                Shown::Gpu { acquired, .. } => {
                    // The renderer released the image to an external queue
                    // family after writing it (and the frame's timeline
                    // value was waited for): acquire it, once.
                    let mut b = vec![to_dst];
                    if !*acquired {
                        b.push(
                            vk::ImageMemoryBarrier::default()
                                .image(src_image)
                                .old_layout(vk::ImageLayout::GENERAL)
                                .new_layout(vk::ImageLayout::GENERAL)
                                .dst_access_mask(vk::AccessFlags::TRANSFER_READ)
                                .src_queue_family_index(vk::QUEUE_FAMILY_EXTERNAL)
                                .dst_queue_family_index(self.family)
                                .subresource_range(range),
                        );
                        *acquired = true;
                    }
                    d.cmd_pipeline_barrier(cmd, vk::PipelineStageFlags::TOP_OF_PIPE, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[], &b);
                }
            }
            d.cmd_clear_color_image(
                cmd,
                target,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &vk::ClearColorValue { float32: [0.0, 0.0, 0.0, 1.0] },
                &[range],
            );
            // Letterboxed, keeping the frame's aspect ratio.
            let (ew, eh) = (self.extent.width as f64, self.extent.height as f64);
            let scale = (ew / src_w as f64).min(eh / src_h as f64);
            let (w, h) = ((src_w as f64 * scale) as i32, (src_h as f64 * scale) as i32);
            let (x, y) = ((ew as i32 - w) / 2, (eh as i32 - h) / 2);
            d.cmd_blit_image(
                cmd,
                src_image,
                src_layout,
                target,
                vk::ImageLayout::TRANSFER_DST_OPTIMAL,
                &[vk::ImageBlit::default()
                    .src_subresource(layers)
                    .src_offsets([vk::Offset3D::default(), vk::Offset3D { x: src_w as i32, y: src_h as i32, z: 1 }])
                    .dst_subresource(layers)
                    .dst_offsets([vk::Offset3D { x, y, z: 0 }, vk::Offset3D { x: x + w.max(1), y: y + h.max(1), z: 1 }])],
                vk::Filter::LINEAR,
            );
            // Overlay hook: drawn over the blitted frame, its render pass ends
            // in PRESENT_SRC; nothing recorded when the overlay is hidden.
            let overlaid = self.overlay.as_mut().is_some_and(|o| o.record(cmd, index as usize));
            if !overlaid {
                d.cmd_pipeline_barrier(
                    cmd,
                    vk::PipelineStageFlags::TRANSFER,
                    vk::PipelineStageFlags::BOTTOM_OF_PIPE,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &[barrier(target, vk::ImageLayout::TRANSFER_DST_OPTIMAL, vk::ImageLayout::PRESENT_SRC_KHR, vk::AccessFlags::TRANSFER_WRITE, vk::AccessFlags::empty())],
                );
            }
            if let Some(dm) = self.dump.as_mut() {
                dm.record(&self.instance, self.physical, d, cmd, target, self.extent, self.format);
            }
            d.end_command_buffer(cmd)?;
            let waits = [self.acquired];
            let stages = [vk::PipelineStageFlags::TRANSFER];
            let cmds = [cmd];
            let signals = [self.rendered[index as usize]];
            d.queue_submit(
                self.queue,
                &[vk::SubmitInfo::default().wait_semaphores(&waits).wait_dst_stage_mask(&stages).command_buffers(&cmds).signal_semaphores(&signals)],
                self.fence,
            )?;
            if let Some(dm) = self.dump.as_mut() {
                dm.write(&self.device, self.fence);
            }
            let swapchains = [self.swapchain];
            let indices = [index];
            match self.swapchain_fn.queue_present(
                self.queue,
                &vk::PresentInfoKHR::default().wait_semaphores(&signals).swapchains(&swapchains).image_indices(&indices),
            ) {
                Ok(false) => self.dirty = false,
                Ok(true) | Err(vk::Result::ERROR_OUT_OF_DATE_KHR) => self.create_swapchain()?,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    /// Borderless full screen (SDL's desktop full screen: the display at the
    /// desktop's resolution), or back to the window it was.
    fn set_borderless(&mut self, on: bool) {
        match self.window.set_fullscreen(on) {
            Ok(()) => tracing::info!("[window] {}", if on { "borderless full screen" } else { "windowed" }),
            Err(e) => tracing::warn!("[window] {} failed: {e}", if on { "full screen" } else { "leaving full screen" }),
        }
    }

    /// Window events and the keyboard pad; redraws after a resize.
    pub fn poll(&mut self) -> Poll {
        let mut resized = false;
        let density = self.window.pixel_density().max(0.1);
        for e in self.events.poll_iter() {
            match e {
                Event::Quit { .. } => return Poll::Closed,
                Event::Window { win_event: WindowEvent::PixelSizeChanged(..) | WindowEvent::Resized(..), .. } => resized = true,
                // Overlay hooks: F1, the panel's keys and the mouse.
                // Alt+Enter and F11: Settings › Window.
                Event::KeyDown { scancode: Some(sc), repeat: false, keymod, .. }
                    if sc == Scancode::F11 || (matches!(sc, Scancode::Return | Scancode::KpEnter) && keymod.intersects(sdl3::keyboard::Mod::LALTMOD | sdl3::keyboard::Mod::RALTMOD)) =>
                {
                    crate::overlay::toggle_window();
                }
                Event::KeyDown { scancode: Some(sc), repeat, keymod, .. } => {
                    use crate::overlay::Key;
                    if matches!(sc, Scancode::Return | Scancode::KpEnter | Scancode::F11) && keymod.intersects(sdl3::keyboard::Mod::LALTMOD | sdl3::keyboard::Mod::RALTMOD) {
                        continue; // Alt+Enter held down
                    }
                    let key = match sc {
                        Scancode::F1 => Some(Key::F1),
                        Scancode::Up => Some(Key::Up),
                        Scancode::Down => Some(Key::Down),
                        Scancode::Left => Some(Key::Left),
                        Scancode::Right => Some(Key::Right),
                        Scancode::Return | Scancode::KpEnter | Scancode::Space => Some(Key::Enter),
                        Scancode::Escape => Some(Key::Escape),
                        Scancode::Q => Some(Key::Q),
                        Scancode::E => Some(Key::E),
                        _ => None,
                    };
                    if key.is_some_and(|k| crate::overlay::key(k, repeat)) {
                        self.dirty = true;
                    }
                }
                Event::MouseMotion { x, y, .. } => crate::overlay::mouse_move(x * density, y * density),
                Event::MouseButtonDown { mouse_btn: sdl3::mouse::MouseButton::Left, x, y, .. } => {
                    if crate::overlay::mouse_click(x * density, y * density) {
                        self.dirty = true;
                    }
                }
                Event::MouseWheel { y, .. } => {
                    if crate::overlay::mouse_wheel(y) {
                        self.dirty = true;
                    }
                }
                _ => {}
            }
        }
        if crate::overlay::take_vsync_change().is_some() {
            resized = true; // a new swapchain with the other present mode
        }
        if let Some(on) = crate::overlay::take_window_change() {
            self.set_borderless(on);
            resized = true;
        }
        let k = self.events.keyboard_state();
        // Alt+Enter isn't Start.
        let alt = k.is_scancode_pressed(Scancode::LAlt) || k.is_scancode_pressed(Scancode::RAlt);
        let on = |s| k.is_scancode_pressed(s) && !(alt && s == Scancode::Return);
        let mut pad = Pad::default();
        for (s, b) in [
            (Scancode::Up, buttons::DPAD_UP),
            (Scancode::Down, buttons::DPAD_DOWN),
            (Scancode::Left, buttons::DPAD_LEFT),
            (Scancode::Right, buttons::DPAD_RIGHT),
            (Scancode::Return, buttons::START),
            (Scancode::Backspace, buttons::BACK),
            (Scancode::Space, buttons::A),
            (Scancode::Z, buttons::A),
            (Scancode::X, buttons::B),
            (Scancode::Escape, buttons::B),
            (Scancode::C, buttons::X),
            (Scancode::V, buttons::Y),
            (Scancode::Q, buttons::LEFT_SHOULDER),
            (Scancode::E, buttons::RIGHT_SHOULDER),
        ] {
            if on(s) {
                pad.buttons |= b;
            }
        }
        let axis = |neg, pos| (if on(pos) { i16::MAX } else { 0 }).saturating_add(if on(neg) { i16::MIN + 1 } else { 0 });
        pad.thumbs = [axis(Scancode::A, Scancode::D), axis(Scancode::S, Scancode::W), axis(Scancode::J, Scancode::L), axis(Scancode::K, Scancode::I)];
        pad.right_trigger = if on(Scancode::LShift) { 255 } else { 0 };
        pad.left_trigger = if on(Scancode::LCtrl) { 255 } else { 0 };
        input::set(pad);
        if resized {
            if let Err(e) = self.create_swapchain().and_then(|_| self.redraw()) {
                tracing::warn!("[window] after a resize: {e:#}");
            }
        } else if self.dirty && self.last.is_some() {
            let _ = self.redraw();
        }
        Poll::Running
    }

    pub fn set_title(&mut self, title: &str) {
        let _ = self.window.set_title(title);
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            let _ = self.device.device_wait_idle();
            if let Some(o) = self.overlay.take() {
                o.destroy(); // overlay hook
            }
            if let Some(dm) = self.dump.take() {
                dm.destroy(&self.device);
            }
            if let Some(s) = self.source.take() {
                self.destroy_source(s);
            }
            for (_, i) in self.imports.drain() {
                self.device.destroy_image(i.image, None);
                self.device.free_memory(i.memory, None);
            }
            for s in self.rendered.drain(..) {
                self.device.destroy_semaphore(s, None);
            }
            self.device.destroy_semaphore(self.acquired, None);
            self.device.destroy_fence(self.fence, None);
            self.device.destroy_command_pool(self.pool, None);
            self.swapchain_fn.destroy_swapchain(self.swapchain, None);
            self.device.destroy_device(None);
            self.surface_fn.destroy_surface(self.surface, None);
            self.instance.destroy_instance(None);
        }
    }
}
