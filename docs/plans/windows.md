# Windows build: what's there and what's missing

The Linux build (NixOS, `nix-shell`) is the only one that has been built and run. This is the to-do
list for a native Windows build, done in its own session on a Windows machine. Written 2026-12-16
from the Linux side: nothing here has been tried on Windows.

## Already there
- **Platform layer:** `crates/runtime/src/platform/windows.rs`, from the first runtime commit
  (400bc8a), never compiled. `platform/mod.rs` picks it with `cfg(windows)`. It has:
  - the guest address space:
    - `VirtualAlloc2` placeholders at `abi::GUEST_BASE` (0x1_0000_0000), split around the three
      512 MiB physical windows (A0/C0/E0);
    - one `CreateFileMappingW` section mapped into all three windows with `MapViewOfFile3`;
    - the function table committed after it;
    - the first 64 KiB closed (`NULL_GUARD`);
  - `protect` (VirtualProtect);
  - the fault reporter: a vectored exception handler that reports access violations in guest memory
    and returns `EXCEPTION_CONTINUE_SEARCH`;
  - `wake_all` / `wait_while_equal` (WakeByAddressAll / WaitOnAddress), and the debugger helpers;
  - `raw_stderr` and `exit_now`.
- **Dependencies:** `windows-sys` 0.59 under `cfg(windows)` in `crates/runtime/Cargo.toml`. `libc`
  is `cfg(unix)` only.
- **Overlay stats:** `overlay/stats.rs` has Windows CPU and RAM (GetProcessTimes,
  GetProcessMemoryInfo, GlobalMemoryStatusEx).
- **Toolchain:** `rust-toolchain.toml` pins 1.98.1 and lists `x86_64-pc-windows-msvc`. Use that
  target, not `-gnu`.
- **Vulkan:** `ash` with `loaded`. The loader is `vulkan-1.dll`, which comes with the GPU driver.
  No SDK is needed to run.

## 1. Build setup (Windows host)
- **Tools:**
  - Visual Studio Build Tools (MSVC linker and Windows SDK);
  - rustup, which picks up `rust-toolchain.toml`;
  - LLVM (clang and lld), optional but recommended, see below.
  - No Nix: the Linux rule "cargo only through `nix-shell --run`" doesn't apply there.
- **`.cargo/config.toml`:** a `[target.x86_64-pc-windows-msvc]` section. The current flags are only
  under `[target.x86_64-unknown-linux-gnu]` (the `[build]` section only sets `target-cpu`). It needs:
  - `-C target-cpu=x86-64-v3`;
  - `-C llvm-args=-enable-dfa-jump-thread` (speed of the generated dispatch loops);
  - **`-C llvm-args=-disable-early-taildup`: required.** LLVM's early tail duplication miscompiles
    some guest functions once their registers are locals (docs/notes.md, 2026-12-13). Without it the
    game breaks in ways that look like game bugs.
  - The linker: MSVC `link.exe` or `lld-link` (`linker = "lld-link"` or `"rust-lld"`). lld is much
    faster on the 47 guest crates plus `guest-big`. `-fuse-ld=lld` is a clang-driver flag: Linux only.
- **SDL3:** the `sdl3` 0.17 crate (feature `ash`) links a system SDL3 on Linux. On Windows:
  - either the official SDL3 VC dev zip (point the crate at `SDL3.lib`, ship `SDL3.dll` beside
    `itc.exe`);
  - or the crate's build-from-source / static feature, which needs CMake. Check `sdl3` and `sdl3-sys`
    0.17 for the exact feature names, and add it under `[target.'cfg(windows)'.dependencies]` so
    Linux is unchanged.
