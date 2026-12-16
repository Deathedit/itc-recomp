# Mirroring Direct3D 9 onto Vulkan

The game links D3D9 2.0.3215.1 statically. At first the recompiled D3D wrote PM4 into a ring and our
command processor emulated the GPU from it, including EDRAM. D3D's calls were then taken over by the host
(`crates/runtime/src/d3d/`) one area at a time. Since 2026-12-16 there is one route: D3D's draws, clears,
resolves, fences and swaps reach the renderer as records, and no PM4 is read ("Draws without PM4" below).
The sections before that one describe the way there; `ITC_D3D_MIRROR`, `ITC_D3D_DIRECT`, `ITC_D3D_DIRECT_CHECK`,
`ITC_D3D_TILING` and `ITC_D3D_NATIVE_DRAW` no longer exist.

## How a call reaches the host
- `config/hooks.toml` lists the D3D functions; the recompiler emits the originals as `orig_sub_X` and
  `d3d/hooks.rs` defines `sub_X`. Function addresses come from matching the SDK's library against the
  XEX; only names, addresses and field offsets are used, no SDK code or headers.
- What a hook draws goes into a record in host memory (`d3d/direct.rs`); D3D's kick-off hands the records
  so far to the command processor's thread, which runs them in order (`gpu/cp.rs`).
- `ITC_D3D_TRACE=frame[-frame]` logs a frame's calls (frames counted by Swap).
- D3D's inlined setters write the device's shadow state directly, so state is read from the device at
  the draw, not collected from setter calls.

## What a race frame looks like (attract race, 2026-12-11)
About 15 passes, each: set targets, clear, draw, resolve into a texture. Car reflection blur (512x512),
a 1024x1024 mask, two 1024x1024 shadow maps, a 256x256 4x environment map, a 512x288 depth-like pass
(format 25), the scene (1024x576 2x 7e3, ~1400 draws, resolved twice), a 256x144 bloom chain (12 resolves), the
final 1280x720 composite, BlockUntilIdle, Swap. Surfaces overlap in EDRAM but no pass reads what
another surface left there; the overlaps only matter to a renderer that emulates EDRAM.

## Steps
1. [x] Hooks and the call trace.
2. [x] Surfaces are independent images: no EDRAM overlap copies or format transfers (`edram.rs`
       `rt_sync` does nothing with the mirror on).
3. [x] Resolves stay on the GPU (`vk/lazy.rs`). Guest memory is written only when the CPU needs it:
       LockSurface, a swap the GPU can't present, or a texture the GPU path can't load. Pages the CPU
       wrote since the resolve are never overwritten.
4. [x] Swap untiles on the GPU (`vk/present.rs`); the CP doesn't wait, the presenter does.
5. [x] BlockUntilIdle returns once the CP has read the commands (`gpu::wait_consumed`), not when the
       GPU has drawn them. `ITC_D3D_FULL_IDLE=1` waits as D3D does.
6. [x] State from the device natively (`d3d/state.rs`): SetPending_AluConstants, _RenderStates and
       _FetchConstants (822AE1D0, 822ADE30, 822AE070) copy the changed runs of the device's register
       shadow into the ring in Rust, byte for byte what D3D's code writes, and the CP takes type-0
       runs in bulk (`Cp::set_registers`, `Reader::read_into`). The data stays in the ring, so tiled
       replays, predication and ordering need nothing new. A run that doesn't fit before the ring's
       limit goes to D3D's own code from there on (it kicks off and splits). The draw packet, shader
       loads (IM_LOAD) and clip planes stay D3D's. `ITC_D3D_DIRECT=0` keeps D3D's code;
       `ITC_D3D_DIRECT_CHECK=1` runs both and compares the bytes.
7. [x] Tiled passes as one tile (`d3d/tiling.rs`): only the hub (scene 2: car shop, garage, the
       screens after a race) tiles, every frame, from 825909C8: a 1280x720 4X 64 bpp target in three
       bands of 256/256/208 rows (no race does). BeginTiling gets one tile, the union of the game's,
       so D3D records and replays the pass once and EndTiling resolves it in one go. With the mirror
       a target is an image of at least `SCREEN_ROWS` (720) rows, not the EDRAM's capacity (256 rows
       for this one); otherwise as tall as the tallest surface the game created at that EDRAM
       placement (notes.md "Render targets sized by the game's surfaces"). `ITC_D3D_TILING=1` keeps the game's tiles.

