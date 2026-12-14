# Pipeline libraries and a shader pack: no first-use stalls

Status (2026-12-14): the persistent caches, pipeline libraries (step 1), the shader pack (steps
3-4), background optimised links (step 6) and generic vertex parts for patched vertex shaders (step
5) are in ("Done" sections below). Left on a first run: the ~12 shaders the game compiles from HLSL
at runtime (about 6 vertex and 6 pixel shaders; they exist only once compiled, so they're recorded,
not prebuilt).

## Done: generic vertex parts for patched vertex shaders (2026-12-14)
The game's D3D patches a vertex shader's fetches the first time it draws the shader with a vertex
declaration and pixel shader (`PatchVertexShaderToMatchVertexDeclaration` 822AE340, called from
`SetPending_Shaders` 822AED18 and `IncrementalShaderPatchAndLoad` 822AEBF0), so the patched code
appears at draw time, not at load. In the story run 30 of the 36 patched shaders drawn differ from
their shader in the pack only in vertex fetch instructions (format, signs, exponent, stride,
offset, fetch constant, prefetch count, mini, and the destination register and swizzle: the patch
reorders fetches); the other 6 aren't in the game's data (the HLSL ones).
- **`xenos::generic`**: `fetch_layout` gives a vertex shader's key (FNV over its dwords with the
  patched bits cleared in each vertex fetch: equal for every patched copy of one shader) and its
  fetches' dwords. `translate_generic_fetch` emits each vertex fetch reading those dwords from push
  constants (`var<immediate>`, 16 fetches, 256 bytes): a per-format component table and one loop
  (`gformat`, `gfetch`, `gfix`), the swizzle applied once, the destination register picked by a
  switch. A first version with every format inlined per fetch took 320 ms a part to compile (worst
  956); the table and loop take 100 ms (worst 262).
- **Pack**: the workers also build a generic pre-rasterization part for each pack vertex shader,
  with and without the rect-list geometry shader (53 shaders, 106 parts, after the pixel shaders;
  the pack is ready in ~5 s instead of 2.4, in the background).
- **Renderer**: a pipeline whose vertex shader has no part yet links its generic part instead, and
  pushes the patched fetches' dwords before each of its draws; the optimised link that replaces it
  (`Optimizer`) compiles the shader's own part. Needs 256 bytes of push constants (the range is in
  the shared pipeline layout) and the optimised links. `ITC_GENERIC_FETCH=0` off; `=keep` never
  replaces the generic pipelines (for comparing).
- **Fixed on the way**: the draw path's one-entry pipeline memo could hand out a pipeline after the
  optimised one replaced it (destroyed a frame later); it's cleared at each swap now.

| cold story run to the first race (MSAA on, pack) | pre-rasterization stalls | all slow draws |
|---|---|---|
| before | 36 draws, 663 ms, worst 38 | 116, 1,088 ms |
| generic parts | 9, 154 ms, worst 40 | 98, 633 ms |
| generic parts, rect lists too | 7, 125 ms, worst 34 | 57, 436 ms |

- The 7 left: the 6 HLSL vertex shaders and one drawn 0.9 s after start, before the pack had built
  its part. Draws slower than 4 ms for no compile ("other": texture uploads, resolves) vary from 43
  to 145 a run, so the pre-rasterization column is the one to compare.
- Checks: validation clean (29 generic pipelines drawn and swapped in 60 s of attract); with
  `=keep` against `=0` (frame clock): the car shop's 3D car drawn generic differs by 1 level in
  0.004% of pixels, other story frames to the race byte-identical (two `=0` runs are identical).
  Race frames drift by timing (the countdown and speed differ by a frame) and look the same by eye.
  Unit test: `generic_fetch_layout`.

