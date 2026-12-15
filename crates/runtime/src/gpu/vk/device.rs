//! The renderer's Vulkan instance and device (no surface: the window owns
//! presentation), memory helpers, and guest physical memory as a buffer.

use anyhow::{Context, Result, anyhow};
use ash::vk;
use std::ffi::CStr;

/// Device-local memory for images that live until shutdown, handed out
/// from 64 MiB blocks (one allocation per texture was ~50 us of the CP
/// each, and drivers cap the allocation count, often at 4,096).
#[derive(Default)]
pub struct Arena {
    /// Memory type, block, bytes used.
    blocks: Vec<(u32, vk::DeviceMemory, u64)>,
}

impl Arena {
    const BLOCK: u64 = 64 << 20;

    /// Memory for `req` at an offset, or None when it's large enough for an
    /// allocation of its own (over a quarter of a block).
    fn alloc(&mut self, gpu: &Gpu, req: &vk::MemoryRequirements, ty: u32) -> Result<Option<(vk::DeviceMemory, u64)>> {
        if req.size > Self::BLOCK / 4 {
            return Ok(None);
        }
        for b in self.blocks.iter_mut().rev().filter(|b| b.0 == ty) {
            let at = b.2.next_multiple_of(req.alignment.max(1));
            if at + req.size <= Self::BLOCK {
                b.2 = at + req.size;
                return Ok(Some((b.1, at)));
            }
        }
        let t0 = std::time::Instant::now();
        let memory = unsafe { gpu.device.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(Self::BLOCK).memory_type_index(ty), None)? };
        self.blocks.push((ty, memory, req.size));
        tracing::debug!("[vk] texture memory block {} (type {ty}): {:.2} ms", self.blocks.len(), t0.elapsed().as_secs_f64() * 1e3);
        Ok(Some((memory, 0)))
    }

    pub fn free(&mut self, d: &ash::Device) {
        for (_, m, _) in self.blocks.drain(..) {
            unsafe { d.free_memory(m, None) };
        }
    }
}

pub struct Gpu {
    _entry: ash::Entry,
    pub instance: ash::Instance,
    pub _physical: vk::PhysicalDevice,
    pub device: ash::Device,
    /// The renderer's Vulkan pipeline cache (`vk::prebuild`); null until it
    /// sets one.
    pub pipeline_cache: vk::PipelineCache,
    pub queue: vk::Queue,
    pub family: u32,
    pub limits: vk::PhysicalDeviceLimits,
    pub name: String,
    /// D24_UNORM_S8_UINT if supported, else D32_SFLOAT_S8_UINT.
    pub d24s8: vk::Format,
    memory: vk::PhysicalDeviceMemoryProperties,
    host_memory: Option<(ash::ext::external_memory_host::Device, u64)>,
    /// VK_KHR_external_memory_fd: present images the window imports.
    pub memory_fd: Option<ash::khr::external_memory_fd::Device>,
    /// The device and driver UUIDs: another device may import our memory
    /// only if both match.
    pub uuids: ([u8; 16], [u8; 16]),
    /// VK_EXT_graphics_pipeline_library with fast linking: pipelines are
    /// linked from cached parts (`vk::library`). `ITC_PIPELINE_LIBRARIES=0`
    /// off.
    pub pipeline_libraries: bool,
    /// descriptorBindingPartiallyBound: the texture set's unused bindings
    /// are left unwritten (only what a draw samples is written).
    /// `ITC_PARTIAL_SET1=0` off.
    pub partially_bound: bool,
    /// VK_KHR_push_descriptor with room for the 32 texture bindings: draws
    /// push their textures instead of binding cached sets.
    /// `ITC_PUSH_TEXTURES=0` off.
    pub push_descriptor: Option<ash::khr::push_descriptor::Device>,
}

pub const PHYSICAL_SIZE: u64 = 512 << 20;