## What the short idle relies on
After the CP has caught up, the GPU still reads vertex buffers straight from guest memory. (Indices,
textures and constants were copied when the CP ran the draw.) `ITC_D3D_HAZARDS=1` checks the rest,
from each BlockUntilIdle until the frame's GPU work is known to be done: it write-protects what the
recent draws read, and compares the contents of vertex ranges whose pages were written.
- D3D's own 1 MB ring (0x1A000-0x11A000, allocated by CreateDevice) is left out: D3D recycles it behind
  fences, and our fences are written by the GPU.
- Story playthrough up to the garage (5400 frames): pages were written in flight in 1781 frames. They
  are a few textures (already copied) and two 120-byte vertex ranges, 023EB000 and 02920000, whose
  contents never changed in about 1300 comparisons. The first frame or two of a range aren't
  compared, and only this route through the game has been checked.
- The wait is for the ring position *at or past* the write pointer. Waiting for it to be equal froze
  the story for 1 s at a time (28 times in a run): another thread's commands can follow in the same
  batch. The attract race never showed it, so check the story too.

## Checking a change
`ITC_FRAME_CLOCK=1` makes guest time advance 1/60 s per Swap, so the random state depends far less on
the host's speed and most runs dump the same frames. Not all: one of two mirror-off attract runs
drifted from frame 2100 on. Compare against two mirror-off runs before blaming a change.
`ITC_FRAME_CLOCK=N` starts the clock N - 1 frames behind.
Loading still runs in real time, so a cutscene can start a frame earlier or later. Story
playthrough, frames 3170-3420: the mirror (short idle) started one a frame later than mirror off, but
matched a mirror-off run limited to 4 cores (`taskset -c 0-3`) byte for byte on all 251 frames. To
tell a rendering change from a timing one, look for the same image at a small frame offset, or perturb
the reference run.

## Results (attract race)
| | before | after step 5 |
|---|---|---|
| GPU per frame | 8.0 ms | 3.2 ms |
| command processor per frame | 6.9 ms | 5.8 ms |
| frame rate, 120 asked | 60 | 110 |
| frame rate, 240 asked | not measured | 116 |

Every 100th frame from 300 to 3100 (29 dumps): the mirror with the full and the short idle and one
mirror-off run are byte-identical; the other mirror-off run matches up to frame 2000.

## Results, steps 6 and 7 (2026-12-12)
- **Step 6, the same bytes:** `ITC_D3D_DIRECT_CHECK=1` compared 16.7 M flushes in the attract demo
  and 8.4 M in the story through the first race (shop, intro, race, hub): 0 differences. Attract race
  frames 2400-2520 (`ITC_FRAME_CLOCK=1`): 121/121 byte-identical to a main run of the same random
  variant; another run matched every frame at an offset.
- **Step 6, the time** (attract race at 240, `perf` per thread): the SetPending helpers were ~13% of
  the render thread and leave its profile (what's left is a memmove); the CP's `execute_buffer` went
  from ~13% to ~6% of the CP. The frame rate doesn't move: 233-238 frames/s at the 240 limit before
  and after, and on 3 cores (`taskset -c 0-2`) 175-183 before, 166-185 after; CP busy per race frame
  2.35-2.47 ms before, 2.36-2.42 after. The state copy wasn't what limits the frame; the CP's draw
  work (driver ~28% of the CP, texture lookups, shader byte compares) and D3D's fence spin are.
- **Step 7** (car shop, frames 1450-1560, `ITC_FRAME_CLOCK=1`):

  | | tiled (D3D) | one tile |
  |---|---|---|
  | draws per frame | 835 | 393 |
  | CP busy, 1x | 2.3-3.3 ms | 0.9-1.6 ms |
  | GPU, 1x | 1.10 ms | 0.80 ms |
  | CP busy, 4x | 9.8 ms | 3.5 ms |
  | GPU, 4x | 9.2 ms | 9.3 ms |

  At 2x and up the tiled scene was drawn at 1x: each band resolved to an offset into the texture,
  which loads at 1x (gpu-renderer.md "Left"). One tile resolves to the texture's base, so the shop's
  car is now at the chosen scale.
- **Step 7, pixels:** the first band (no window offset) is byte-identical; the other two differ by
  float rounding of the moved vertices (shop frame 1530: 637 values by 1, 40 by 2-4, 4 edge pixels by
  17-29). Memory: the hub's target grows from 256 to 720 rows (10 → 29 MB at 1x, ~250 → ~700 MB
  with depth at 4x).

