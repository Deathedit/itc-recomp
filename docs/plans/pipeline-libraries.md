# Pipeline libraries and a shader pack: no first-use stalls

Status (2026-12-13): the persistent caches (the first half of step 2, done first: "Done:
persistent caches" below) are in. Libraries, the pack and background compiles of new pipelines are
not started.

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
  `generated/shaders.pack` (game-derived, never committed, like the rest of `generated/`).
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
1. **Libraries, on demand**: `vk/library.rs`, fast link, fallback switch. No pack, no threads.
   Frames must be identical to the monolithic path; compare cold and warm stall counts.
2. **Workers, persistent cache, recorded list**: done for monolithic pipelines (above, files in
   `user/cache/`); left: library keys in the record, a pool instead of one thread.
3. **UCL decoder and harvest tool**: `itc-shaderpack` extracting containers, with a report of what
   it found (counts per archive, matches with a recorded run).
4. **Pack translation and loading**: options from the container, SPIR-V in the pack, fragment
   libraries for every pixel shader at startup.
5. **Vertex shaders**: decide between recording and fetch layout as data (section 4).
6. **Optional optimised links** in the background, if fast-linked pipelines measure slower.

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