impl Gpu {
    pub fn new() -> Result<Gpu> {
        let _init = super::super::VULKAN_INIT.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            let entry = ash::Entry::load().context("loading Vulkan")?;
            let app = vk::ApplicationInfo::default()
                .application_name(c"Import Tuner Challenge")
                .engine_name(c"itc-runtime renderer")
                .api_version(vk::make_api_version(0, 1, 3, 0));
            let validation = std::env::var("ITC_VK_VALIDATION").is_ok_and(|v| v != "0");
            let layers = [c"VK_LAYER_KHRONOS_validation".as_ptr()];
            let mut info = vk::InstanceCreateInfo::default().application_info(&app);
            if validation {
                info = info.enabled_layer_names(&layers);
            }
            let instance = entry.create_instance(&info, None).context("vkCreateInstance (renderer)")?;
            let mut chosen = None;
            for pd in instance.enumerate_physical_devices()? {
                let props = instance.get_physical_device_properties(pd);
                if props.api_version < vk::make_api_version(0, 1, 3, 0) {
                    continue;
                }
                let families = instance.get_physical_device_queue_family_properties(pd);
                let Some(f) = families.iter().position(|f| f.queue_flags.contains(vk::QueueFlags::GRAPHICS | vk::QueueFlags::COMPUTE)) else {
                    continue;
                };
                let discrete = props.device_type == vk::PhysicalDeviceType::DISCRETE_GPU;
                if chosen.is_none() || discrete {
                    chosen = Some((pd, f as u32, props));
                }
            }
            let (physical, family, props) = chosen.ok_or_else(|| anyhow!("no Vulkan 1.3 device with a graphics queue"))?;
            let name = CStr::from_ptr(props.device_name.as_ptr()).to_string_lossy().into_owned();
            let exts = instance.enumerate_device_extension_properties(physical)?;
            let has = |n: &CStr| exts.iter().any(|e| CStr::from_ptr(e.extension_name.as_ptr()) == n);
            let host_ext = has(ash::ext::external_memory_host::NAME) && std::env::var("ITC_NO_HOST_IMPORT").is_err();
            let mut dev_exts = Vec::new();
            if host_ext {
                dev_exts.push(ash::ext::external_memory_host::NAME.as_ptr());
            }
            let fd_ext = has(ash::khr::external_memory_fd::NAME) && std::env::var("ITC_SHARED_PRESENT").map_or(true, |v| v != "0");
            if fd_ext {
                dev_exts.push(ash::khr::external_memory_fd::NAME.as_ptr());
            }
            let gpl_ext = has(ash::ext::graphics_pipeline_library::NAME) && has(ash::khr::pipeline_library::NAME);
            let pipeline_libraries = gpl_ext && std::env::var("ITC_PIPELINE_LIBRARIES").map_or(true, |v| v != "0") && {
                let mut gf = vk::PhysicalDeviceGraphicsPipelineLibraryFeaturesEXT::default();
                let mut f2 = vk::PhysicalDeviceFeatures2::default().push_next(&mut gf);
                instance.get_physical_device_features2(physical, &mut f2);
                let mut gp = vk::PhysicalDeviceGraphicsPipelineLibraryPropertiesEXT::default();
                let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut gp);
                instance.get_physical_device_properties2(physical, &mut p2);
                gf.graphics_pipeline_library == vk::TRUE && gp.graphics_pipeline_library_fast_linking == vk::TRUE
            };
            let push_ext = has(ash::khr::push_descriptor::NAME) && std::env::var("ITC_PUSH_TEXTURES").map_or(true, |v| v != "0") && {
                let mut pp = vk::PhysicalDevicePushDescriptorPropertiesKHR::default();
                let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut pp);
                instance.get_physical_device_properties2(physical, &mut p2);
                pp.max_push_descriptors >= 32
            };
            if push_ext {
                dev_exts.push(ash::khr::push_descriptor::NAME.as_ptr());
            }
            if pipeline_libraries {
                dev_exts.push(ash::khr::pipeline_library::NAME.as_ptr());
                dev_exts.push(ash::ext::graphics_pipeline_library::NAME.as_ptr());
            }
            let supported = instance.get_physical_device_features(physical);
            let features = vk::PhysicalDeviceFeatures::default()
                .geometry_shader(supported.geometry_shader == vk::TRUE)
                .sampler_anisotropy(supported.sampler_anisotropy == vk::TRUE)
                .texture_compression_bc(supported.texture_compression_bc == vk::TRUE)
                .independent_blend(supported.independent_blend == vk::TRUE)
                .vertex_pipeline_stores_and_atomics(supported.vertex_pipeline_stores_and_atomics == vk::TRUE)
                .fragment_stores_and_atomics(supported.fragment_stores_and_atomics == vk::TRUE)
                .sample_rate_shading(supported.sample_rate_shading == vk::TRUE);
            if supported.geometry_shader != vk::TRUE {
                tracing::warn!("[vk] no geometry shaders: rectangle lists will draw wrong");
            }
            let partially_bound = std::env::var("ITC_PARTIAL_SET1").map_or(true, |v| v != "0") && {
                let mut f12 = vk::PhysicalDeviceVulkan12Features::default();
                let mut f2 = vk::PhysicalDeviceFeatures2::default().push_next(&mut f12);
                instance.get_physical_device_features2(physical, &mut f2);
                f12.descriptor_binding_partially_bound == vk::TRUE
            };
            let mut f12 = vk::PhysicalDeviceVulkan12Features::default().timeline_semaphore(true).descriptor_binding_partially_bound(partially_bound);
            let mut f13 = vk::PhysicalDeviceVulkan13Features::default().dynamic_rendering(true);
            let mut fgpl = vk::PhysicalDeviceGraphicsPipelineLibraryFeaturesEXT::default().graphics_pipeline_library(true);
            let priorities = [1.0f32];
            let queues = [vk::DeviceQueueCreateInfo::default().queue_family_index(family).queue_priorities(&priorities)];
            let mut info = vk::DeviceCreateInfo::default()
                .queue_create_infos(&queues)
                .enabled_extension_names(&dev_exts)
                .enabled_features(&features)
                .push_next(&mut f12)
                .push_next(&mut f13);
            if pipeline_libraries {
                info = info.push_next(&mut fgpl);
            }
            let device = instance.create_device(physical, &info, None).context("vkCreateDevice (renderer)")?;
            let queue = device.get_device_queue(family, 0);
            let memory = instance.get_physical_device_memory_properties(physical);
            let fp = instance.get_physical_device_format_properties(physical, vk::Format::D24_UNORM_S8_UINT);
            let d24s8 = if fp.optimal_tiling_features.contains(vk::FormatFeatureFlags::DEPTH_STENCIL_ATTACHMENT) {
                vk::Format::D24_UNORM_S8_UINT
            } else {
                vk::Format::D32_SFLOAT_S8_UINT
            };
            let uuids = physical_uuids(&instance, physical);
            let memory_fd = fd_ext.then(|| ash::khr::external_memory_fd::Device::new(&instance, &device));
            let push_descriptor = push_ext.then(|| ash::khr::push_descriptor::Device::new(&instance, &device));
            let host_memory = if host_ext {
                let mut hp = vk::PhysicalDeviceExternalMemoryHostPropertiesEXT::default();
                let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut hp);
                instance.get_physical_device_properties2(physical, &mut p2);
                let align = hp.min_imported_host_pointer_alignment;
                Some((ash::ext::external_memory_host::Device::new(&instance, &device), align))
            } else {
                None
            };
            Ok(Gpu {
                _entry: entry,
                instance,
                _physical: physical,
                device,
                pipeline_cache: vk::PipelineCache::null(),
                queue,
                family,
                limits: props.limits,
                name,
                d24s8,
                memory,
                host_memory,
                memory_fd,
                uuids,
                pipeline_libraries,
                partially_bound,
                push_descriptor,
            })
        }
    }

    /// Whether a 2D optimal-tiling image of `format` with `usage` can have
    /// `samples` samples per pixel.
    pub fn supports_samples(&self, format: vk::Format, usage: vk::ImageUsageFlags, samples: u32) -> bool {
        let r = unsafe {
            self.instance.get_physical_device_image_format_properties(
                self._physical,
                format,
                vk::ImageType::TYPE_2D,
                vk::ImageTiling::OPTIMAL,
                usage,
                vk::ImageCreateFlags::empty(),
            )
        };
        r.is_ok_and(|p| p.sample_counts.contains(vk::SampleCountFlags::from_raw(samples)))
    }

    /// Per-sample fragment shading (SampleId), for EDRAM transfers into
    /// multisampled targets.
    pub fn sample_rate_shading(&self) -> bool {
        unsafe { self.instance.get_physical_device_features(self._physical).sample_rate_shading == vk::TRUE }
    }

    pub fn memory_type(&self, bits: u32, want: vk::MemoryPropertyFlags, prefer: vk::MemoryPropertyFlags) -> Result<u32> {
        let ok = |i: u32, f: vk::MemoryPropertyFlags| bits & (1 << i) != 0 && self.memory.memory_types[i as usize].property_flags.contains(f);
        (0..self.memory.memory_type_count)
            .find(|&i| ok(i, want | prefer))
            .or_else(|| (0..self.memory.memory_type_count).find(|&i| ok(i, want)))
            .ok_or_else(|| anyhow!("no Vulkan memory type {want:?}"))
    }

    /// A persistently mapped host-visible buffer.
    pub fn host_buffer(&self, size: u64, usage: vk::BufferUsageFlags, cached: bool) -> Result<(vk::Buffer, vk::DeviceMemory, *mut u8)> {
        unsafe {
            let d = &self.device;
            let buffer = d.create_buffer(&vk::BufferCreateInfo::default().size(size).usage(usage), None)?;
            let req = d.get_buffer_memory_requirements(buffer);
            let want = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let prefer = if cached { vk::MemoryPropertyFlags::HOST_CACHED } else { vk::MemoryPropertyFlags::empty() };
            let memory = d.allocate_memory(
                &vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(self.memory_type(req.memory_type_bits, want, prefer)?),
                None,
            )?;
            d.bind_buffer_memory(buffer, memory, 0)?;
            let ptr = d.map_memory(memory, 0, size, vk::MemoryMapFlags::empty())? as *mut u8;
            Ok((buffer, memory, ptr))
        }
    }

    /// A persistently mapped host-visible buffer, in memory with `prefer` if
    /// there is some (device-local and host-visible: the GPU reads it fast).
    pub fn host_buffer_prefer(&self, size: u64, usage: vk::BufferUsageFlags, prefer: vk::MemoryPropertyFlags) -> Result<(vk::Buffer, vk::DeviceMemory, *mut u8)> {
        unsafe {
            let d = &self.device;
            let buffer = d.create_buffer(&vk::BufferCreateInfo::default().size(size).usage(usage), None)?;
            let req = d.get_buffer_memory_requirements(buffer);
            let want = vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT;
            let ty = self.memory_type(req.memory_type_bits, want, prefer)?;
            let memory = match d.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(ty), None) {
                Ok(m) => m,
                // The preferred heap may be small (256 MB without resizable BAR).
                Err(_) => d.allocate_memory(
                    &vk::MemoryAllocateInfo::default()
                        .allocation_size(req.size)
                        .memory_type_index(self.memory_type(req.memory_type_bits, want, vk::MemoryPropertyFlags::empty())?),
                    None,
                )?,
            };
            d.bind_buffer_memory(buffer, memory, 0)?;
            let ptr = d.map_memory(memory, 0, size, vk::MemoryMapFlags::empty())? as *mut u8;
            Ok((buffer, memory, ptr))
        }
    }

    /// A device-local buffer.
    pub fn device_buffer(&self, size: u64, usage: vk::BufferUsageFlags) -> Result<(vk::Buffer, vk::DeviceMemory)> {
        unsafe {
            let d = &self.device;
            let buffer = d.create_buffer(&vk::BufferCreateInfo::default().size(size).usage(usage), None)?;
            let req = d.get_buffer_memory_requirements(buffer);
            let memory = d.allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(self.memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL, vk::MemoryPropertyFlags::empty())?),
                None,
            )?;
            d.bind_buffer_memory(buffer, memory, 0)?;
            Ok((buffer, memory))
        }
    }

    /// Guest physical memory (host `GUEST_BASE + 0xA0000000`, 512 MiB) as a
    /// storage buffer: imported if the driver takes the pointer, otherwise a
    /// host-visible mirror (returned mapped).
    pub fn physical_memory_buffer(&self) -> Result<(vk::Buffer, vk::DeviceMemory, bool, *mut u8)> {
        let usage = vk::BufferUsageFlags::STORAGE_BUFFER | vk::BufferUsageFlags::TRANSFER_SRC | vk::BufferUsageFlags::TRANSFER_DST;
        if let Some((ext, align)) = &self.host_memory {
            let ptr = (abi::GUEST_BASE + 0xA000_0000) as *mut std::ffi::c_void;
            match unsafe { self.import_host(ext, *align, ptr, usage) } {
                Ok((b, m)) => return Ok((b, m, true, std::ptr::null_mut())),
                Err(e) => tracing::warn!("[vk] importing guest physical memory failed ({e:#}); using a mirror"),
            }
        }
        let (b, m, p) = self.host_buffer(PHYSICAL_SIZE, usage, false)?;
        Ok((b, m, false, p))
    }

    unsafe fn import_host(
        &self,
        ext: &ash::ext::external_memory_host::Device,
        align: u64,
        ptr: *mut std::ffi::c_void,
        usage: vk::BufferUsageFlags,
    ) -> Result<(vk::Buffer, vk::DeviceMemory)> {
        unsafe {
            if (ptr as u64) % align != 0 || PHYSICAL_SIZE % align != 0 {
                return Err(anyhow!("alignment {align}"));
            }
            let ty = vk::ExternalMemoryHandleTypeFlags::HOST_ALLOCATION_EXT;
            let mut props = vk::MemoryHostPointerPropertiesEXT::default();
            let r = (ext.fp().get_memory_host_pointer_properties_ext)(self.device.handle(), ty, ptr, &mut props);
            if r != vk::Result::SUCCESS {
                return Err(anyhow!("vkGetMemoryHostPointerPropertiesEXT: {r}"));
            }
            let mut ext_info = vk::ExternalMemoryBufferCreateInfo::default().handle_types(ty);
            let buffer = self.device.create_buffer(&vk::BufferCreateInfo::default().size(PHYSICAL_SIZE).usage(usage).push_next(&mut ext_info), None)?;
            let req = self.device.get_buffer_memory_requirements(buffer);
            let bits = props.memory_type_bits & req.memory_type_bits;
            let index = self.memory_type(bits, vk::MemoryPropertyFlags::HOST_VISIBLE, vk::MemoryPropertyFlags::HOST_COHERENT)?;
            let mut import = vk::ImportMemoryHostPointerInfoEXT::default().handle_type(ty).host_pointer(ptr);
            let memory = match self
                .device
                .allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(PHYSICAL_SIZE).memory_type_index(index).push_next(&mut import), None)
            {
                Ok(m) => m,
                Err(e) => {
                    self.device.destroy_buffer(buffer, None);
                    return Err(anyhow!("vkAllocateMemory (import): {e}"));
                }
            };
            self.device.bind_buffer_memory(buffer, memory, 0)?;
            Ok((buffer, memory))
        }
    }

    pub fn image(
        &self,
        ty: vk::ImageType,
        format: vk::Format,
        w: u32,
        h: u32,
        depth: u32,
        layers: u32,
        usage: vk::ImageUsageFlags,
        view_type: vk::ImageViewType,
    ) -> Result<(vk::Image, vk::DeviceMemory, vk::ImageView)> {
        self.image_levels(ty, format, w, h, depth, layers, 1, usage, view_type)
    }

    /// An image with `levels` mip levels (its view covers them all).
    #[allow(clippy::too_many_arguments)]
    pub fn image_levels(
        &self,
        ty: vk::ImageType,
        format: vk::Format,
        w: u32,
        h: u32,
        depth: u32,
        layers: u32,
        levels: u32,
        usage: vk::ImageUsageFlags,
        view_type: vk::ImageViewType,
    ) -> Result<(vk::Image, vk::DeviceMemory, vk::ImageView)> {
        self.image_flags(ty, format, w, h, depth, layers, levels, usage, view_type, vk::ImageCreateFlags::empty())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn image_flags(
        &self,
        ty: vk::ImageType,
        format: vk::Format,
        w: u32,
        h: u32,
        depth: u32,
        layers: u32,
        levels: u32,
        usage: vk::ImageUsageFlags,
        view_type: vk::ImageViewType,
        extra: vk::ImageCreateFlags,
    ) -> Result<(vk::Image, vk::DeviceMemory, vk::ImageView)> {
        self.image_samples(ty, format, w, h, depth, layers, levels, usage, view_type, extra, vk::SampleCountFlags::TYPE_1)
    }

    /// A single-sample image for a texture, with no view: memory from the
    /// arena (the returned memory is null then) or its own allocation.
    #[allow(clippy::too_many_arguments)]
    pub fn texture_image(
        &self,
        arena: &mut Arena,
        ty: vk::ImageType,
        format: vk::Format,
        w: u32,
        h: u32,
        depth: u32,
        layers: u32,
        levels: u32,
        usage: vk::ImageUsageFlags,
        flags: vk::ImageCreateFlags,
    ) -> Result<(vk::Image, vk::DeviceMemory)> {
        unsafe {
            let d = &self.device;
            let image = d.create_image(
                &vk::ImageCreateInfo::default()
                    .flags(flags)
                    .image_type(ty)
                    .format(format)
                    .extent(vk::Extent3D { width: w, height: h, depth })
                    .mip_levels(levels)
                    .array_layers(layers)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(usage),
                None,
            )?;
            let req = d.get_image_memory_requirements(image);
            let mt = self.memory_type(req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL, vk::MemoryPropertyFlags::empty())?;
            if let Some((memory, offset)) = arena.alloc(self, &req, mt)? {
                d.bind_image_memory(image, memory, offset)?;
                return Ok((image, vk::DeviceMemory::null()));
            }
            let memory = d.allocate_memory(&vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(mt), None)?;
            d.bind_image_memory(image, memory, 0)?;
            Ok((image, memory))
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn image_samples(
        &self,
        ty: vk::ImageType,
        format: vk::Format,
        w: u32,
        h: u32,
        depth: u32,
        layers: u32,
        levels: u32,
        usage: vk::ImageUsageFlags,
        view_type: vk::ImageViewType,
        extra: vk::ImageCreateFlags,
        samples: vk::SampleCountFlags,
    ) -> Result<(vk::Image, vk::DeviceMemory, vk::ImageView)> {
        unsafe {
            let d = &self.device;
            let flags = extra | if view_type == vk::ImageViewType::CUBE { vk::ImageCreateFlags::CUBE_COMPATIBLE } else { vk::ImageCreateFlags::empty() };
            let image = d.create_image(
                &vk::ImageCreateInfo::default()
                    .flags(flags)
                    .image_type(ty)
                    .format(format)
                    .extent(vk::Extent3D { width: w, height: h, depth })
                    .mip_levels(levels)
                    .array_layers(layers)
                    .samples(samples)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(usage),
                None,
            )?;
            let req = d.get_image_memory_requirements(image);
            let memory = d.allocate_memory(
                &vk::MemoryAllocateInfo::default().allocation_size(req.size).memory_type_index(self.memory_type(
                    req.memory_type_bits,
                    vk::MemoryPropertyFlags::DEVICE_LOCAL,
                    vk::MemoryPropertyFlags::empty(),
                )?),
                None,
            )?;
            d.bind_image_memory(image, memory, 0)?;
            let aspect = if matches!(format, vk::Format::D24_UNORM_S8_UINT | vk::Format::D32_SFLOAT_S8_UINT) {
                vk::ImageAspectFlags::DEPTH
            } else {
                vk::ImageAspectFlags::COLOR
            };
            // With EXTENDED_USAGE the format may not allow every usage: the
            // default view only samples (and is a target or copy destination).
            let mut view_usage = vk::ImageViewUsageCreateInfo::default().usage(usage & !vk::ImageUsageFlags::STORAGE);
            let mut info = vk::ImageViewCreateInfo::default();
            if extra.contains(vk::ImageCreateFlags::EXTENDED_USAGE) {
                info = info.push_next(&mut view_usage);
            }
            let view = d.create_image_view(
                &info
                    .image(image)
                    .view_type(view_type)
                    .format(format)
                    .subresource_range(vk::ImageSubresourceRange::default().aspect_mask(aspect).level_count(levels).layer_count(layers)),
                None,
            )?;
            Ok((image, memory, view))
        }
    }

    /// A 2D image with `samples` samples per pixel whose view covers
    /// `aspect` (depth+stencil for attachments).
    #[allow(clippy::too_many_arguments)]
    pub fn image_aspect(
        &self,
        format: vk::Format,
        w: u32,
        h: u32,
        samples: u32,
        usage: vk::ImageUsageFlags,
        aspect: vk::ImageAspectFlags,
        flags: vk::ImageCreateFlags,
    ) -> Result<(vk::Image, vk::DeviceMemory, vk::ImageView)> {
        let samples = vk::SampleCountFlags::from_raw(samples.max(1));
        let (image, memory, view) =
            self.image_samples(vk::ImageType::TYPE_2D, format, w, h, 1, 1, 1, usage, vk::ImageViewType::TYPE_2D, flags, samples)?;
        if aspect == vk::ImageAspectFlags::COLOR {
            return Ok((image, memory, view));
        }
        unsafe {
            self.device.destroy_image_view(view, None);
            let view = self.device.create_image_view(
                &vk::ImageViewCreateInfo::default()
                    .image(image)
                    .view_type(vk::ImageViewType::TYPE_2D)
                    .format(format)
                    .subresource_range(vk::ImageSubresourceRange::default().aspect_mask(aspect).level_count(1).layer_count(1)),
                None,
            )?;
            Ok((image, memory, view))
        }
    }

    pub fn shader_module(&self, spirv: &[u32]) -> Result<vk::ShaderModule> {
        unsafe { Ok(self.device.create_shader_module(&vk::ShaderModuleCreateInfo::default().code(spirv), None)?) }
    }
}

impl Drop for Gpu {
    fn drop(&mut self) {
        unsafe {
            if self.pipeline_cache != vk::PipelineCache::null() {
                self.device.destroy_pipeline_cache(self.pipeline_cache, None);
            }
            self.device.destroy_device(None);
            self.instance.destroy_instance(None);
        }
    }
}

/// A physical device's device and driver UUIDs (Vulkan 1.1).
pub fn physical_uuids(instance: &ash::Instance, physical: vk::PhysicalDevice) -> ([u8; 16], [u8; 16]) {
    let mut id = vk::PhysicalDeviceIDProperties::default();
    let mut p2 = vk::PhysicalDeviceProperties2::default().push_next(&mut id);
    unsafe { instance.get_physical_device_properties2(physical, &mut p2) };
    (id.device_uuid, id.driver_uuid)
}

