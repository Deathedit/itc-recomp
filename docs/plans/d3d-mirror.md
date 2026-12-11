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
2. [ ] Surfaces are independent images: no EDRAM overlap copies or format transfers.
3. [ ] Resolve copies image to image; the destination texture samples that image. Guest memory is
       written only when the CPU locks the texture.
4. [ ] Swap presents the host image; no untile on the CPU.
5. [ ] BlockUntilIdle doesn't wait for the GPU.
6. [ ] Draws from the device state instead of PM4 (SetPending_*, ring, CP decoding).
7. [ ] BeginTiling/EndTiling as one full-size pass (the story races).
