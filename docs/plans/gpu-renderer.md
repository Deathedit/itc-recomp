# The renderer: `crates/runtime/src/gpu/`

The draw path's host half (contract: `gpu.md`, shader API: `crates/xenos/src/lib.rs`). The command
processor (`cp.rs`) captures shaders and decodes draws, then hands every draw and resolve to a
`Backend`, the Vulkan renderer (`vk/`). Without a renderer (tests, `ITC_NO_RENDERER`, no Vulkan)
draws are counted and skipped and resolves fill their destination with the last clear, as before.

## Modules
| file | what |
|---|---|
| `regs.rs` | register numbers (Xenia `register_table.inc`, checked against the game's writes) and decoders: surface/colour/depth info, scissor, window offset, VTE, SC mode, depth/blend/colour control, copy control/dest, shader options, vertex fetch, `ndc_transform` |
| `draw.rs` | DRAW_INDX(_2) packets, index reading (DMA with endian / auto / immediate), reset index, primitive expansion |
| `shader.rs` | IM_LOAD / IM_LOAD_IMMEDIATE capture by FNV-1a hash, `ITC_DUMP_SHADERS`, the translation cache (hash, stage, `xenos::Options`) |
| `texture.rs` | texture fetch constants, Xenos formats → host formats, CPU untile + convert, content hash |
| `resolve.rs` | resolve rectangle (vertex fetch 0's three corners + window offset), destination packing, tiling, endian, the CPU resolve |
| `vk/device.rs` | the renderer's own instance/device (no surface), guest physical memory import, images, host buffers |
| `vk/mod.rs` | the `Backend`: render targets, pipelines, passes, uniforms, textures, samplers, resolves, submits |
| `vk/spirv.rs` | hand-assembled SPIR-V geometry shader for rectangle lists |
| `vk/host_shaders.rs` | WGSL → SPIR-V (naga): the resolve compute shader and the `ITC_TEST_SHADERS` shaders |

## Design
- **Threads.** The renderer lives on the CP thread and owns its own Vulkan device; the window keeps its
  device and swapchain, so the window thread never waits on rendering. XE_SWAP still untiles the front
  buffer from guest memory on the CPU (resolves have written it), so `ITC_DUMP_FRAMES` is unchanged.
  The two devices are created under one lock (`gpu::VULKAN_INIT`): concurrent creation crashed.
- **Batches.** One command buffer records until `flush` (submit + wait). The CP flushes before every
  fence the CPU can see (scratch write-back, EVENT_WRITE_SHD, MEM_WRITE, REG_TO_MEM, COND_WRITE,
  INTERRUPT), before writing RPTR and at XE_SWAP. After a flush the GPU is idle, so the upload ring
  (64 MiB: uniforms, indices, texture staging) and the descriptor pools restart.
- **Guest memory.** Imported with VK_EXT_external_memory_host as one 512 MiB storage buffer (set 0
  binding 0). Fallback (`ITC_NO_HOST_IMPORT`, or a driver that refuses): a host-visible mirror filled per
  draw with the vertex fetch ranges in `ShaderInfo`.
- **Render targets** are images keyed by (EDRAM base, pitch, format, MSAA), drawn at 1x in pixel
  coordinates, height from the EDRAM space left after the base (≤ 4096). Everything stays in
  `GENERAL` layout; a coarse all-commands barrier separates passes, copies and dispatches.
  Formats: 8_8_8_8(+gamma, stored linear) → RGBA8, 2_10_10_10 → A2B10G10R10, 2_10_10_10_FLOAT and
  16_16_16_16_FLOAT → RGBA16F, 16_16(_16_16) → SNORM16, 16_16_FLOAT, 32_FLOAT, 32_32_FLOAT; depth
  D24S8 → D24S8 (or D32S8), D24FS8 → D32_SFLOAT_S8.
- **Draws.** Colour target i is bound when RB_COLOR_MASK enables it and the PS writes oC i; depth when
  z or stencil is enabled. Draws that bind nothing (the game's ~48 masked point draws per frame) are
  counted as no-ops. Pipelines are keyed by shader ids + topology + target formats + write masks +
  RB_BLENDCONTROL; viewport, scissor, blend constants, cull, front face, depth test/write/func and
  stencil are dynamic. The Vulkan viewport covers the whole target; `ndc_scale/ndc_offset` map the
  Xenos viewport (VTE enables), window offset and the D3D9 half pixel (PA_SU_VTX_CNTL pix_center 0) to
  NDC, without a y flip (Xenos screen y and Vulkan framebuffer y both point down).
- **Primitives.** Indices are converted on the CPU to u32 (offset, reset → 0xFFFFFFFF): fans, polygons,
  quad lists/strips and line loops become lists; strips use primitive restart; rectangle lists draw as
  triangle lists through `spirv::rect_list_geometry_shader` (corner opposite the longest screen edge,
  fourth vertex = a + b − corner for position and all 16 interpolators).
- **Textures** (2D, base level): keyed by base/format/size/pitch/tiling/endian, rehashed once per frame
  or after a resolve wrote their range (a pending resolve forces a submit first), untiled and converted
  on the CPU, uploaded through the ring. The fetch constant swizzle is the image view's component
  mapping. Samplers from clamp/filter/aniso/border. Set 1 holds 96 combined image samplers with dummy
  images in unused slots.
- **Resolves.** Rectangle from vertex fetch 0 (three screen-space corners, half pixel undone, top-left
  rule), source = destination + window offset. With the import, a compute shader packs 32/64 bpp
  formats, tiles, swaps and writes guest memory directly; otherwise (8/16 bpp, mirror) the region is
  copied to a readback buffer and converted on the CPU after the submit. Clears after the copy:
  RB_COLOR_CLEAR in the target's format (component i in bits 8i for 32 bpp), RB_DEPTH_CLEAR (24-bit
  unorm or 20e4 float, stencil in the low byte). The resolved-ranges map invalidates textures.

## Environment
- `ITC_DUMP_SHADERS=dir`: `vs_/ps_<hash>.bin` (host-order u32 microcode) and the translated `.wgsl`.
- `ITC_LOG_DRAWS=N`: the register state of the first N draws/resolves.
- `ITC_TEST_SHADERS=1`: built-in shaders instead of translation (clears from vertex data; other draws
  as a quad sampling texture slot 0); `ITC_TEST_COLOR=r,g,b,a` paints rectangle lists.
- `ITC_VK_VALIDATION=1`: Khronos validation layer. `ITC_NO_RENDERER`, `ITC_NO_HOST_IMPORT`,
  `ITC_CPU_RESOLVE`: fallbacks.

## Left
- Texture mips (base level only), 3D/stacked and cube textures (dummy bound, logged), 1D as 2D,
  k_10_11_11 / 11_11_10 / DXT3A / CTX1 / 4:2:2 formats, signed formats (`FLAG_TEXTURE_SIGNS` unused).
- MSAA (rendered 1x), EDRAM aliasing between render targets with different keys, gamma RT as sRGB,
  16_16 RT range (±32 on Xenos), 7e3 clamps.
- Depth resolves (logged and skipped), resolve sample select, 8/16 bpp resolves on the GPU.
- Polygon offset, point sprites, alpha-to-mask, primitive restart in lists, user clip planes, flat
  interpolation, memexport.
- Performance: a submit + wait at every fence and RPTR update (~7 per frame at the title, ~230 in the
  attract race, which drops it to ~4.5 frames/s). Next step: GPU-written fences (vkCmdUpdateBuffer
  into the imported memory) and non-blocking submits with per-submission ring/pool reuse; one set 1
  write of 96 descriptors per distinct texture binding; pipeline creation on the CP thread with no
  `VkPipelineCache`.
