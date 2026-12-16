# The runtime (stream B): `crates/runtime`, package `itc-runtime`, binary `itc`

The host program in place of the 360's kernel, XAM and GPU. It loads `default.xex`, fills the
function table from `guest::FUNCTIONS` and the import thunks, and runs `guest::ENTRY_POINT`
on a guest thread. The only things it uses from the guest crate are `ENTRY_POINT` and
`FUNCTIONS` (see `abi.md`).

```
nix-shell --run 'cargo run -j 4 -p itc-runtime -- /path/to/game'       # window
itc GAME [--headless] [--seconds N] [--trace-imports] [--break-import NAME]...
         [--dump-imports] [--log-dir DIR] [--user DIR] [--symbols symbols.tsv] [--quiet]
```

## Layout

| module | what |
|---|---|
| `platform/{linux,windows}.rs` | 4 GiB guest reservation (+ the function table), protection, the physical alias, fault handler, futex / WaitOnAddress |
| `memory.rs` | the address space: RW below 0xA0000000; one 512 MiB memfd mapped at 0xA0000000, 0xC0000000, 0xE0000000; first 64 KiB PROT_NONE; GPU MMIO 0x7FC80000 is plain memory |
| `heap.rs` | first-fit heaps: user 0x00100000–0x40000000, virtual 0x40000000–0x7F000000, physical 0xA0000000–0xC0000000 |
| `loader.rs` | image copy, XEX header copy, module struct, import binding, data imports, KeTimeStampBundle |
| `imports.rs` | the registry (`exports!`), 512 trampolines for stubs, traced and broken imports |
| `kernel/dispatch.rs` | dispatcher: one lock, per-thread condvars, wait-any/all, timeouts, alerts |
| `kernel/objects.rs` | handles (0xF8000004 +4), guest dispatcher headers mapped by address (stamp `ITOB` at +0xC) |
| `kernel/thread.rs` | guest threads: PCR / TLS / KTHREAD (TEB) blocks, 64 MiB host stacks, APCs, ExTerminateThread by unwinding |
| `kernel/{sync,timer,memory,rtl,misc,file}.rs` | the xboxkrnl imports |
| `vfs.rs` | `game:`, `d:`, `\Device\Cdrom0` → the game folder (case-insensitive index); `cache:`, `\Device\Harddisk0\Partition1` → the user folder; symbolic links; content mounts |
| `xam.rs`, `input.rs` | XAM: one profile, content packages as folders, empty notification listeners, the pad |
| `gpu/cp.rs` | the command processor: runs D3D's records (`d3d-mirror.md`) on its own thread |
| `gpu/tiling.rs` | Xenos 2D tiling, GPU endian swaps, untile and fill |
| `gpu/vd.rs` | the Vd* imports, VdSwap |
| `gpu/mod.rs` | the CP thread, the 60 Hz vblank, the frame handed to the window |
| `gpu/window.rs` | SDL3 window, ash swapchain, the keyboard pad |
| `debug.rs`, `log.rs` | symbols, back chains, unmapped calls, faults, `itc.log` / `files.log` |

## Guest threads
- r13 = PCR (0xAB0 bytes): +0 TLS pointer, +0x70 stack top, +0x74 stack limit, +0x100 KTHREAD,
  +0x10C processor number. TLS: 0x100 bytes; with no raw TLS data the XEX's slot +0x10 is
  0xFFFFFFFF. KTHREAD/TEB: +0x14C thread id; its address is the thread's dispatcher object.
- r1 = stack top - 0x80, back chain 0. MXCSR DAZ|FTZ on every guest thread.
- Interrupts (vblank, the CP's INTERRUPT) run on host threads with their own guest context
  (`spawn_host_guest`), which write the cpu number to PCR+0x10C first.

## Time
- Timebase 49.875 MHz (`KeQueryPerformanceFrequency`). Stream A's `mftb` must count at this rate.
- KeTimeStampBundle is refreshed every millisecond by a host thread.

## GPU
- `VdInitializeRingBuffer(phys, log2)`: a ring of 2^(log2+3) bytes. The CP thread polls
  CP_RB_WPTR (MMIO 0x1C5, which D3D writes) and writes RPTR (register and write-back).
- Handled packets: type 0/1/2; type 3 INDIRECT_BUFFER(_PFD), WAIT_REG_MEM, REG_RMW, REG_TO_MEM,
  MEM_WRITE, COND_WRITE, EVENT_WRITE(_SHD/_EXT/_ZPD), INTERRUPT, XE_SWAP, DRAW_INDX(_2),
  SET_CONSTANT(2), LOAD_ALU_CONSTANT, SET_SHADER_CONSTANTS, bin masks; the others are skipped.
- Registers are mirrored to MMIO as they are written, except the shader constants (0x4000-0x4927:
  D3D keeps its own copy and never reads them back). Those go straight into the register file and
  bump a counter per block (`cp::ConstGens`: floats, fetch, bools/loops), so the renderer reuses
  a block it uploaded while the counter is unchanged instead of comparing 8 KB per draw.
- Draws are counted and skipped. A draw in copy mode (RB_MODECONTROL = 4) is a resolve: the
  destination is filled with the EDRAM's colour (the last clear, RB_COLOR_CLEAR) in the tiled
  layout, then EDRAM is cleared if RB_COPY_CONTROL asks.
- VdSwap writes the front buffer's texture fetch constant (type 0 at 0x4800) then
  `XE_SWAP 'SWAP' front width height`, padded to 64 dwords. XE_SWAP untiles the front buffer
  (k_8_8_8_8, 8-in-32) to ARGB and gives it to the window. Per frame, `itc.log` gets
  "frame N: WxH at ADDR, draws: K".
- The window uploads each frame to an image of its size and blits it, letterboxed.

## Status (2026-12-01)
- R1–R5 done; 47 unit tests. With guest-stub, `itc` reaches "entry returned with r3 = 0x0".
- 198 imports: 10 variables and 188 functions, of which 170 are implemented and 18 are stubs
  (Winsock and XNet past WSAStartup, RtlCaptureContext, RtlUnwind, __C_specific_handler).
- Left for integration: see the Runtime section in `docs/notes.md`.