## Done: libraries, the shader pack, optimised links (2026-12-13)
Order changed from the steps below: the per-part timing showed the driver's cost is compiling each
new shader once, not combinations, so libraries alone only trim it and the pack does the rest.
- **Libraries** (`vk/library.rs`): the four parts, each cached by what it depends on (topology; VS
  and rect list; PS and samples; formats, masks, blend, samples), fast-linked. Used when the device
  has `VK_EXT_graphics_pipeline_library` with fast linking (RTX 5080, driver 615.78: yes);
  `ITC_PIPELINE_LIBRARIES=0` creates whole pipelines from the same state helpers. Parts and links go
  through the one `VkPipelineCache`. Cold first run, attract 50 s: vertex input and output parts
  and the 81 links together under 1 ms; the 52 fragment parts 1,593 ms (worst 221) and 34
  pre-rasterization parts 531 ms (worst 37) are the driver compiling our shaders.
- **Optimised links** (`library::Optimizer`): fast-linked pipelines measured about a tenth more GPU
  time (2x 21:9 race, GPU busy 3.18-3.67 ms against 3.00-3.05), so each one is linked again with
  link-time optimisation on a thread of its own and swapped in at the end of a frame (the old one
  destroyed when the batch recording at the swap is done); parts keep their link-time information.
  The startup prebuild links optimised directly (81 recorded pipelines in 0.6 s, in the background;
  the second run's stalls stay at 9 packets, 44 ms, none of them draws). `ITC_PIPELINE_OPTIMIZE=0`
  off. 55 of the attract mode's pipelines were swapped within 45 s.
- **`itc-shaderpack`** (`crates/tools/src/bin/itc-shaderpack/`, run once after building:
  `target/release/itc-shaderpack game`): decodes the 9,221 UCL streams of `BUILD*.DAT` (NRV2B,
  `ucl.rs`, unit-tested) on every core and finds the D3DX containers in them and in
  `DATA/SHADERS`: 39,480 containers, 53 unique vertex and 170 unique pixel shaders, in 2.6 s.
  Writes `generated/shaders.pack` and moves it to the user dir's `shaders.pack`, where the game
  loads it (`target/release/itc-shaderpack game [user dir]`; `xenos::pack`, 201 KiB): microcode plus options, not SPIR-V, so
  translator changes don't make it stale. A pixel shader's interpolator count is SQ_PROGRAM_CNTL's
  VS export count, i.e. its paired vertex shader's exports (at least 1): checked on 72 recorded
  pairs, all matching. In the archives a material's vertex shader comes right before its pixel
  shader (same stream or the one before); the 55 unpaired ones (mostly loose post-processing
  shaders, drawn with a shared screen VS) get the smallest loose-VS count covering their reads.
- **Runtime** (`vk/pack.rs`): 1-4 worker threads translate the pack's pixel shaders and build their
  fragment parts at startup, single-sampled and, with MSAA on (the default; the game draws most
  targets 2x or 4x then), 2x and 4x: 513 parts in 2.3 s in the background, during the logos (171
  single-sampled in 2.5 s with MSAA off). Translations reach `TranslationCache` before the next
  draw translates and go to `user/cache/shaders.bin`. The pack's vertex shaders are skipped: the
  game patches every vertex shader's fetches at load (`PatchVertexShaderToMatchVertexDeclaration`),
  so 0 of the 37 drawn in the story run matched. `ITC_SHADER_PACK=0` off, `=path` another pack;
  without a pack the game runs as before (logged once).

| cold first run (NVIDIA cache off, fresh `user/`) | slow draws (>= 4 ms) | total | worst |
|---|---|---|---|
| attract 50 s, whole pipelines | 68-69 | 2,734 ms | 270 ms |
| attract 50 s, libraries | 53-54 | 2,233-2,305 ms | 272-281 ms |
| attract 50 s, libraries and pack | 58 | 727 ms | 38 ms |
| story to the first race, whole pipelines | 89 | 3,023 ms | 266 ms |
| story to the first race, libraries and pack | 60 | 787 ms | 39 ms |
| story, MSAA on, no pack | 71 | 2,554 ms | 261 ms |
| story, MSAA on, pack with 2x/4x parts | 67 | 817 ms | 37 ms |

- With the pack, the CP's fragment parts fell from 1,566 to 67 ms and pixel translations from 76 to
  6 ms; what's left is pre-rasterization parts for patched vertex shaders (34, 518 ms, worst 36).
  Story run: the pack had 36 of the 48 pixel shaders drawn (the rest: the runtime-compiled HLSL
  ones and option variants such as dropped outputs or point coordinates).
- Checks: validation clean (libraries, pack, optimised links); story menu frames 2380-3160
  byte-identical with whole pipelines. Race frames differ by timing only (the whole-pipeline run's
  3 s of stalls move the loading fade and intro camera; by frame 4000 under 1% of pixels differ),
  checked by eye.
- Frame rate (2x 21:9 at 240, `u-warm` cache, 3 interleaved runs each): whole pipelines GPU busy
  2.96/3.08/3.08 ms, races at the cap in 97-99% of frames (p99 4.6-5.3 ms); libraries with
  optimised links 3.02/3.09/3.11 ms, 98-99% (p99 4.4-5.0 ms), 86-89 pipelines swapped per run. The
  same within noise.

## Done: persistent caches (2026-12-13)
Measured before (attract mode, 50 s, fresh `user/`): with NVIDIA's disk cache warm, pipelines cost
7 ms in all and our translation 102 ms (worst 9.7 ms: the race's big pixel shaders), so the stalls
felt were ours; with it cold, pipelines 2.5 s (worst 255 ms). So the caches came before libraries:
they remove both from the second run on, on any driver.
- `user/cache/shaders.bin` (`gpu/cache.rs`): translations by microcode hash, stage and options,
  for `xenos::VERSION` (a build-time hash of the `xenos` sources and `Cargo.lock`: any translator
  change starts a new file). Append-only checksummed records; a torn tail is dropped.
- `user/cache/pipelines.bin` (`vk/prebuild.rs`): every new `PipelineKey`. At startup a worker
  thread creates the recorded pipelines whose shaders are cached (81 in 10 ms, 114 in 12 ms),
  before the game draws; a draw takes a prebuilt one or creates it itself as before.
- `user/cache/vk_pipeline.cache`: one `VkPipelineCache` for every pipeline (also the compute and
  EDRAM ones), saved at most every 10 s when it has new pipelines (on a thread) and at exit.
- `ITC_SHADER_CACHE=0` off, `=verify` checks cached translations against fresh ones.

| attract, 50 s | CP-thread pipelines | translations | slow draws (>= 4 ms) |
|---|---|---|---|
| warm driver cache, 1st run | 81, 85 ms | 80, 105 ms | 26, 186 ms |
| warm, 2nd run | 0 | 0 | 10, 47 ms (not shaders: menu stalls seen before too) |
| cold driver cache, 1st run | 81, 2638 ms | 80, 104 ms | 73, 2812 ms |
| cold, 2nd run | 0 | 0 | 8, 40 ms |

- Checks: story menu frames 2380-2440 byte-identical with the caches off and on (prebuilt
  pipelines drawing); `=verify` over the story run: 85 of 85 cached translations identical to fresh
  ones; two runs at once on one cache, then a verify run: loads cleanly (duplicates are dropped at
  load). Race frames can't be compared byte for byte: without the translation stalls the race's
  loading ends on another frame (first difference at frame 3174, race start), so the scripted
  presses land elsewhere.
- Found on the way: the SPIR-V post-pass (`xenos/src/spv.rs`) handed out new ids in `HashSet`
  order, so a shader with several textures could translate to two (equivalent) id orders; now in
  id order (77 dumped shaders, 8 translations each, identical).
- The first run with an empty `user/cache` still pays everything once (85 ms of pipelines above
  were NVIDIA filling the new pipeline cache from its own). That's what steps 1 and 3-5 are for.

## Why
Shaders are translated, and pipelines created, the first time a draw needs them
(`Renderer::pipeline`, one `vkCreateGraphicsPipelines` per `PipelineKey`). Measured in the attract
mode (50 s, 81 shaders, 100 pipelines), counting draws that stalled the CP over 4 ms (`ITC_CP_SLOW=4`):

| | stalled draws | total | worst |
|---|---|---|---|
| NVIDIA disk cache warm (normal after the first run) | 11 | 76 ms | 11 ms |
| cache cold (`__GL_SHADER_DISK_CACHE=0`: first run, driver update) | 72 | 2.55 s | 276 ms |

The warm stalls are our translation (Xenos → WGSL → SPIR-V). The cold ones are the driver
compiling whole pipelines, and they recur for every new combination of shaders and render state.
A playthrough only reaches part of the game: the story run to the first race used 81 of the
~440 unique shaders in the data.

## Where the shaders are (checked 2026-12-12)
- `game/DATA/SHADERS/*.xvu, *.xpu`: 78 compiled shaders (container magic `0x102A0E00` pixel,
  `0x102A0E01` vertex, big-endian).
- `game/DATA/BUILD/TXR/BUILD.DAT` and `BUILD_CRS.DAT`: 9,221 UCL streams (uclpack: magic
  `00 E9 'UCL' FF 01 1A`, flags, method 0x2B, level, block size, then blocks of uncompressed length,
  compressed length, data; NRV2B with a 32-bit little-endian bit buffer). They decompress to 5.4 GB
  holding 19,701 vertex/pixel shader pairs, 439 unique.
- About 12 2D/UI shaders exist only as HLSL source inside the executable. The game compiles them at
  runtime with `D3DXCompileShader` (822B8F10).
- Of the 81 shaders a story run uses: 36 match harvested microcode exactly. About 34 vertex
  shaders differ only in their vertex fetches: format, offset and stride are 0 in the data and
  filled in at load from the vertex declaration (`PatchVertexShaderToMatchVertexDeclaration`,
  822AE340). The ~11 left are the HLSL ones.

So the data gives every pixel shader and every vertex shader before patching, but not the
patched vertex shaders, the HLSL shaders, or the render state pipelines are built with.

## Design
### 1. Graphics pipeline libraries (`VK_EXT_graphics_pipeline_library`)
Split today's monolithic pipeline into the four library parts, each cached by its own key, and
link them per `PipelineKey` with fast linking (no link-time optimisation):

| library | contents | key |
|---|---|---|
| vertex input | topology and primitive restart (no vertex bindings: the VS reads `mem`) | `Topology` (5) |
| pre-rasterization | VS module (and the rectangle-list GS), viewport/raster state, the layout | VS `ShaderId`, rect list |
| fragment shader | PS module, multisample state (samples), depth/stencil state, the layout | PS `ShaderId` (incl. `ps_dropped_outputs`), samples |
| fragment output | colour formats, write masks, blend, depth format, samples | the rest of `PipelineKey` |

Today's state fits: dynamic rendering already, one pipeline layout for every draw (no
independent-sets flag needed), no vertex input, and most state dynamic. The dynamic state list
is divided by library: viewport, scissor, cull, front face and depth bias go with
pre-rasterization; depth and stencil states with the fragment shader; blend constants with the
fragment output.

A new blend state or target format then costs a small output library plus a fast link instead of
a full compile, and the expensive parts (the shaders) can be built ahead of time.

- Needs `graphicsPipelineLibrary` and the `graphicsPipelineLibraryFastLinking` property (true on
  NVIDIA, Mesa RADV/ANV). Without them, or with `ITC_PIPELINE_LIBRARIES=0`, today's monolithic
  path is kept unchanged.
- Fast-linked pipelines can be a little slower on the GPU. If measurements show it, add DXVK's
  approach: libraries created with `RETAIN_LINK_TIME_OPTIMIZATION_INFO`, an optimised link on a
  worker thread, and the draw switching to it when ready (`pipeline_memo` and the map hold
  whichever is current).
- New module `vk/library.rs`; `Renderer::pipeline` asks it for the four parts and links them.

### 2. Background compilation and a persistent cache
- A small worker pool (2-4 threads) creates libraries. `vkCreateGraphicsPipelines` may be called
  from several threads at once. A draw whose library is still pending waits for that one job, so
  nothing is skipped and frames stay correct.
- One `VkPipelineCache`, saved to `user/vk_pipeline.cache` at exit and loaded at startup (the
  driver checks its header against the device and driver).
- `user/pipelines.list`: every `PipelineKey` and library key seen, appended as they appear. At
  startup, during the logos, the workers rebuild all of them. Shaders are referenced by microcode
  hash and options.
- The disk cache of translated SPIR-V (recommendation 1) comes with this: `user/shaders/`, keyed
  by microcode hash, options and the translator version.

### 3. The shader pack: the last build step
- `itc-shaderpack` (new binary in `crates/tools`): reads `game/DATA/SHADERS` and the two
  `BUILD*.DAT` archives (the UCL decoder from the 2026-12-12 investigation, made a module),
  extracts every compiled shader, translates it with the `xenos` crate and writes
  `generated/shaders.pack`, then moved to `user/shaders.pack` (game-derived, never committed).
- Run after `itc-recomp` and the cargo build. The runtime works without a pack, as today.
- Contents: a header (magic, `xenos` translator version), then per shader the stage, the
  microcode hash the runtime computes (FNV-1a of the host-order words), the options and the
  SPIR-V. A pack whose translator version differs is ignored and logged.
- **Options**: `interpolator_count` comes from SQ_PROGRAM_CNTL, which D3D sets per VS/PS pair, and
  `ps_param_gen` from SQ_CONTEXT_MISC. The container header probably holds the counts D3D uses
  (find out from the files; the XDK may be used for the layout only, never copied). Check the
  guess against `user/pipelines.list` from real runs; shaders used with several option sets get
  one entry each. `ps_dropped_outputs` and the point-sprite variants stay runtime-only.
- At startup the runtime loads the pack and the workers build a fragment-shader library for every
  pixel shader entry (samples 1, plus 2 and 4 where MSAA is used). They're independent of render
  state, so this covers every pixel shader in the game, seen or not.

### 4. Patched vertex shaders
Pre-rasterization libraries need the patched microcode, which depends on the mesh. Two options,
to decide after steps 1-3 with measurements:
- **Record**: patched variants come from `pipelines.list` after first use (the first use still
  pays a VS translation and library compile, ~ms, no longer the whole pipeline).
- **Fetch layout as data**: translate vertex fetches to read format, offset and stride from a
  small per-draw buffer instead of from the instruction, so one translation serves every patch
  and the pack can pre-build every vertex shader. It costs some GPU time per vertex, so it
  needs measuring.

The HLSL shaders (~12) are always recorded: they only exist after the game compiles them.

## Steps (each checked before the next)
Done: 1 (libraries), 3 (decoder and tool), 4 (pack, as microcode translated at startup), 5 (fetch
layout as data, as a stand-in while the shader's own part compiles: no GPU cost after that), 6
(optimised links), and 2 as far as needed (prebuild links through the libraries; the pack has its
own pool).

## Checking
- **Stalls**: `ITC_CP_SLOW=4` in the attract mode and the story to the first race, with
  `__GL_SHADER_DISK_CACHE=0` and a fresh `user/`, before and after each step. Goal: no draw over 4 ms
  after step 4 in the story run (allowing the HLSL and first-use vertex shaders until step 5).
- **Frames**: race frames 2400-2520 and the story every 75th frame byte-identical to the monolithic
  path (`ITC_PIPELINE_LIBRARIES=0`), with the same method as the renderer rounds (several reference
  runs, `ITC_MENU_RATE=off`).
- **Cost**: GPU ms per frame with fast-linked pipelines against monolithic; startup time with the
  pack (workers must finish during the logos, or keep going in the background); pack size and
  build time.
- `ITC_VK_VALIDATION=1` run clean; tests pass, plus unit tests for the UCL decoder (a stored and a
  compressed block) and the pack format.

## Open questions
- The container header layout: where the interpolator counts and the microcode start are.
- How many option sets each pixel shader is really used with (from recorded lists).
- Whether fast-linked pipelines cost GPU time on this game (NVIDIA usually close to optimised).
- Other drivers: RADV and ANV support fast linking; without the extension the persistent cache and
  the recorded list (step 2) still apply.