- **The pipeline is the same as on Linux:**
  1. `cargo build --release`
  2. `target\release\itc-recomp config\itc.toml` (writes `generated\`, about 8 s per changed shard;
     `generated\` is never committed)
  3. `cargo build --release` again
  4. `target\release\itc-shaderpack game` (puts `user\shaders.pack` in place)
  5. `target\release\itc game`
  The game files go in `game\` as on Linux.
- **Also check:** whether `itc-recomp`, `itc-dump` and `itc-shaderpack` build and run unchanged.
  They look platform-neutral (no `libc`), but they've never been built anywhere else.

## 2. Compile errors (from `cargo check -p itc-runtime --target x86_64-pc-windows-msvc` on Linux)
Six errors, in two places. Both are Linux-only code that isn't marked as such:
- **`gpu/window.rs:420-445` `import_image`:** imports the renderer's present image into the window's
  device through an OPAQUE_FD (`std::os::fd`).
  - The minimum fix is to gate the fd path to `cfg(unix)`. The window then falls back to frames
    through host memory: `consumer::HOST`, already the path when the import fails or
    `ITC_SHARED_PRESENT=0`.
  - `VK_KHR_external_memory_fd` doesn't exist on Windows, so `memory_fd` is already false there
    (`gpu/window.rs:146`, `gpu/vk/device.rs:124`). Only the compile needs fixing.
  - Later, for speed: the same with `VK_KHR_external_memory_win32` (OPAQUE_WIN32 handles). See 4.
- **`debug.rs:169-171`:** `libc::dladdr` turns a fault pc into a module offset. On Windows use
  `GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS)` and subtract the module base, or gate
  it to `cfg(unix)`.
- Then two warnings: an unused `hints` import and an unused `poll` variable, from the Linux-only
  audio hint and XMA trap.
- The type-check stopped at these. The guest crates and the rest may show more once these are fixed.

## 3. Working, but slower or lossy, without Windows versions
These are `cfg(all(target_os = "linux", target_arch = "x86_64"))` today, with fallbacks:
- **Texture write tracking (`gpu/watch.rs`):** closes the pages cached textures come from (in all
  three windows) and catches the first write with a SIGSEGV handler.
  - Fallback: every texture is hashed every frame. It works, but costs CP time in the race.
  - Windows version: a vectored handler for `EXCEPTION_ACCESS_VIOLATION` on a watched page, which
    marks the page and opens it in all windows (VirtualProtect), then
    `EXCEPTION_CONTINUE_EXECUTION`. It must be registered in front of the platform reporter: register
    it after, with `AddVectoredExceptionHandler(1, ...)`.
  - Syscalls into closed pages: on Linux file reads go through a host buffer (`kernel::file`), and
    that applies on Windows too (ReadFile into a closed page fails rather than faulting).
- **XMA register page trap (`apu/xma.rs` `mod trap`):** the register page is closed. A guest store
  faults, runs once with the trap flag set, then the handler reads what was written.
  - Fallback: polling, logged as "commands may be lost". That is the one fallback that can be
    audibly wrong.
  - Windows version: the same with `EXCEPTION_ACCESS_VIOLATION`, then setting `EFlags |= 0x100` in
    the `CONTEXT` and continuing. On `EXCEPTION_SINGLE_STEP`, close the page again and take the
    write. A thread-local holds the open page, as on Linux.
- **Crash pc as a module offset:** see `debug.rs` above.

## 4. Optional, later
- **Shared present on Windows:** `VK_KHR_external_memory_win32`, in `gpu/vk/present.rs` (export,
  OPAQUE_FD at 143/333/336) and `gpu/window.rs` (import). On Linux this removed a GPU→host→GPU copy
  of every frame (093503e). Measure on Windows before deciding whether it's worth it.
- **Debug tools that stay Linux-only** (fine for a player build, keep them compiling out):
  - `game/watch_write.rs` (ITC_WATCH_WRITE, ITC_FETCH_TRACE_RING range mode; `/proc/self/maps`);
  - the `/proc` readers. `overlay/stats.rs` already has Windows versions; `platform/linux.rs` reads
    `/proc/self/status` for the debugger check, and Windows has `IsDebuggerPresent`.
- **Audio:** `apu/mod.rs:116` sets SDL's audio driver order on Linux only. On Windows SDL picks
  WASAPI by itself.

## 5. Check at run time
- **The address space:** `reserve_address_space` must get exactly `0x1_0000_0000`, and
  `VirtualAlloc2` / `MapViewOfFile3` need Windows 10 1803 or later.
  - Windows charges commit for what's committed: about 2.5 GiB below the windows, plus the 512 MiB
    section and the function table. Linux uses `MAP_NORESERVE`. Fine with a normal pagefile, but a
    failure there shows up as "can't commit guest memory".
- **Fault handling order:** several vectored handlers (platform reporter, texture watch, XMA trap)
  must not swallow each other's faults. Each should handle only its own pages and return
  `EXCEPTION_CONTINUE_SEARCH` otherwise.
- **Frame pacing at 240:**
  - `game/framerate.rs` (~600: sleep to within 1 ms, then yield);
  - the vblank thread in `gpu/mod.rs` (~319, sleeps to the next vblank at `rate` Hz);
  - `kernel/sync.rs` timed waits.
  Rust's `thread::sleep` uses a high-resolution waitable timer on recent Windows, but check frame
  times with the overlay's stats (F1) at 240 and 120. If they're uneven, use
  `CreateWaitableTimerExW(CREATE_WAITABLE_TIMER_HIGH_RESOLUTION)` or `timeBeginPeriod(1)`.
- **Stacks:** guest threads and the main guest thread are spawned with `thread::HOST_STACK_SIZE`
  (`main.rs:155`, `kernel/thread.rs`), not the process's main thread, so Windows' 1 MiB default
  shouldn't matter. Check the first deep race frame anyway.
- **Paths:** the user dir defaults to `user` beside the working directory (`main.rs:47`,
  `vfs::user_dir`). Guest paths are matched case-insensitively already (`kernel/file.rs`).
- **The checks used on Linux:**
  - **Story script:** `ITC_FRAME_CLOCK=1 ITC_MENU_RATE=off ITC_NO_AUDIO=1
    ITC_AUTOPRESS_SEQ=@scripts/autopress/throttle_first_race.txt itc game --headless --autopress
    --seconds 125`, with a fresh `--user` dir.
  - **Byte-compare:** menu frames 2380-3180 against Linux frame dumps (`ITC_DUMP_FRAMES`). Race
    frames differ run to run since 2026-12-14, so compare menus only.
  - Then an attract race and a story race at 30, 60 and 240 in a window, with audio on.
- **Tests:** `cargo test --release -p itc-runtime`, 113 tests on Linux.
  - `gpu/watch.rs` and `game/watch_write.rs` tests are Linux-only.
  - The platform tests (MXCSR, address space) should pass on Windows too.

## Done when
- `itc.exe` builds from a clean checkout plus `game\`, following written steps (add them to the
  README).
- The story script reaches the race with the menu frames byte-identical to Linux.
- Audio has no lost XMA commands; texture tracking is on (not hashing every frame).
- 240 holds in a window.
- The Linux build is unchanged: same flags, and `nix-shell --run "cargo build --release"` is still
  clean.