## Draws without PM4 (2026-12-16, branch d3d-native-draw)
The aim was one native route with the PM4 emulation deleted, in four steps: 1 all draws, 2 clears,
resolves and the hub's tiled passes, 3 fences, callbacks and swaps, 4 delete the PM4 decoder, the
EDRAM overlap code and `ITC_D3D_MIRROR=0`. Until then PM4 was the reference each step was checked
against: steps 1-3 describe the code as it was then, up to commit 194dfe7, which still has both routes. Nothing outside D3D's own functions writes GPU commands (searched the generated code for ring
pushes and type-3 headers; XGRAPHICS only reads command buffers).

### Step 1: draws (`d3d/direct.rs`, then off by default: `ITC_D3D_NATIVE_DRAW=1`)
- The hooks on DrawVertices, DrawIndexedVertices, BeginVertices and BeginIndexedVertices do D3D's
  flush themselves: the changed registers, the shaders to load and the draws go into a record in host
  memory, with a two-dword marker in D3D's ring that keeps the order with what is still PM4. The
  command processor applies the record and calls the renderer (`Cp::host_draw`), which still reads the
  Xenos register file.
- **The shader flush** (822AED18) is rewritten in Rust; D3D's own patch functions (822AE340 for the
  vertex declaration, 822AEAA0 for the pixel shader's inputs) still run, on a copy or in place.
