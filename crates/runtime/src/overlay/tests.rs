use super::*;
use ash::vk;
use settings::{Detail, FrameLimit, Settings};

fn forced(o: &mut Overlay, stats: Option<StatsMode>, panel: Option<Tab>, toast: bool) {
    o.forced = Forced { stats: Some(stats), panel, toast };
}

fn sample_achievements() -> Vec<Achievement> {
    (2..12)
        .map(|i| Achievement {
            id: i,
            name: format!("Rival {i}"),
            description: "Defeated a rival.".into(),
            unachieved: "Achievement will be unlocked by defeating this rival on the highway at night.".into(),
            gamerscore: 10 * i,
            image_id: i as u32,
            secret: i > 8,
            icon: Some((4, 4, [200u8, 40, 40, 255].repeat(16))),
        })
        .collect()
}

#[test]
fn hidden_builds_nothing() {
    let mut o = Overlay::default();
    o.forced = Forced::default();
    o.settings.show_stats = StatsMode::Off;
    assert!(!o.build(1920, 1080));
    assert!(o.list.quads.is_empty());
}

/// Every element at the three target resolutions: inside the screen,
/// anchored as the spec says, and the panel's quads inside the panel.
#[test]
fn layout_at_three_resolutions() {
    for (w, h) in [(3440, 1440), (1920, 1080), (1280, 800)] {
        for tab in [Tab::Settings, Tab::Achievements] {
            let mut o = Overlay::default();
            o.achievements.set_list(sample_achievements());
            o.achievements.unlocked.insert(3, 1_796_083_200);
            forced(&mut o, Some(StatsMode::Full), Some(tab), true);
            assert!(o.build(w, h));
            let l = Layout::new(w, h, o.settings.ui_scale);
            for q in &o.list.quads {
                assert!(q.x0 >= 0.0 && q.y0 >= 0.0 && q.x1 <= w as f32 && q.y1 <= h as f32, "{w}x{h}: quad off screen {q:?}");
            }
            let panel = l.panel();
            let stats = l.stats(StatsMode::Full, settings::Corner::TopLeft);
            let toast = l.toast();
            // The three don't overlap.
            assert!(stats.intersect(&panel).w == 0.0 || stats.intersect(&panel).h == 0.0);
            assert!(toast.intersect(&panel).w == 0.0 || toast.intersect(&panel).h == 0.0, "{w}x{h}: toast under the panel");
            assert!(panel.y >= l.margin() && panel.bottom() <= h as f32 - l.margin());
            // Hit rectangles stay inside the panel.
            for (r, hit) in &o.hits {
                assert!(r.x >= panel.x - 0.5 && r.right() <= panel.right() + 0.5 && r.y >= panel.y - 0.5 && r.bottom() <= panel.bottom() + 0.5, "{w}x{h} {hit:?} {r:?}");
            }
            assert!(o.rows > 1);
        }
    }
}

