# Windows build

The game builds and runs natively on Windows: menus, races, sound, high resolutions and 21:9. First built and run
2026-12-17 on Windows 10 (19045) with an RTX 5080 (driver 32.0.16.1742). The build steps are in the README.

## Left to do
- **240 at 3x and 21:9:** done headless with the vertex cache (see Speed), now on by default on both systems
  (checked and played in a window on Linux: `windows-linux-check.md`, section 4). Still to try in a window here.
- **Not tried:** AMD and Intel drivers, gamepads, Windows 11, full screen (works on Linux: notes.md, Overlay), a long
  session.

## How it differs from Linux
- **Compiler flags:** the `[target.x86_64-pc-windows-msvc]` section of `.cargo/config.toml` has the same LLVM flags.
  **`-disable-early-taildup` is required:** LLVM's early tail duplication miscompiles some guest functions
  (docs/notes.md, 2026-12-13), and the result looks like game bugs. The linker is Rust's own `rust-lld`.
- **Address space (`platform/windows.rs`):** `VirtualAlloc2` placeholders at `abi::GUEST_BASE`, one section mapped
  into the three physical windows with `MapViewOfFile3` (Windows 10 1803 or later). Windows charges commit for all of
  it, about 3 GiB: "can't commit guest memory" in the log means too little pagefile.
- **Vulkan imports guest memory** (`VK_EXT_external_memory_host`) from the mapped section as it is, zero copy. On a
  driver that refuses, `itc.log` says "importing guest physical memory failed ...; using a mirror", and the game isn't
  playable (6 frames/s in a race on Linux). Then try, in this order:
  1. the handle type `HOST_MAPPED_FOREIGN_MEMORY_EXT`, if the driver reports it for the pointer;
  2. Vulkan allocates and exports the memory, and that handle is mapped into the windows.
- **Guest memory at 0x1_0000_0000** needs that range free when `main` starts. With high-entropy ASLR, Windows put
  the stacks of its early threads above 4 GiB, and about 1 start in 100 failed with "can't reserve the guest address
  space ... (error 487)". `itc.exe` is linked with `/HIGHENTROPYVA:NO` (`crates/runtime/build.rs`): 0 failures in
  1000 starts. The error now lists what is in the way.
- **Faults:** vectored exception handlers instead of signals. Three are installed, each in front of the one before:
  the fault reporter, the XMA trap, the texture write tracking. Each takes only its own pages and passes everything
  else on: Rust panics come through them too.
  - **Texture write tracking (`gpu/watch.rs`)** takes refused writes in the physical windows.
  - **XMA register trap (`apu/xma.rs`)** takes accesses to the register page, sets the trap flag in the `CONTEXT`, and
    closes the page again on `EXCEPTION_SINGLE_STEP`. A debugger that takes single steps itself gets in the way:
    `ITC_XMA_POLL=1`.
- **Shared present (`gpu/vk/share.rs`):** an NT handle (`VK_KHR_external_memory_win32`) instead of an fd. An import
  doesn't own the handle, so it's closed afterwards. `ITC_SHARED_PRESENT=0` goes back to copies through host memory.
- **The exe:** the game's icon, from the title image in the XEX's XDBF, built into a `.res` file by
  `crates/runtime/build_icon.rs` (16-64 px; no icon if the XEX isn't there at build time). Release builds are Windows
  programs (`windows_subsystem`): `platform::attach_console` prints to the terminal they were started from, and
  `platform::show_error` shows startup errors in a message box when there is none. Debug builds keep their console.
- **Linux only, compiled out:** `game/watch_write.rs` (ITC_WATCH_WRITE, ITC_FETCH_TRACE_RING range mode) and the
  `/proc` readers (`overlay/stats.rs` has Windows versions).

## Checked (2026-12-17)
- **Clean clone:** the README's steps work from a Developer PowerShell in about 90 s. `generated\` and `shaders.pack`
  are byte-identical to the ones made on Linux.
- **Tests:** `cargo test --release --features itc-runtime/bundled-sdl` passes, the trap's and the write tracking's
  included. The tests that read the game's files find them in the repository's `game` folder (or
  `ITC_GAME`).
- **Story script** (`scripts/autopress/throttle_first_race.txt`, 190 s): through the first race to the garage, no
  faults, no skipped draws. In PowerShell set each variable with `$env:NAME = "value"` first.
- **Sound:** 187.5 frames/s through WASAPI, no underruns, as many XMA locks as kicks, no decode errors.
- **Vulkan validation** (`ITC_VK_VALIDATION=1`) over an attract race in a window: no messages.
- **Same frames as Linux:** menu frames 2380-3180 of the story script, 40 of 41 byte-identical to Linux's dumps, in
  two runs. Frame 3180 is a race frame: the race started at game frame 3164 there and differs by load timing.
- **The Linux build** of this branch: built, tested and run on Linux (`windows-linux-check.md`, results).
- **PCIe:** 4.0 x16 under load. Power plan, ASPM, HAGS and VBS made no difference; neither did importing the section
  uncached.

## Speed
Races at 21:9 with the 240 limit, MSAA off, medium shadows and reflections, RTX 5080. GPU time is `gpu` in the log's
frame lines; 240 needs 4.17 ms.

| run | frames/s | GPU ms a frame |
|---|---|---|
| 1x, headless | 239 | 3.1 |
| 2x, headless | 239 | 3.7 |
| 3x, headless | 216 | 4.3 |
| 3x, window, frames copied through host memory | 125-141 | 7.1-8.0 |
| 3x, window, shared present | 183-224 | 4.4-5.4 |
| 3x, Linux, window (a log of 2026-12-16) | 240 | 3.3 |
| 3x, headless, demo race, vertex cache off | 197-199 | 5.0 |
| 3x, headless, demo race, `ITC_VERTEX_CACHE=1` | 240 | 2.5 |

- The Linux race was longer (44 s against 5-15 s) and drew slightly more (5160 pixels wide, not 5040).
- **Why Windows was slower:** passes with many vertices took 1.7-1.9 times as long as on Linux (resolves the same),
  with 12-16 GB/s coming over PCIe. Windows reads the imported section more slowly; the vertex cache takes that
  traffic away (15 -> 1 GB/s).
- Frame pacing is fine: at 1x and 2x 99% of the frames come within about 5 ms, so `thread::sleep` is precise enough.
