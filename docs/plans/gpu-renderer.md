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
| `cache.rs` | `user/cache`: append-only record files, `shaders.bin` (translations by hash, stage, options; keyed by `xenos::VERSION`) |
| `vk/prebuild.rs` | `pipelines.bin` (pipeline keys seen), `vk_pipeline.cache`, the startup worker rebuilding recorded pipelines |
| `texture.rs` | texture fetch constants, Xenos formats → host formats, the memory layout (mips, packed mip tails, cube faces, stacked and tiled 3D), CPU untile + convert, content hash |
| `resolve.rs` | resolve rectangle (vertex fetch 0's three corners + window offset), destination packing, tiling, endian, the CPU resolve |
| `vk/device.rs` | the renderer's own instance/device (no surface), guest physical memory import, images, host buffers |
| `vk/mod.rs` | the `Backend`: render targets, pipelines, passes, uniforms, textures, samplers, resolves, submits |
| `vk/edram.rs` | EDRAM overlaps between render target images: tile ranges, write order, tile-by-tile copies, and transfers across formats/sample counts through an EDRAM-layout buffer |
| `vk/debug.rs` | `ITC_DUMP_RESOLVES`: one frame's draws/resolves traced, resolve sources dumped as PFM/PPM |
| `vk/spirv.rs` | hand-assembled SPIR-V geometry shader for rectangle lists |
| `vk/host_shaders.rs` | WGSL → SPIR-V (naga): the colour and depth resolve compute shaders (1x and multisampled), the EDRAM store/load transfer shaders, the texture untile shader and the `ITC_TEST_SHADERS` shaders |

## Design
- **Threads.** The renderer lives on the CP thread and owns its own Vulkan device; the window keeps its
  device and swapchain, so the window thread never waits on rendering. XE_SWAP still untiles the front
  buffer from guest memory on the CPU (resolves have written it), so `ITC_DUMP_FRAMES` is unchanged.
  The two devices are created under one lock (`gpu::VULKAN_INIT`): concurrent creation crashed.
- **Batches and fences.** Command buffers are submitted without waiting and signal a timeline
  semaphore; each batch remembers its value, its descriptor pools and where it left the upload ring
  (256 MiB, circular), and both are reclaimed once the timeline passes it. D3D fences the CPU can see
  (EVENT_WRITE_SHD, the scratch write-back, MEM_WRITE, REG_TO_MEM, COND_WRITE's write, the RPTR
  write-back) are recorded as `vkCmdUpdateBuffer` into the imported guest memory after a barrier, so they
  land in order with the rendering (`Backend::write_memory`; `Cp::fence_store`). The CP kicks (submits
  without waiting) after each ring chunk and when a WAIT_REG_MEM first fails. The CPU waits only where it
  needs GPU results: a texture whose range a pending resolve writes (and that the GPU path cannot take),
  CPU readback resolves, INTERRUPT, COND_WRITE polling memory and XE_SWAP. Without the import (mirror
  fallback) fences fall back to flush + CPU store.
- **Shadow.** Compute writes straight into host memory crossed PCIe at ~170 ms per frame, so resolves
  write a device-local copy of guest memory (512 MiB) and then copy the destination span (whole tile
  rows; partially covered rows are copied in first) to guest memory with one `vkCmdCopyBuffer`. Textures
  that this frame's resolves wrote are untiled from the shadow by a compute shader into a scratch buffer
  and copied to the image, without a CPU wait or hash.
- **Guest memory.** Imported with VK_EXT_external_memory_host as one 512 MiB storage buffer (set 0
  binding 0). Fallback (`ITC_NO_HOST_IMPORT`, or a driver that refuses): a host-visible mirror filled per
  draw with the vertex fetch ranges in `ShaderInfo`.
- **Render targets** are images keyed by (EDRAM base, pitch, storage format, MSAA), in pixel
  coordinates with the guest's sample count (see MSAA), height from the EDRAM space left after the base (≤ 4096). Everything stays in
  `GENERAL` layout; a coarse all-commands barrier separates passes, copies and dispatches.
  Formats: 8_8_8_8 → RGBA8, 2_10_10_10 → A2B10G10R10, 2_10_10_10_FLOAT and
  16_16_16_16_FLOAT → RGBA16F, 16_16(_16_16) → R32G32(B32A32) float (the ±32 fixed range fits; the PS
  clamps), 16_16_FLOAT, 32_FLOAT, 32_32_FLOAT; depth D24S8 → D24S8 (or D32S8), D24FS8 → D32_SFLOAT_S8.
  **PS output transform** (`SystemConstants::color_exp_scale/color_clamp`): oC i × 2^RB_COLOR_INFO exp bias,
  clamped to the EDRAM format's range (7e3 rgb [0, 31.875] and alpha [0, 1], 16-bit fixed ±32) before
  blending (EDRAM clamps after blending; a difference only when additive blends pass 31.875).
  **Aliasing:** the storage format folds 8_8_8_8_GAMMA, 2_10_10_10_AS_10_10_10_10 and
  2_10_10_10_FLOAT_AS_16_16_16_16 into their base format (as in EDRAM and Xenia), so a target drawn as
  7e3 and resolved "as 16_16_16_16" (the race's last passes) is one image.
  **Overlaps** (`edram.rs`): each target remembers the order of its last write and the rows written. When a
  pass (on a pass change) or a resolve uses a target whose EDRAM tiles a later-written target covers, the
  newer tiles are copied in with `vkCmdCopyImage` (80x16-sample tiles, 40x16 at 64 bpp, merged into
  rectangles where both sides continue: one region per copy at equal pitch; per-tile regions cost ~1 ms a
  frame in driver blits), for the same storage format and MSAA at any base and pitch. The renderer's
  summary line counts copies, conversions, unconverted overlaps, checks and their CPU time (~0.4 ms a
  race frame) and the most frequent overlap pairs. **Transfers** (different storage format, sample count,
  or depth vs colour): a compute pass stores the newer target's samples in the overlapping tiles as raw
  EDRAM words into a 10 MiB EDRAM-layout buffer (per sample: 2X stacks a pixel's samples vertically, 4X
  2x2; 64 bpp tiles 40 pixels wide; depth tiles' 40-sample halves swapped, as Xenia), then a per-sample
  fragment pass (`sampleRateShading`, `@builtin(sample_index)`) over the older target's overlapping rows
  decodes its own samples from those words (8888, 2_10_10_10, 7e3, 16-bit fixed and float, 32-bit float,
  24-bit unorm or 20e4 depth + stencil). Depth destinations write `frag_depth` with stencil 0, then one
  draw per stencil bit through the stencil write mask (no `VK_EXT_shader_stencil_export` on NVIDIA). The
  bits are exact (24-bit unorm conversions are exact both ways: `d × 16777215 + 0.5` is off by one for a
  quarter of the values; the depth resolve uses the same code). The race hits ~1600 a race frame (~10
  pairs, e.g. 7e3 2X ↔ 8888 1x, D24FS8 4X over 7e3 2X, 16_16 over 8888, 8888 4X over 7e3 4X); they cost
  no frame rate. `ITC_NO_EDRAM_TRANSFER=1` skips them (counted as unconverted). `ITC_NO_EDRAM_SYNC=1` turns
  all overlap handling off.
  **Gamma:** 8_8_8_8_GAMMA draws through an `R8G8B8A8_SRGB` view of the RGBA8 image (`MUTABLE_FORMAT`),
  so blending happens in linear and the image holds gamma-encoded bits like EDRAM. That is the sRGB
  curve, not the Xenos piecewise-linear gamma ramp (close; an approximation). Neither title nor race
  uses a gamma target.
  **MSAA** is real: 2X and 4X targets are 2- and 4-sample images in pixels (the pipeline's rasterization
  samples follow the pass), so edges are antialiased like on the console. Guest sample order: 2X sample 0
  is the upper one (host sample 1 with the standard 2-sample positions), 4X is identity. Resolves read the
  samples copy_sample_select picks (0–3 one sample, 4 = 0+1, 5 = 2+3, 6 = all; on 2X, 4–6 = both and 0–3
  = sample `s & 1`) in a multisampled variant of the compute resolve: colour averages them, depth and
  stencil take the lowest selected sample. Clears go through `vkCmdClearAttachments` on the cleared
  rectangle (all samples). Predicated tiling works unchanged: each band's draws hit the same sample image
  within its scissor. Requirements: the compute resolve, sample-rate shading and 2/4-sample support for
  every RT format; otherwise (or `ITC_MSAA=0`) MSAA targets are 1x images and every sample equals the
  pixel. A multisampled source on the CPU readback path is skipped (logged once). The race renders its
  scene 2X (7e3, 1040 wide) and its 4X 1280x512 bands; frame rate is unchanged (30).
- **Draws.** Colour target i is bound when RB_COLOR_MASK enables it and the PS writes oC i; depth when
  z or stencil is enabled. Draws that bind nothing (the game's ~48 masked point draws per frame) are
  counted as no-ops. Pipelines are keyed by shader ids + topology + target formats + write masks +
  RB_BLENDCONTROL; viewport, scissor, blend constants, cull, front face, depth test/write/func and
  stencil and depth bias are dynamic. The Vulkan viewport covers the whole target; `ndc_scale/ndc_offset` map the
  Xenos viewport (VTE enables), window offset and the D3D9 half pixel (PA_SU_VTX_CNTL pix_center 0) to
  NDC, without a y flip (Xenos screen y and Vulkan framebuffer y both point down).
- **Primitives.** Indices are converted on the CPU to u32 (offset, reset → 0xFFFFFFFF): fans, polygons,
  quad lists/strips and line loops become lists; strips use primitive restart; rectangle lists draw as
  triangle lists through `spirv::rect_list_geometry_shader` (corner opposite the longest screen edge,
  fourth vertex = a + b − corner for position and all 16 interpolators). **Point lists** draw as sprites
  without a geometry shader: each index i becomes two triangles over `i << 2 | corner`
  (`draw::point_sprite_indices`); the VS variant (`xenos::Options::vs_point_sprite`) runs on i, offsets the
  clip position to the corner of a screen-aligned square of PA_SU_POINT_SIZE (width/height, radius in 12.4
  → pixels), or of the VS oPts.x diameter clamped to PA_SU_POINT_MINMAX, and exports the corner (0/1 per
  axis, top-left 0) at location 17; the PS variant (`ps_point_coord`) puts it in param_gen's z/w (Xenia's
  convention; 0 for other primitives). No culling and no polygon offset on sprites. The game draws point
  lists only masked (~48 a frame, no target bound: no-ops), so no visible sprites.
- **Polygon offset.** PA_SU_POLY_OFFSET_FRONT/BACK_SCALE/OFFSET with the SC mode enables, as Vulkan
  depth bias: constant = offset × 2^24 (Xenos offsets are in depth units; with a D32 float host target
  the scale is within 2x of the guest's), slope = scale / 16. Vulkan has one bias for both faces: the
  front's when enabled and not culled, else the back's. The race uses it (scale −128, offset −0.0001).
- **Textures**: keyed by base/mip address/format/size/pitch/tiling/endian/dimension/sign, with every
  level (`texture::layout`: power-of-two mip sizes, packed mip tails, 4 KiB slices) and 2D, stacked,
  cube (6 layers, `CUBE_COMPATIBLE`) and tiled 3D images. Checked once per frame or after a resolve
  wrote their range: `watch.rs` write-protects a texture's pages after it's read, and a guest store
  faults once and marks the page; a texture with no page written since is skipped without hashing
  (GPU writes, i.e. resolves and memory-write fences, mark pages without a fault). A texture the CPU
  rewrites at 3 checks in a row goes back to hashing for 300 frames. Resolved this frame → untiled on the GPU from the shadow (32/64/128-bit blocks and
  24-bit depth → R32F); otherwise untiled and converted on the CPU and uploaded through the ring.
  Formats: 8, 8_8, 8_8_8_8, 5_6_5, 1_5_5_5, 6_5_5, 4_4_4_4, 2_10_10_10, 10_11_11, 11_11_10 (and the
  _AS_16 variants), 16(_16(_16_16)) (+float), 32 floats, DXT1/2_3/4_5 → BC1-3, DXN → BC5, DXT3A
  (→ R8), DXT5A → BC4, CTX1 (→ RG8), 4:2:2 (both orders → RGBA8), 24_8 and 24_8_FLOAT → R32F. Sign
  mode 1 (on X) picks the SNORM host format; modes 2 (biased) and 3 (gamma) on any component go to the
  shader (`FLAG_TEXTURE_SIGNS` when a bound texture uses them: 2x − 1, the Xenos piecewise-linear degamma,
  after filtering). The fetch constant swizzle is the image view's component mapping. Samplers: clamp, min/mag/mip
  filter, aniso, border, LOD bias and min/max mip. Set 1 holds 32 combined image samplers, one per
  fetch slot whatever the dimension (the SPIR-V pass moves 3D and cube textures to their slot),
  with dummy images (2D, 3D, cube) for textures that can't be loaded. With VK_KHR_push_descriptor
  draws push their textures (when they differ from the previous draw's) instead of binding sets.
  Two dimensions on one slot in a draw (a fetch constant has one) get the first one's view.
- **Resolves.** Rectangle from vertex fetch 0 (three screen-space corners, half pixel undone, top-left
  rule), moved by the window offset; the result is both the source rectangle in the render target and the
  destination rectangle relative to RB_COPY_DEST_BASE (with predicated tiling D3D moves the base to each
  band's first row). With the import, a compute shader packs every destination
  format (8/16 bpp: one invocation per word, the bits outside the rectangle kept; 32/64 bpp: one per texel),
  tiles, swaps and writes the shadow (then guest memory, see above). 16-bit fixed destinations (k_16_16,
  k_16_16_16_16) are **unorm**: the race resolves its 7e3 scene there with exp bias −3 and samples it
  unsigned × 8. 8/16 bpp tiled surfaces interleave 32-row tile rows unless the pitch is a multiple of
  128/64 texels, so their shadow span is the whole surface. Depth resolves read
  depth-only and stencil-only views and write the 32-bit EDRAM word (24-bit unorm or 20e4 << 8 |
  stencil) to a 32 bpp destination; the race resolves two 1024x1024 k_24_8_FLOAT shadow maps.
  Otherwise (mirror, or a linear 8/16 bpp pitch that doesn't start rows on a word) the region is
  copied to a readback buffer and converted on the CPU after the submit. Clears after the copy:
  RB_COLOR_CLEAR in the target's format (component i in bits 8i for 32 bpp; 7e3 as its 10:10:10:2 word,
  16-bit fixed ±32), RB_DEPTH_CLEAR (24-bit unorm or 20e4 float, stencil in the low byte). The
  resolved-ranges map invalidates textures.
- **Resolution scale** (overlay "Resolution" 1x-4x, `ITC_RES_SCALE`; needs the D3D mirror, else 1x).
  Render targets are `scale` times their size (`RenderTarget::scale`; `width`/`height` stay in game
  pixels). The NDC transform is computed at 1x; the Vulkan viewport, scissor, clear rectangles and
  depth-bias slope are multiplied by the scale. A resolve still writes 1x texels to the shadow, so
  guest memory, lazy resolves, the CPU readback path and every fallback see what they would at 1x:
  the pixel at each texel's centre when a scaled surface gets the resolve too (32-128 bpp), else
  the average of the scale x scale block (`ITC_RESOLVE_AVERAGE=1`: always averaged); depth takes
  the block's first pixel. It also writes
  the destination at the scale into a **scaled surface** (`vk/scaled.rs`: a device-local buffer laid
  out at scale x pitch and rows, by destination base; 32/64/128 bpp only), valid while the CPU hasn't
  written the range since (`watch`). A 2D single-level texture that matches a current surface (base,
  pitch, tiling, endian, bytes per texel) is untiled from it at the scaled size (`TexKey::scale`,
  reloaded when the surface's version changes) and its fetch slot is set in
  `SystemConstants::scaled_textures`: the translator divides `textureDimensions` by `res_scale` for
  it, so unnormalised coordinates, texel offsets and getWeights count game texels; vPos is divided by
  `res_scale`. The swap untiles the front buffer from its scaled surface when there is one, so the
  window (and `ITC_DUMP_FRAMES`) get the frame at the scaled size. A change applies at the next frame
  boundary: the GPU is waited for and every target, scaled surface and scaled texture is dropped (the
  game redraws them; no glitched frame seen). Surfaces another base overlaps are dropped; unused ones
  are freed after 600 frames.
- **21:9 gameplay** (overlay "Aspect ratio" 16:9 / 21:9, `ITC_ASPECT=16:9|21:9|<ratio>`; needs the
  mirror). Only gameplay frames (scene 826032DC == 1: races and free roam) are wide; menus, loading,
  movies and the HUD stay 16:9. The scale is per axis (`Scale { x32, y }`: x in 32nds): a wide frame
  draws every render target `a` times wider in x, a = the window's aspect over 16:9, clamped to
  42/32..43/32 (21:9 = 2.33:1 to 2.4:1; headless 42/32). The resolution scale machinery does the rest
  per axis (viewport, scissor, clears, resolves averaging fractional column blocks into the 1x shadow,
  scaled surfaces and textures, `res_scale` and vPos), so guest memory still holds a 16:9 image (the
  wide one squeezed) and the swap presents the scaled surface: 1680x720 at 1x. The frame decides at
  each swap (`wide_wanted`), so a switch lands at a scene change, behind a loading screen.
  - **Camera** (`game/widescreen.rs`, hook on `sub_825932E8`, the projection build): for the main
    camera objects 826BAC00 / 826BAE50 its aspect argument is multiplied by `a` for the call, so the
    race shows more of the world at the sides at the same vertical view. Shadow, reflection and
    other cameras keep theirs. No pop-in seen at the edges (the game culls with the same matrix).
  - **2D UI**: draws into the target resolved into the presented front buffer that sample no scaled
    texture at least half the frame wide (the scene composite) are narrowed by `1/a` about the
    frame's centre in the vertex shader (`SystemConstants::ui_squeeze`), with vPos narrowed alike
    (`ui_centre`) and the scissor's inner edges too. HUD parts drawn to textures first (the minimap,
    320 wide) are narrower than half the frame, so they count as UI. Translucent draws keep vertices
    within 4 game pixels of the frame's edges in place (`FLAG_UI_EDGES`: fades and the pause menu's
    band cover the whole frame). Opaque draws are drawn twice: first a black copy with the edge rule
    (`FLAG_UI_FILL`: the pillarbox), then narrowed.
  - **Pasted images**: the cockpit view's rear-view mirror is rendered to its own 512x128 target and
    pasted onto the 1024x576 scene as a screen-space quad (VS 2d09c3, viewport transform off), so in
    a wide scene it came out `a` times wide, past its 3D frame. Screen-space draws into other targets
    that sample a scaled image at most half the target's width (window scissor) and under half its
    height are narrowed about the target's centre too, without the edge rule or the pillarbox.
    Post-processing passes sample images of the target's size or half of it and stay wide. In the
    first race only the mirror matches (logged once: "16:9 image in a wide target").

## Environment
- `ITC_DUMP_SHADERS=dir`: `vs_/ps_<hash>.bin` (host-order u32 microcode) and the translated `.wgsl`.
- `ITC_PIPELINE_LIBRARIES=0`: whole pipelines, not linked from cached parts (`vk/library.rs`).
  `ITC_PIPELINE_OPTIMIZE=0`: no background optimised links of fast-linked pipelines.
  `ITC_SHADER_PACK=0|path`: no shader pack / another one than the user dir's `shaders.pack` (`vk/pack.rs`).
  `ITC_GENERIC_FETCH=0|keep`: no generic vertex parts for patched vertex shaders / never replace
  pipelines drawn with them (`xenos::generic`).
- `ITC_TEX_MEMO=0`: every texture use looked up in full (no per-frame memo by fetch constant).
- `ITC_PARTIAL_SET1=0`: write all 32 bindings of every texture set (dummies for the unused ones),
  not only the draw's textures (descriptorBindingPartiallyBound). Only without push descriptors.
- `ITC_PUSH_TEXTURES=0`: texture sets bound per draw (cached across batches), not push descriptors.
- `ITC_GAPS=1`: counts draws, textures and resolves that hit a known gap (the Left list), logs the
  first of each with its frame and shaders, and adds the counts to the stats line.
- `ITC_SHADER_CACHE=0`: no `user/cache` (translated shaders, recorded pipelines, Vulkan pipeline
  cache; `gpu/cache.rs`, `vk/prebuild.rs`). `=verify`: each cached translation is checked against a
  fresh one the first time it's used (logs "verified" / "differs").
- `ITC_LOG_DRAWS=[frame:]N`: the register state of the first N draws/resolves (from presented frame
  `frame` on).
- `ITC_TEST_SHADERS=1`: built-in shaders instead of translation (clears from vertex data; other draws
  as a quad sampling texture slot 0); `ITC_TEST_COLOR=r,g,b,a` paints rectangle lists.
- `ITC_VK_VALIDATION=1`: Khronos validation layer. `ITC_NO_RENDERER`, `ITC_NO_HOST_IMPORT`,
  `ITC_CPU_RESOLVE`: fallbacks. `ITC_NO_EDRAM_SYNC=1`: no overlap copies or transfers.
  `ITC_NO_EDRAM_TRANSFER=1`: same-format copies only. `ITC_MSAA=0`: MSAA targets as 1x images.
- `ITC_DUMP_RESOLVES=dir[:frame]` (default frame 1800): that frame's draws (targets, exp bias, MSAA, blend,
  textures with signs/exp adjust/swizzle, PS constants, bools and rectangle vertices of full-screen
  passes) and resolves in `itc.log`, each resolve's source as `NNN_fmtF_WxH.pfm` (floats) + `.ppm`
  (clamped). Each dump waits for the GPU.
- `ITC_TRACE_PREDICATION=frame`: every predicated PM4 packet of that frame with the bin mask/select. The
  CP's per-frame debug line counts predicated packets skipped.
- `ITC_TEXTURE_WATCH=0`: no write protection; every texture is rehashed once per frame (the old path).
- `ITC_INDEX_CACHE=0`: indices are rebuilt and uploaded every draw (no index cache).
- `ITC_STATE_SKIP=0`: every draw binds and sets all its state, even what the previous draw set.
- `ITC_RENDER_TIMERS=1`: the `[vk]` frame line's draw and texture times, with draw time split into
  sync, indices, constants, set 1 and recording (off by default, those read 0: the clock reads per
  draw cost ~5% of the CP).
- `ITC_RES_SCALE=1..4`: the resolution scale at startup (overrides the setting).
  `ITC_RES_SWITCH=frame:scale,...`: switch at those frames (tests the live change).
- `ITC_FRAMES_AHEAD=N` (default 2, 1-4): frames the game may record ahead of the GPU (D3D's own
  limit is 1; `d3d/hooks.rs` `frames_ahead`).
- `ITC_GPU_PASSES=N`: GPU time per pass and per kind of copy (timestamp queries), averaged over N
  frames, in `itc.log`: render passes by their first target (pitch, format, MSAA), resolves (by
  source target and size: the 1x copy in game pixels, the scaled one in host pixels), scaled
  surface copies, texture loads, present, clears, EDRAM copies; plus the GPU's idle time between
  batches. With `ITC_GPU_DRAWS=1` too, a timestamp per draw: the table lists the vertex/pixel shader
  pairs that cost the most.
- `ITC_GPU_FEED=N` (default 16, 0 = off): every N draws, the batch recorded so far is submitted if
  the GPU has finished everything before it, so the GPU doesn't sit idle while the CP decodes the
  rest of a long ring segment.
- `ITC_SHARED_PRESENT=0`: frames go to the window through host memory (a CPU copy and an
  upload) again, not as a shared image.
- `ITC_SCALED_STORE=0`: textures from scaled surfaces by a buffer-to-image copy again, not the
  store shader (writes through an unsigned-integer view of the texture image).
- `ITC_RESOLVE_IMAGE=0`: scaled resolves always go through the surface buffer and the store shader,
  not straight into the texture reading the surface (`scaled.rs`). `ITC_RESOLVE_IMAGE_VERIFY=a|b`:
  both, with the store's result kept (a) or the direct write's (b); frames match if they agree.
- `ITC_CP_TIMELINE=a[-b]`: every ring segment of frames a-b (the CP's wait before it and the
  GPU's backlog, dwords, draws, ms, swap) in `itc.log`.
  `ITC_CP_SLOW=ms`: type-3 packets (and XE_SWAP's parts) that take at least that long.

## Performance (attract race, RTX 5080, headless)
| | before (ff5d119) | after |
|---|---|---|
| race frames/s | 4.3–4.5 | 30.0 |
| race submits / CPU waits per frame | ~250–300 / same | 4–6 / 0 (~430–570 GPU fences) |
| race CP time in draws per frame | ~190 ms | ~11–13 ms (texture hashing ~5 ms) |
| title frames/s | 30 | 30 |
| title submits / waits per frame | 12 / 12 | 4–5 / 0 (CP draw time 7.4 → 0.4 ms) |
| mirror fallback (`ITC_NO_HOST_IMPORT`) | — | works; title 11–30, race ~5 frames/s (CPU readback resolves) |

Steps: GPU fences + non-blocking submits alone left the race at 4.4 (the waits were GPU time in
resolves writing host memory); the device-local shadow brought 20; GPU untile of resolved textures 30.

At `ITC_FRAMERATE=60` (2026-12-03, notes.md "Renderer performance"), attract race per frame:

| | before (3b4c1b3) | after (6b95eb8+) |
|---|---|---|
| race frames/s at 60 | 30 | 60.0 (p99 interval 16.9 ms) |
| CP busy | 17.3 ms | 6.4 ms |
| texture checks | 4.2 ms (281 hashed) | 0.06 ms (~285 skipped clean, ~1 hashed) |
| draw recording | ~8.4 ms | 3.8 ms |
| GPU | 11.4 ms | 7.5 ms (fences deferred to the batch end) |

Resolution scale (2026-12-12, 120 cap, frames 45-59 s; `ITC_RENDER_TIMERS=1`):

| scale | frames/s | GPU ms (mean) | CP busy ms | GPU memory |
|---|---|---|---|---|
| 1x (1280x720) | 120 | 2.2 | 2.8 | 0.9 GB |
| 2x (2560x1440) | 120 | 4.2 | 3.0 | 1.7 GB |
| 3x (3840x2160) | 86 | 9.0 | 4.0 | 2.8 GB |
| 4x (5120x2880) | 61 | 15.1 | 3.9 | 4.4 GB |

CP per-draw work (2026-12-12, notes.md "Renderer performance, round 3"), race frames at 240:

| | before (5dbd45a) | after |
|---|---|---|
| attract race 1x | 186 frames/s | 237 |
| story race 1x | 171 | 235 |
| attract race 2x | 135 | 160 (the GPU, ~4.2 ms, now limits too) |
| CP per race frame | 3.12 ms | 2.32 ms |

GPU feeding and scaled copies (2026-12-12, notes.md "GPU time at 2x and 3x"), attract race frames
7400-9300 with `ITC_FRAME_CLOCK=1`, 240 cap:

| | main (6c5baae) | after |
|---|---|---|
| 2x | 155-158 frames/s | 165 |
| 3x | 103-104 | 113-114 |
| GPU idle between batches (2x) | ~1.0 ms a frame | ~0.5 |

## Left
- **Frame dumps and the host present at 4x 21:9** (2026-12-15): the present's host path (frame
  dumps, or no shared image) untiles the frame into the 64 MiB untile scratch, and a 4x 21:9 frame
  (6720x2880, 77 MB) doesn't fit: validation reports the copy (`VUID-vkCmdCopyBuffer-size-00115`)
  and the dump's bottom rows are lost. The window's shared-image path reads the scaled surface
  directly and isn't affected.
- **Performance ideas** (2026-12-14): at the 240 limit, frame by frame inside the attract races,
  2x 21:9 holds 240 in 96-99% of frames; the misses left are CP-bound (CP busy over 4 ms,
  ~1 ms over each; notes.md "Frames that miss 240"). The 9 dumped pixel shaders with loops
  still use the `pc` dispatch loop (none costly in the races). CP
  leftovers (notes.md "CP profile after push descriptors"; race frames ~1.5 ms of CP, 240 held in
  99.8-100% of attract race frames): spread thin, nothing over ~4% of the CP left to remove. The
  driver 25% (pipeline binds and draws ~4% each, pushes 2.5%, constant binds 2%, 11% not
  attributable), draw setup 23% (no line over 2%), PM4 decoding 16%, texture lookups 7.5%, shader
  lookups on shader changes ~6%, memmove 4%. Locked instructions on the CP wait for its earlier
  writes to write-combined memory, so removing one mostly moves the wait to the next; the upload
  ring in cached memory instead is slower (notes.md).
- 21:9: elements the game anchors to 3D points (none seen in the first race) are narrowed like the
  rest of the UI; 2D drawn into other targets that isn't a screen-space image pasted at most half
  the target's size (the cockpit mirror, "Pasted images" above) would be wide (none seen). Live
  switching from the overlay mid-race uses the resolution scale's switch but hasn't been run in a
  window yet; free roam not checked.
- Gaps the game hasn't hit in the story to the first race and the attract races, at 1x and 2x 21:9
  with MSAA on (`ITC_GAPS=1` counts each and logs the first; notes.md "Left-list gaps checked"),
  to re-check on content not run yet (free roam, other tracks and modes): resolution-scale 1x
  fallbacks (mips/cubes/arrays/blocks or an offset into a scaled surface, 8/16 bpp resolves), 1D
  textures, mixed signs, texture exponent adjust (not applied), rare formats, depth resolves to
  non-32 bpp, gamma render targets (sRGB curve, not the Xenos ramp), point sprites (the game's
  point lists write nothing), flat interpolation, alpha-to-mask, user clip planes, memexport,
  occlusion queries (answered "all visible"). MSAA approximations in use (2x/4x targets are the
  default): Vulkan's standard sample positions, not the Xenos pattern; depth/stencil overlaps
  convert through the store/load passes.