#[test]
fn panel_navigation_changes_settings() {
    let _g = panel_test_lock();
    let mut o = Overlay::default();
    o.forced = Forced::default();
    o.set_open(true);
    assert!(is_open());
    assert!(o.build(1920, 1080));
    o.focus = [0, 0];
    // Down to "Show stats" (row 10), right twice: Off -> Compact -> Full.
    for _ in 0..10 {
        o.move_focus(1);
    }
    assert_eq!(o.focus[0], 10);
    o.change(1);
    assert_eq!(o.settings.show_stats, StatsMode::Compact);
    o.change(1);
    assert_eq!(o.settings.show_stats, StatsMode::Full);
    o.change(1);
    assert_eq!(o.settings.show_stats, StatsMode::Full);
    // Master volume (row 12): left lowers by 5.
    o.move_focus(2);
    o.change(-1);
    assert_eq!(o.settings.master_volume, 95);
    // A click on the "Compact" segment of Show stats.
    assert!(o.build(1920, 1080));
    let (r, _) = *o.hits.iter().find(|(_, h)| *h == Hit::Seg(10, 1)).expect("Show stats segment drawn");
    o.click(r.x + 2.0, r.y + 2.0);
    assert_eq!(o.settings.show_stats, StatsMode::Compact);
    // Frame limit (row 3): all four rates, and no further.
    o.focus = [3, 0];
    for want in [FrameLimit::F60, FrameLimit::F120, FrameLimit::F240, FrameLimit::F240] {
        o.change(1);
        assert_eq!(o.settings.frame_limit, want);
    }
    o.change(-1);
    assert_eq!(o.settings.frame_limit, FrameLimit::F120);
    // Aspect ratio (row 6): 16:9 (default), 21:9.
    o.focus = [6, 0];
    assert_eq!(o.settings.aspect, super::settings::Aspect::Standard);
    o.change(1);
    assert_eq!(o.settings.aspect, super::settings::Aspect::Wide);
    o.change(-1);
    assert_eq!(o.settings.aspect, super::settings::Aspect::Standard);
    // Shadows (row 7) and Reflections (row 8): High (default), Medium, Low.
    for (row, get) in [(7, (|s: &Settings| s.shadows) as fn(&Settings) -> Detail), (8, |s: &Settings| s.reflections)] {
        o.focus = [row, 0];
        assert_eq!(get(&o.settings), Detail::High);
        o.change(-1);
        assert_eq!(get(&o.settings), Detail::Medium);
        o.change(-1);
        assert_eq!(get(&o.settings), Detail::Low);
        o.change(-1);
        assert_eq!(get(&o.settings), Detail::Low);
        o.change(1);
        o.change(1);
        assert_eq!(get(&o.settings), Detail::High);
    }
    // Window (row 0): Windowed (default), Borderless, and the hotkey's toggle.
    o.focus = [0, 0];
    assert_eq!(o.settings.window, super::settings::WindowMode::Windowed);
    o.change(1);
    assert_eq!(o.settings.window, super::settings::WindowMode::Borderless);
    assert_eq!(take_window_change(), Some(true));
    assert_eq!(take_window_change(), None);
    o.toggle_window();
    assert_eq!(o.settings.window, super::settings::WindowMode::Windowed);
    assert_eq!(take_window_change(), Some(false));
    // Menu limit (row 4): 30 (default), 60.
    o.focus = [4, 0];
    assert_eq!(o.settings.menu_limit, super::settings::MenuLimit::F30);
    o.change(1);
    assert_eq!(o.settings.menu_limit, super::settings::MenuLimit::F60);
    o.change(1);
    assert_eq!(o.settings.menu_limit, super::settings::MenuLimit::F60);
    o.change(-1);
    assert_eq!(o.settings.menu_limit, super::settings::MenuLimit::F30);
    // Tabs, then close: the pad keeps nothing held from before.
    o.switch_tab(1);
    assert_eq!(o.tab, Tab::Achievements);
    o.set_open(false);
    assert!(!is_open());
    let held = Pad { buttons: buttons::B, ..Default::default() };
    assert_eq!(filter_pad(0, held).buttons, 0);
    assert_eq!(filter_pad(0, Pad::default()).buttons, 0);
    assert_eq!(filter_pad(0, held).buttons, buttons::B);
}

/// The overlay drawn by the Vulkan pipeline into an offscreen image
/// matches the CPU raster (frame dumps) pixel for pixel, within rounding.
#[test]
fn gpu_matches_cpu_raster() {
    let (w, h) = (1280u32, 800u32);
    let mut o = Overlay::default();
    o.achievements.set_list(sample_achievements());
    o.achievements.unlocked.insert(2, 1_796_083_200);
    forced(&mut o, Some(StatsMode::Full), Some(Tab::Achievements), true);
    assert!(o.build(w, h));
    let bg = 0xFF20_4060u32;
    let mut cpu = vec![bg; (w * h) as usize];
    raster::draw(&o.list, &o.atlas, &mut cpu, w, h);
    let Some(gpu) = (unsafe { render_offscreen(&o.list, &mut o.atlas, w, h, bg) }) else {
        eprintln!("skipping: no Vulkan device");
        return;
    };
    let mut worst = 0;
    let mut off = 0;
    for (a, b) in cpu.iter().zip(&gpu) {
        let d = (0..3).map(|s| (((a >> (s * 8)) & 0xFF) as i32 - ((b >> (s * 8)) & 0xFF) as i32).abs()).max().unwrap();
        worst = worst.max(d);
        if d > 2 {
            off += 1;
        }
    }
    assert!(cpu.iter().filter(|&&p| p != bg).count() > 50_000, "the overlay drew too little");
    assert!(off < 50 && worst <= 40, "GPU vs CPU: {off} pixels differ by more than 2, worst {worst}");
}

