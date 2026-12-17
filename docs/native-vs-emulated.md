# What's native and what's emulated

State of the code on `main` at `903c1cf` (2026-12-16), with the vertex cache (`0fd437a`) and the native XMA HAL
(`5e78a93`, 2026-12-17). Taken from the source and docs, not from memory.
What the native graphics work changed is under "What changed in graphics".

**In short:** the game's code runs natively, and the Xbox 360's operating system is replaced by native
Rust. Graphics no longer go through a virtual GPU: what the game asks of Direct3D reaches our Vulkan
renderer directly. The renderer still has to convert the Xbox's shader and texture formats. The XMA audio
decoder is no longer driven through emulated registers: XAudio's register functions are Rust and call it directly.

| word | meaning here |
|---|---|
| **Recompiled** | The game's own PowerPC code, translated to Rust ahead of time and compiled to x86-64. No interpreter or JIT. |
| **Native** | Our own Rust does the job in place of the console's software. |
| **Emulated** | We imitate the console's hardware closely enough that the game's own driver code works on it. |
| **Stubbed** | Answers with something harmless. No real function behind it. |

## Overview

| system | status | notes |
|---|---|---|
| Game logic, physics, AI, UI, menus | Recompiled | 16,249 functions, 1.41 M instructions, 0 untranslated |
| CPU registers, vector unit (VMX128) | Recompiled | on a model of the PowerPC registers |
| Memory | Emulated layout | 4 GiB address space, big-endian data |
| Kernel (threads, sync, files, heaps) | Native | host threads and files |
| XAM (profile, saves, system UI) | Native, partly stubbed | one local profile |
| Direct3D 9 | Native where it draws, recompiled for the rest | draws, clears, resolves, fences and swaps are ours; the game's own code keeps the state and the resources |
| GPU commands (PM4) | Gone | nothing reads them any more |
| Renderer | Native | Vulkan, on its own thread, with its own state |
| Shaders | Translated | Xenos microcode to SPIR-V |
| EDRAM | Gone | every surface is a Vulkan image of its own |
| Audio mixing (XAudio, XACT) | Recompiled | output goes to SDL3 |
| XMA decoder | Native | XAudio's six register functions are ours; the decoder is a Rust port of FFmpeg's |
| Startup movie (WMV) | Recompiled | the game's own decoder |
| Gamepads | Native | SDL3 |
| Networking, Xbox Live, voice | Stubbed | |
| Overlay, frame limiter, 21:9, scaling | Native additions | not in the original |

## Recompiled: the game's own code
- `itc-recomp` turns `default.xex` into 48 Rust crates in `generated/`. That includes libraries linked
  into the game: the C runtime, Direct3D 9, XAudio/XACT and the movie decoder.
- It isn't a rewrite. The code still works on a block of PowerPC registers (`PpcContext`) and on guest
  memory, and swaps bytes on loads and stores. Functions that call nothing keep their registers in
  Rust locals, which is faster.
- Indirect calls go through a function table, where the runtime can also replace a function.
- We take over 37 functions by address (`config/hooks.toml`): 28 in Direct3D, 7 in XAudio (its spin wait and
  the six XMA register functions) and 2 in the game. One more is replaced in the function table, a fix for a black screen after races.

## Native: the operating system
The game imports 188 system functions: **170 are implemented, 18 are stubs**.
- **Threads:** each game thread is a host thread and the host schedules it. Core affinity only changes
  the core number the game sees. Priorities are stored but not applied.
- **Synchronisation:** events, semaphores, mutants, timers, waits and APCs (`kernel/`).
- **Files:** `game:` and `d:` map to the game folder, saves and cache to the user folder (`vfs.rs`).
- **Memory allocation:** our own heaps for user, virtual and physical memory (`heap.rs`).
- **Profile, saves, achievements:** one signed-in local profile. Saves are ordinary files.
  Achievements are stored per profile and shown in the overlay.
- **System dialogs** aren't drawn. Message boxes are logged and answered with the first button. The
  storage picker always picks the hard disk.
- **Input:** SDL3 gamepads with rumble and hot-plug, plus the keyboard.

## Emulated or imitated: the hardware

### Memory
- 4 GiB is reserved at a fixed host address, so a guest address is a host address plus a constant.
- The 512 MiB of physical memory shows up in three windows, as on the console.

### Graphics
The path of one draw:
1. The game sets states and textures with Direct3D. That is still the game's own recompiled code, which
   keeps them in its device object in guest memory.
2. The draw call is ours (`d3d/direct.rs`). It collects what changed, the shaders and the draw into a
   record in host memory.
3. The renderer's thread runs the records in order (`gpu/cp.rs`) and keeps the state in typed fields:
   targets, blending, depth, viewport (`gpu/state.rs`).
4. The renderer draws with Vulkan (`gpu/vk/`).