- **Also covered:** clip planes, draws over 65,535 indices (split as D3D does), and segment kick-offs
  (the hook kicks when D3D's ring asks for it or after 2,048 recorded dwords).
- **Still PM4 after step 1:** draws with per-tile state (~130-200 a frame in the garage and car shop)
  and any while a command buffer is recorded. Step 2 took the first; the second hasn't come up.
- **Checking:** `ITC_D3D_NATIVE_DRAW=check` runs our flush, undoes it, lets D3D flush and draw, and
  compares registers 0-4FFF, the shaders, every draw packet, and D3D's device and shader objects. Left
  out: what kick-offs write (01C4, 0A2F-0A31, 21F9; the device's ring, segment and fence fields). D3D
  patches a shader in place once the GPU is done with it; its flush runs after ours, so it sometimes
  can where we made a copy (~1 in 10,000), counted apart. The microcode loaded is the same.

| checked | draws | differ |
|---|---|---|
| attract races, 2x 21:9, 240 | 4.2 M | 0 |
| story to the first race and back, 2x 21:9, MSAA, 30 | 1.0 M | 0 |
| the same at 240 (`menu_limit` 30) | 4.2 M | 0 |
| the same at 4x 21:9, MSAA, 240 | 4.2 M | 0 |
| free roam (loaded save, Course In), 2x 21:9, 240 | 7.1 M | 0 |
- **Pictures:** story at 1x, 30 frames/s, frame clock, every 20th frame 400-5400 (menus, garage, race,
  garage): all 251 byte-identical to one of two PM4 runs. The other PM4 run differs from both in the
  same 68 frames (the race's random variant).
- **Time** (attract at 2x 21:9, 240 limit, MSAA off, 120 s, three interleaved runs each, race frames):

  | | PM4 | direct |
  |---|---|---|
  | CP ms per 1,000 draws | 0.723 / 0.715 / 0.707 | 0.638 / 0.651 / 0.626 |
  | render thread CPU, ms a frame (mean) | 2.92 | 2.76 |

  11% less CP time a draw (~0.17 ms a race frame) and 6% less on the render thread.
- `ITC_VK_VALIDATION=1` logged nothing through the story and the first race (2x 21:9, MSAA).
- **Not run by any test:** BeginIndexedVertices (the game hasn't called it in these runs) and draws
  over 65,535 indices (unit test only).

### Step 2: clears, resolves and the hub (`d3d/clear.rs`, `d3d/tiling.rs`, same switch)
- **The hub** (garage, car shop): D3D records a tiled pass and has a worker thread replay it once a
  tile. `tiling::begin` already makes it one tile, so StartWorkerQueue (822B6AD8) and StopWorkerQueue
  (822B6BF8) are hooked to keep the pass in the normal ring and select that tile. A pass of more than
  one tile would still go through PM4; none came up.
- **ClearF** (8229FC40) and **Resolve** (822AFA58) are rewritten: D3D's partial flush, its own small
  shaders and the rectangle go into one record. Records are now parts in order, with draws as parts, so
  a clear of several targets is one record. The cache and coherency packets a resolve ends with are
  left out: the command processor did nothing with them.
- **A hang, also possible in step 1 (1ef9b7d):** with few commands in D3D's ring, vertex allocations
  that had wrapped to its start could catch up with the GPU's last reported position, and D3D waited
  forever (seen twice, at story frame ~1430). `direct::kick` now starts the ring over early once the
  wrapped data passes 128 KB (under 0.1 times a frame in the car shop, 0 elsewhere). Not seen since.
- **Checking:** as step 1, and for clears and resolves also the registers at the draw itself and the
  texture object; the rectangle's vertices are compared by content, as each route allocates its own.

| checked (at least) | draws | of them clears and resolves | differ |
|---|---|---|---|
| attract races, 240 | 1.0 M | 20,342 | 0 |
| story to the first race, 1x, 30 | 1.0 M | 38,231 | 0 |
| story, 240 (`menu_limit` 30) | 4.2 M | 87,232 | 0 |
| story, 4x, MSAA, 240 | 4.2 M | 87,256 | 0 |
| free roam (loaded save), 240 | 2.1 M | 40,979 | 0 |
- **Pictures** (story, 1x, 30 frames/s, frame clock): byte-identical, in place or exactly one frame
  ahead from the first warning screen on. The second comes from the logos: a frame there can miss its
  slot by 17 ms while the shader pack builds in the background, and the logos end at a fixed time. Both
  routes do it, rarely (0 of 24 boots, 12 each; 1 normal run later).
- **Time** (as step 1: attract, 240 limit, 120 s, three interleaved runs each, race frames):

  | | PM4 | direct |
  |---|---|---|
  | CP ms per 1,000 draws | 0.782 / 0.773 / 0.778 | 0.704 / 0.694 / 0.706 |
  | render thread CPU, ms a frame (mean) | 3.00 | 2.82 |

  10% and 6% less, the same as step 1: clears and resolves are only ~30 of a race frame's draws.
- `ITC_VK_VALIDATION=1` logged nothing through the story and the first race (2x, MSAA).
- **Not known:** which of Resolve's less common paths (volumes, mip levels, format remaps) these runs
  reach; they weren't counted one by one.

### Step 3: fences, callbacks, waits and swaps (`d3d/submit.rs`, same switch)
With `ITC_D3D_NATIVE_DRAW=1` the command processor only reads our records: no PM4 is decoded. D3D still
writes some into its ring; nothing looks at it. Check mode and the default still use the decoder.
- **Fences** (SetFence, 8229E768), the presentation interval (822A0718) and callbacks (8229E9D0) are
  records: values stored once the GPU is done, waits on memory, interrupts. VdSwap is a record too.
- **Submits** (8229E3F0) hand over the records so far, in place of the ring and its write pointer.
- **Scissor and window offset** (SetSurfaceClip, 822A0F80) go into a record.
- **D3DDevice_SetShaderGPRAllocation** (822A8A60) only keeps its note of the setting. The game calls it
  at the start and end of each frame (8258D958, 8258DC58), and D3D drew 24 rectangles each time
  (8229F680) with zeroed corners, no colour mask and no depth: 48 draws a frame that showed nothing.
- **What isn't read any more:** cache flushes, tile selection (all passes are one tile), display and
  gamma setup, chip setup. Every register compared between a normal and a direct run at 40 points in the
  story: of 2000-23FF only 2104, 2180 and 2208 differ, left by those rectangles and set again before the
  next draw; below that only registers the renderer doesn't use; above, addresses that vary by run.
- **Limit:** draws while D3D records a command buffer, or in a pass of several tiles
  (`ITC_D3D_TILING=1`), aren't drawn, with an error in the log. Not seen in any run.
- **A hang fixed on the way:** `kick` compared the reader with a write position from before its own
  kick-offs, which now add a fence record. With the reader past it the record buffer looked full for
  good (2 of 7 runs, early in a race). Widening the window froze the old check at frame 215 and not the
  new one; waiting over 2 s for room now logs an error.
- **Checked:** check mode at 240: 4.2 M draws, 79,776 clears, resolves and clips, 524,288 fences, 0
  differ (before the hang's fix, which check mode's comparison doesn't touch). Direct, with the fix:
  free roam at 240 (5 runs), story at 4x MSAA 240 (3), at 2x 240 (2) and at 1x 30, attract races at 240,
  and validation at 2x MSAA: none stalled, nothing logged. Pictures of the 1x story: all 251
  byte-identical to one of four earlier runs (245 to one of the two normal ones; the other 6 are a menu
  entry's pulse a step apart).
- **Time** (as step 1, before the hang's fix):

  | | PM4 | direct |
  |---|---|---|
  | CP ms per 1,000 draws | 0.712 / 0.726 / 0.695 | 0.625 / 0.636 / 0.634 |
  | render thread CPU, ms a frame (mean) | 2.85 | 2.57 |

### Step 4: one route (2026-12-16)
Direct is the only route; nothing needs a switch. About 2,400 lines fewer.
- **Deleted:** the PM4 decoder (type-0/2/3 packets, predication, indirect buffers), the ring's reader and
  read-pointer write-back, check mode, `vk/edram.rs` (overlap copies and transfers) and its shaders,
  `d3d/state.rs` and its three SetPending hooks with the one on 822AED18 (our flush replaced them), and
  `ITC_D3D_MIRROR`, `ITC_D3D_NATIVE_DRAW`, `ITC_D3D_TILING`, `ITC_D3D_DIRECT`, `ITC_D3D_DIRECT_CHECK`,
  `ITC_SURFACE_SIZES`, `ITC_NO_EDRAM_SYNC`, `ITC_NO_EDRAM_TRANSFER`, `ITC_TRACE_PREDICATION`.
- **The renderer's own state** (`gpu/state.rs`): `State` has typed fields (targets, blend, depth, stencil,
  viewport, scissors, copy) and the constant blocks. D3D keeps its render states in the console's register
  encoding, so a record still names them by register number; `State::set` decodes each once, when it
  changes. Before, every draw decoded them from an array of 0x5000 registers.
- **D3D's ring** stays: D3D hands out vertex memory from it and kicks off by how full it is. A record moves
  its pointer on 8 bytes, so a kick-off always has something to hand over.
- **A possible fence loss, found by reading:** allocating vertex memory inside a clear's or a resolve's
  record could kick off and set a fence while that record was being written. It's allocated first now.
  No run had hit it.
- **Pictures** (story, 1x, 30 frames/s, frame clock): the new builds reach the race intro 2-3 frames
  earlier, as the loading thread gets through the load faster. With that thread held for 40 ms in a
  throwaway build, the load takes as many frames as before and all 731 frames 3235-3965 are byte-identical
  to step 3's (693 distinct pictures). Other runs land on one of several
  load lengths, and the race differs slightly with each. The final build's first story run matched earlier
  runs in all 251 sampled frames, its second in 242; the other 9 are the highlighted menu entry's pulse. The
  first run of a newly built program starts 0.4 s later, which moves the menus a frame: compare
  second runs.
- **Runs:** free roam at 240 (4), story at 4x 240 (3), at 2x 240, at 1x 30 (2), attract at 240, and 2x MSAA
  with validation and four live MSAA switches: none stalled, no errors, nothing from validation, 0 draws
  lost.
- **Time** (as step 1, three interleaved runs each): the same as step 3.

  | | step 3, direct | step 4 |
  |---|---|---|
  | CP ms per 1,000 draws | 0.630 / 0.621 / 0.627 | 0.628 / 0.639 / 0.625 |
  | render thread CPU, ms a frame (mean) | 2.60 | 2.62 |

- **No reference any more:** nothing compares against D3D's own commands now. Commit 194dfe7 has both routes
  and check mode, for telling a bug in the records from an older one.
- **Not covered:** draws while D3D records a command buffer, or in a pass of several tiles. They are
  counted as lost, with one error in the log.