unsafe fn render_offscreen(list: &DrawList, atlas: &mut Atlas, w: u32, h: u32, bg: u32) -> Option<Vec<u32>> {
    unsafe {
        let _init = crate::gpu::VULKAN_INIT.lock().unwrap_or_else(|e| e.into_inner());
        let entry = ash::Entry::load().ok()?;
        let app = vk::ApplicationInfo::default().api_version(vk::make_api_version(0, 1, 1, 0));
        // ITC_VK_VALIDATION=1 checks the overlay's commands too.
        let layers = [c"VK_LAYER_KHRONOS_validation".as_ptr()];
        let mut info = vk::InstanceCreateInfo::default().application_info(&app);
        if std::env::var("ITC_VK_VALIDATION").is_ok_and(|v| v != "0") {
            info = info.enabled_layer_names(&layers);
        }
        let instance = entry.create_instance(&info, None).ok()?;
        let pd = *instance.enumerate_physical_devices().ok()?.first()?;
        let family = instance.get_physical_device_queue_family_properties(pd).iter().position(|f| f.queue_flags.contains(vk::QueueFlags::GRAPHICS))? as u32;
        let prio = [1.0f32];
        let qi = [vk::DeviceQueueCreateInfo::default().queue_family_index(family).queue_priorities(&prio)];
        let device = instance.create_device(pd, &vk::DeviceCreateInfo::default().queue_create_infos(&qi), None).ok()?;
        drop(_init);
        let queue = device.get_device_queue(family, 0);
        let props = instance.get_physical_device_memory_properties(pd);
        let format = vk::Format::B8G8R8A8_UNORM;
        let image = device
            .create_image(
                &vk::ImageCreateInfo::default()
                    .image_type(vk::ImageType::TYPE_2D)
                    .format(format)
                    .extent(vk::Extent3D { width: w, height: h, depth: 1 })
                    .mip_levels(1)
                    .array_layers(1)
                    .samples(vk::SampleCountFlags::TYPE_1)
                    .tiling(vk::ImageTiling::OPTIMAL)
                    .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::TRANSFER_SRC),
                None,
            )
            .ok()?;
        let req = device.get_image_memory_requirements(image);
        let mem = device
            .allocate_memory(
                &vk::MemoryAllocateInfo::default()
                    .allocation_size(req.size)
                    .memory_type_index(super::vk::memory_type(&props, req.memory_type_bits, vk::MemoryPropertyFlags::DEVICE_LOCAL).ok()?),
                None,
            )
            .ok()?;
        device.bind_image_memory(image, mem, 0).ok()?;
        let size = (w * h * 4) as u64;
        let buf = device.create_buffer(&vk::BufferCreateInfo::default().size(size).usage(vk::BufferUsageFlags::TRANSFER_DST), None).ok()?;
        let breq = device.get_buffer_memory_requirements(buf);
        let bmem = device
            .allocate_memory(
                &vk::MemoryAllocateInfo::default().allocation_size(breq.size).memory_type_index(
                    super::vk::memory_type(&props, breq.memory_type_bits, vk::MemoryPropertyFlags::HOST_VISIBLE | vk::MemoryPropertyFlags::HOST_COHERENT).ok()?,
                ),
                None,
            )
            .ok()?;
        device.bind_buffer_memory(buf, bmem, 0).ok()?;
        let mut r = super::vk::OverlayRenderer::new(&instance, pd, &device, format, vk::ImageLayout::TRANSFER_SRC_OPTIMAL).expect("overlay renderer");
        r.set_targets(&[image], format, vk::Extent2D { width: w, height: h }).expect("targets");
        let pool = device.create_command_pool(&vk::CommandPoolCreateInfo::default().queue_family_index(family), None).ok()?;
        let cmd = device.allocate_command_buffers(&vk::CommandBufferAllocateInfo::default().command_pool(pool).command_buffer_count(1)).ok()?[0];
        device.begin_command_buffer(cmd, &vk::CommandBufferBeginInfo::default()).ok()?;
        let range = vk::ImageSubresourceRange::default().aspect_mask(vk::ImageAspectFlags::COLOR).level_count(1).layer_count(1);
        let b = vk::ImageMemoryBarrier::default()
            .image(image)
            .old_layout(vk::ImageLayout::UNDEFINED)
            .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
            .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE)
            .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
            .subresource_range(range);
        device.cmd_pipeline_barrier(cmd, vk::PipelineStageFlags::TOP_OF_PIPE, vk::PipelineStageFlags::TRANSFER, vk::DependencyFlags::empty(), &[], &[], &[b]);
        let c = |s: u32| ((bg >> s) & 0xFF) as f32 / 255.0;
        device.cmd_clear_color_image(cmd, image, vk::ImageLayout::TRANSFER_DST_OPTIMAL, &vk::ClearColorValue { float32: [c(16), c(8), c(0), 1.0] }, &[range]);
        r.record_list(cmd, 0, list, atlas).expect("record");
        device.cmd_copy_image_to_buffer(
            cmd,
            image,
            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
            buf,
            &[vk::BufferImageCopy::default()
                .image_subresource(vk::ImageSubresourceLayers::default().aspect_mask(vk::ImageAspectFlags::COLOR).layer_count(1))
                .image_extent(vk::Extent3D { width: w, height: h, depth: 1 })],
        );
        device.end_command_buffer(cmd).ok()?;
        let cmds = [cmd];
        device.queue_submit(queue, &[vk::SubmitInfo::default().command_buffers(&cmds)], vk::Fence::null()).ok()?;
        device.queue_wait_idle(queue).ok()?;
        let ptr = device.map_memory(bmem, 0, size, vk::MemoryMapFlags::empty()).ok()? as *const u32;
        // B8G8R8A8 bytes are 0xAARRGGBB little-endian words.
        let out = std::slice::from_raw_parts(ptr, (w * h) as usize).to_vec();
        device.unmap_memory(bmem);
        r.destroy();
        device.destroy_command_pool(pool, None);
        device.destroy_buffer(buf, None);
        device.free_memory(bmem, None);
        device.destroy_image(image, None);
        device.free_memory(mem, None);
        device.destroy_device(None);
        instance.destroy_instance(None);
        Some(out)
    }
}