| part | status | how |
|---|---|---|
| Draws, clears, resolves | Native | our Rust in place of D3D's functions |
| Fences, callbacks, waits, swaps | Native | records too; the GPU writes the fences |
| PM4 packets, the ring, the Xenos register file | Gone | D3D still writes some commands into its ring, and nothing reads them |
| EDRAM | Gone | surfaces are separate images, so they can be drawn at 2x-4x |
| Vertical blank, a few display registers | Emulated | a 60 Hz interrupt and fixed answers |
| Shaders | Translated | microcode to WGSL to SPIR-V (`crates/xenos`), cached on disk |
| Vertex data | Xbox format | shaders read a copy in video memory (the vertex cache); data that changes every frame straight from guest memory |
| Textures | Converted | untiled, mostly on the GPU, into Vulkan images |
| Resolves | Native | on the GPU, into a texture; copied to guest memory only if the CPU needs the data |
| Occlusion queries | Stubbed | always "visible" |

**What we take over in Direct3D.** Of the 28 hooked functions, 20 do something different in normal play:
- **Drawing:** the four draw calls, `ClearF` and `Resolve`.
- **Order and waiting:** handing over the commands, cache flushes (now nothing to do), `SetFence`,
  callbacks, `BlockOnFence` (two frames in flight), `BlockUntilIdle` (waits for the records to be read, not
  for the GPU) and `SynchronizeToPresentationInterval`.
- **The hub:** `BeginTiling` and the two worker queue functions draw it in one pass, not three.
- **State and surfaces:** `SetSurfaceClip`, `SetShaderGPRAllocation`, `LockSurface` (fetches a resolved
  texture back when the CPU wants it) and `CreateSurface` (records the size, for the host image).

The other 8 run the original, and only add tracing or count frames.

**Still the game's own Direct3D:** creating textures and buffers, setting states, and its ring, used only to
hand out vertex memory and to decide when to hand over work. Its states are stored in the console's
register encoding, which we decode once, when they change.

**Not covered:** draws recorded into a command buffer, or in a pass of several tiles. They would be missing
from the picture, with an error in the log. No run has hit either.

### Audio
- **Mixing:** the game's recompiled XAudio/XACT mixes 5.1 sound on the CPU.
- **Output:** a native thread asks for each block and sends it to SDL3.
- **XMA:** the six XAudio functions that used the decoder chip's registers are ours (`apu/hal.rs`) and call
  the decoder directly: no register page, no faults. The 320 contexts stay in guest memory in the chip's
  layout, because XAudio reads and writes them (`apu/xma.rs`). The decoding is a Rust port of FFmpeg's
  (`crates/xma`).

## Stubbed or missing
- **Networking:** Winsock starts, then nothing connects. Online play doesn't work.
- **Xbox Live:** friends, leaderboards and matchmaking have no service behind them.
- **Voice:** no headset is ever reported.
- **Exceptions:** `RtlUnwind`, `RtlCaptureContext` and `__C_specific_handler` are stubs.
- **GPU features the game hasn't been seen using:** listed under "Left" in `docs/plans/gpu-renderer.md`.

## Native additions
- Frame limit 30/60/120/240. The game counts in 30 fps frames, so its timings are rescaled
  (`docs/framerate.md`).
- Resolution 1x-4x, 21:9, MSAA, and shadow and reflection quality.
- The F1 overlay: settings, stats and achievements.
- Shader and pipeline caches.

## Is it an emulator?
Less than before. There's no CPU emulation at run time, no console OS, and no GPU command or EDRAM
emulation. What's left of the console is the data: Xbox shaders, textures and vertices, big-endian memory,
and D3D's register encoding, and the XMA contexts' layout. Much of what we know about the formats comes from
Xenia.

## What changed in graphics
| | before (`08afc2b`) | now (`903c1cf`) |
|---|---|---|
| D3D to renderer | PM4 in a ring, read back by a command processor | records in host memory |
| Renderer's state | an array of 20,480 Xenos registers, decoded at every draw | typed fields, decoded when they change |
| EDRAM | overlap emulation kept as a fallback | deleted |
| Routes | two (`ITC_D3D_MIRROR=0` for the old one) | one |

Speed, attract races at 2x 21:9 and 240: the command processor's work per draw is 11% less than with PM4,
and the render thread's CPU time per frame about 10% less (measured at step 3; step 4 is as fast). The
pictures are byte-identical to the old route's.

## What would be left for "fully native"
- **Shaders:** translate them ahead of time, so no translator is needed at run time. `user/shaders.pack`
  already collects the game's shaders, but as Xbox microcode, and D3D patches every vertex shader when it
  loads.
- **Textures and vertices:** convert them once when loading, not when first used.
- **The rest of Direct3D:** our own state and resource functions, without D3D's device object, its ring and
  the register encoding.
