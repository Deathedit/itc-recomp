# Roadmap

Plan: `docs/plans/abi.md` (contract), the approved plan's milestones:

- [x] Step 0: workspace, shell.nix, abi (frozen), xex crate, itc-dump, guest-stub
- [x] Stream A (recompiler): M1 decoder → M3 compile-time spike → M2 analyse → M4 full recomp (0 untranslated) → M5 semantic tests (see notes.md "Recompiler")
- [x] Stream B (runtime): R1 memory/heaps/loader → R2 guest thread → R3 sync → R4 VFS → R5 PM4 + swapchain (47 tests; `docs/plans/runtime.md`)
- [x] Integration: I1 CRT init/main → I2 Vd* + PM4 → I3 first XE_SWAP (30 fps) → I4 frames presented through SDL3+ash (black: clears are draws)
- [x] Draw path: xenos (microcode → WGSL → naga → SPIR-V, 78/78 corpus) + Vulkan renderer (host-imported guest
      memory, EDRAM RTs as images, compute resolves, texture cache). Ubisoft movie, Genki logo, title screen,
      loading tips and the attract race render (`docs/plans/gpu.md`, `docs/plans/gpu-renderer.md`)
- [x] Renderer performance in 3D: GPU-written fences, non-blocking timeline submits, device-local resolve shadow, GPU untile (race 4.5 → 30 fps, 0 CPU waits per frame; `docs/plans/gpu-renderer.md`)
- [ ] Renderer gaps: done: texture mips/3D/cube, formats (10_11_11, DXT3A/5A, CTX1, 4:2:2, signed), depth resolves, polygon offset, gamma RT (sRGB), _AS_ format aliasing, real MSAA (2X/4X sample images, sample-selecting resolves; `ITC_MSAA=0` for 1x), 7e3/16-bit fixed range clamps and RT exp bias, gamma/biased textures (shader), all resolve formats on the GPU (8/16 bpp too), point sprites (unused by the game); left: see `docs/plans/gpu-renderer.md` "Left"
- [x] Input (SDL3 gamepads with hot-plug and rumble, keyboard, --autopress/--record/--replay), audio (XAudio render driver, SDL3 output, XMA hardware + crates/xma decoder): menus, music, sounds
- [x] Saves: Garage > System > Save Game Data writes `content/00000001/SystemData.bin/TXR_DATA_1` (0x1F978 bytes); the next boot loads it ("Loaded game data successfully."); scripts `save_after_first_race.txt` / `continue_after_load.txt` (see notes "Saves")
- [x] Race post-processing: the reddish washed-out haze was 16-bit fixed resolves packed snorm and sampled unorm (fixed; see notes "Renderer round 3")
- [x] Overlay: F1 / Back+Start panel (Settings persisted to `<user>/settings.toml`, Achievements: 27 / 1000 G from the XDBF, unlocks via XUserWriteAchievements per profile), stats (fps graph, CPU, GPU timestamps, RAM, VRAM budget, renderer counters), achievement toasts; Vulkan quads over the swapchain, CPU raster in frame dumps (`docs/plans/overlay.md`, notes "Overlay")
- [x] Settings › MSAA live (Off 1x / Game 2X/4X: targets recreated at a frame boundary, the next frame draws them anew; notes "MSAA setting")
- [x] Settings › Shadows and Reflections, Low / Medium / High (their render targets at 1x, at most 2x, or the resolution; live; notes "Shadows and Reflections settings")
- [x] Frame rate investigated: fixed step per frame, paced by D3D interval 2 and a two-vblank wait (notes "Frame rate", 2026-12-02)
- [x] Frame limit 30 / 60 / 120 / 240: per-frame quantities scaled by the measured step, a host limiter in place of the vblank wait; 60 experimental, 120/240 physics checked in the attract race (`docs/framerate.md`, notes "Frame limiter")
- [x] Resolution scale 1x-4x (notes "Resolution scale", "GPU time at 2x and 3x") and 21:9 gameplay with the HUD, menus and the cockpit mirror kept 16:9 (notes "21:9 gameplay")
- [x] Performance: D3D mirror (`docs/plans/d3d-mirror.md`), renderer rounds 1-3, scaled textures by compute, present through a shared image, CPU fixes (XAudio yield, vector shuffles, DFA jump threading, registers in locals for leaf functions; notes "CPU: ...")
- [x] One native route from Direct3D to the renderer: records, no PM4 and no EDRAM emulation (`docs/plans/d3d-mirror.md` "Draws without PM4")
- [x] Shader and pipeline caches in `user/cache` (no first-use stalls from the second run on); left: pipeline libraries and a shader pack for first runs (`docs/plans/pipeline-libraries.md`)
- [ ] Later: DLSS / FSR on the game's motion-vector buffer (notes "The game's motion vectors")