/// Back+Start held for COMBO_HOLD toggles the panel exactly once per hold,
/// however long it's held and in whichever order the two go down; a short
/// hold or one button alone does nothing.
#[test]
fn back_start_toggles_once() {
    let _g = panel_test_lock();
    let mut o = Overlay::default();
    o.forced = Forced::default();
    let t0 = Instant::now();
    let at = |ms: u64| t0 + std::time::Duration::from_millis(ms);
    let both = buttons::BACK | buttons::START;
    // Poll every 4 ms like the input thread; returns the toggles seen.
    let mut hold = |o: &mut Overlay, from: u64, to: u64, b: u16| {
        let mut toggles = 0;
        let mut t = from;
        while t < to {
            let was = o.panel_open;
            pad_at(o, b, at(t));
            toggles += (o.panel_open != was) as u32;
            t += 4;
        }
        toggles
    };
    // START first (the game sees it), then BACK: opens 500 ms after both.
    assert_eq!(hold(&mut o, 0, 100, buttons::START), 0);
    assert_eq!(hold(&mut o, 100, 596, both), 0, "not before 500 ms");
    assert_eq!(hold(&mut o, 596, 3000, both), 1, "opens once, stays open while held");
    assert!(o.panel_open);
    // Releasing one button, then the other: no toggle, the panel stays.
    assert_eq!(hold(&mut o, 3000, 3100, buttons::BACK), 0);
    assert_eq!(hold(&mut o, 3100, 3200, 0), 0);
    assert!(o.panel_open);
    // A short hold does nothing; a full one closes it.
    assert_eq!(hold(&mut o, 3200, 3600, both), 0);
    assert_eq!(hold(&mut o, 3600, 3700, 0), 0);
    assert_eq!(hold(&mut o, 3700, 4400, both), 1);
    assert!(!o.panel_open);
    assert_eq!(hold(&mut o, 4400, 4500, 0), 0);
    // BACK alone, START alone: nothing.
    assert_eq!(hold(&mut o, 4500, 6000, buttons::BACK), 0);
    assert_eq!(hold(&mut o, 6000, 7500, buttons::START), 0);
    assert!(!o.panel_open);
    o.set_open(false);
}

/// A held F1's auto-repeat doesn't close the panel it just opened.
#[test]
fn f1_repeat_toggles_once() {
    let _g = panel_test_lock();
    let opened = key(Key::F1, false);
    assert!(opened && is_open());
    for _ in 0..10 {
        assert!(key(Key::F1, true), "repeats are swallowed");
    }
    assert!(is_open(), "auto-repeat closed the panel");
    assert!(key(Key::Escape, true) && is_open(), "a repeated Escape doesn't close it either");
    assert!(key(Key::F1, false));
    assert!(!is_open());
}

/// The aspect ratio is saved as "16:9"/"21:9"; files from before it load as 16:9.
#[test]
fn aspect_setting_file() {
    use super::settings::{Aspect, Settings};
    let s = Settings { aspect: Aspect::Wide, ..Settings::default() };
    let text = toml::to_string(&s).unwrap();
    assert!(text.contains("aspect = \"21:9\""), "{text}");
    assert_eq!(toml::from_str::<Settings>(&text).unwrap().aspect, Aspect::Wide);
    let old = text.lines().filter(|l| !l.starts_with("aspect")).collect::<Vec<_>>().join("\n");
    assert_eq!(toml::from_str::<Settings>(&old).unwrap().aspect, Aspect::Standard);
}
