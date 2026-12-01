# Roadmap

Plan: `docs/plans/abi.md` (contract), the approved plan's milestones:

- [x] Step 0: workspace, shell.nix, abi (frozen), xex crate, itc-dump, guest-stub
- [x] Stream A (recompiler): M1 decoder → M3 compile-time spike → M2 analyse → M4 full recomp (0 untranslated) → M5 semantic tests (see notes.md "Recompiler")
- [x] Stream B (runtime): R1 memory/heaps/loader → R2 guest thread → R3 sync → R4 VFS → R5 PM4 + swapchain (47 tests; `docs/plans/runtime.md`)
- [x] Integration: I1 CRT init/main → I2 Vd* + PM4 → I3 first XE_SWAP (30 fps) → I4 frames presented through SDL3+ash (black: clears are draws)
- [x] Draw path: xenos (microcode → WGSL → naga → SPIR-V, 78/78 corpus) + Vulkan renderer (host-imported guest
      memory, EDRAM RTs as images, compute resolves, texture cache). Ubisoft movie, Genki logo, title screen,
      loading tips and the attract race render (`docs/plans/gpu.md`, `docs/plans/gpu-renderer.md`)
- [ ] Renderer performance in 3D: ~230 submit+wait per frame for D3D fences → GPU-written fences, no CPU waits (race 4.5 fps → 30)
- [ ] Renderer gaps: texture mips/3D/cube, formats (10_11_11, DXT3A, CTX1, 4:2:2), MSAA, EDRAM aliasing, sRGB/gamma, depth resolves, polygon offset
- [x] Input (SDL3 gamepads with hot-plug and rumble, keyboard, --autopress/--record/--replay), audio (XAudio render driver, SDL3 output, XMA hardware + crates/xma decoder): menus, music, sounds
- [ ] Saves: device selector + content enumeration/open work; an in-game save/load round trip is not verified yet (see notes "Saves")
