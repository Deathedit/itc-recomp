# Mirroring Direct3D 9 onto Vulkan

The game links D3D9 2.0.3215.1 statically. Until now the recompiled D3D wrote PM4 into a ring and our
command processor emulated the GPU from it, including EDRAM. Here the game's D3D calls are taken over
by the host (`crates/runtime/src/d3d/`), one area at a time; whatever isn't taken over yet still goes
through the PM4 renderer, so the game runs at every step. `ITC_D3D_MIRROR=0` turns the mirror off.

## How a call reaches the host
- `config/hooks.toml` lists the D3D functions; the recompiler emits the originals as `orig_sub_X` and
  `d3d/hooks.rs` defines `sub_X`. Function addresses come from matching the SDK's library against the
  XEX; only names, addresses and field offsets are used, no SDK code or headers.
- Order with the remaining PM4: a hook that replaces GPU work puts a marker packet in the command
  stream where D3D would have written its own packets; the CP runs the host command when it gets there.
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
6. [ ] Draws from the device state instead of PM4 (SetPending_*, ring, CP decoding).
7. [ ] BeginTiling/EndTiling as one full-size pass (the story races).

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
