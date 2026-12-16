# Windows build: what's there and what's missing

The Linux build (NixOS, `nix-shell`) is the only one that has been built and run. This is the to-do
list for a native Windows build, done in its own session on a Windows machine. Written 2026-12-16 and
checked again the same day against `903c1cf` (one native graphics route). Nothing here has been linked or
run on Windows. From the Linux side, though:
- With the two spots in section 2 fixed, the whole workspace type-checks for `x86_64-pc-windows-msvc`:
  runtime, `platform/windows.rs`, generated guest code and tests.
- All its libraries also compile to Windows code with the flags in section 1.

**The order that makes sense:**
1. Build setup and the two compile fixes (sections 1 and 2).
2. Run it at 1x, 16:9, and look for the line about guest memory in `itc.log` (section 3).
3. The write tracking (section 4), before judging speed or picture.
4. The XMA trap (section 4), before judging sound.

## Already there
- **Platform layer:** `crates/runtime/src/platform/windows.rs`, from the first runtime commit
  (400bc8a), type-checked but never run. `platform/mod.rs` picks it with `cfg(windows)`. It has:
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
- **Source:** clone `main` with `git clone -c core.autocrlf=false <url>`, so files match Linux byte for byte.
  Copy `game\` over by hand (it's never in git). `user\` isn't needed; take only your save and `settings.toml`
  from it if you want them, not `user\cache`.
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
    faster on the 48 guest crates. `-fuse-ld=lld` is a clang-driver flag: Linux only.
- **SDL3:** the `sdl3` crate (0.17.3, feature `ash`) links a library named `SDL3` from the library search
  path. Two ways:
  - **Built from source, static** (no DLL to ship; needs CMake, which the Build Tools can install). In
    `crates/runtime/Cargo.toml`, under `[target.'cfg(windows)'.dependencies]`:
    `sdl3 = { version = "0.17", features = ["ash", "build-from-source-static"] }`. Cargo accepts this and
    Linux keeps its system library; the build itself is untested. It adds about 10 packages to `Cargo.lock`.
  - **The official SDL3 VC dev zip:** put the folder with `SDL3.lib` (`lib\x64`) on the `LIB` environment
    variable, and `SDL3.dll` beside `itc.exe`. vcpkg is also found if it's set up. Don't use the `RUSTFLAGS`
    variable for the path: it replaces the flags in `.cargo/config.toml`, the required one included.
- **First build from a clean clone.** `generated\` isn't in git, and cargo refuses to load the workspace
  without the crate `generated\guest-index`, even to build the recompiler that writes it. So start with an
  empty one (PowerShell, in the repository):
  ```
  New-Item -ItemType Directory -Force generated\guest-index\src
  "[package]`nname = `"guest-index`"`nversion = `"0.1.0`"`nedition = `"2024`"`n" | Set-Content -Encoding ascii generated\guest-index\Cargo.toml
  New-Item generated\guest-index\src\lib.rs
  cargo build --release -p itc-recomp
  target\release\itc-recomp config\itc.toml
  cargo build --release
  target\release\itc-shaderpack game
  target\release\itc game
  ```
  - The first cargo run warns that the `guest-NN` profiles match no packages, and takes the guest crates out of
    `Cargo.lock`. Both go away with the second one.
  - Tried on Linux in a fresh clone: the generated code is identical to the main checkout's, and it builds.
  - Copying `generated\` from Linux works too (114 MB): it's plain Rust, the same for every platform.
- **Later builds:** after a change to the recompiler or `config\`, run `itc-recomp` again, then `cargo build
  --release`. `generated\` is never committed. `itc-shaderpack` is needed once; it puts
  `user\shaders.pack` in place.
- **Also check:** whether `itc-recomp`, `itc-dump` and `itc-shaderpack` run unchanged. They type-check for
  Windows and use nothing platform-specific.

## 2. Compile errors (from `cargo check -p itc-runtime --target x86_64-pc-windows-msvc` on Linux)
Six errors, in two places. Both are Linux-only code that isn't marked as such:
- **`gpu/window.rs:420-445` `import_image`:** imports the renderer's present image into the window's
  device through an OPAQUE_FD (`std::os::fd`).
  - The minimum fix is to gate the fd path to `cfg(unix)`. The window then falls back to frames
    through host memory: `consumer::HOST`, already the path when the import fails or
    `ITC_SHARED_PRESENT=0`.
  - `VK_KHR_external_memory_fd` doesn't exist on Windows, so `memory_fd` is already false there
    (`gpu/window.rs:146`, `gpu/vk/device.rs:124`). Only the compile needs fixing.
  - Later, for speed: the same with `VK_KHR_external_memory_win32` (OPAQUE_WIN32 handles). See 5.
- **`debug.rs:169-171`:** `libc::dladdr` turns a fault pc into a module offset. On Windows use
  `GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS)` and subtract the module base, or gate
  it to `cfg(unix)`.
- Then two warnings: an unused `hints` import and an unused `poll` variable, from the Linux-only
  audio hint and XMA trap.
- A few more warnings (functions only the Linux fault handlers use) go away with section 4.
- **Nothing is hidden behind these:** with both spots fixed in a scratch copy, the whole workspace
  type-checks and the libraries compile. What's left to find is at link time and at run time.

## 3. The first thing to look at: can Vulkan import guest memory?
The renderer gives the 512 MiB of guest physical memory to Vulkan as one buffer
(`VK_EXT_external_memory_host`, `gpu/vk/device.rs` `physical_memory_buffer`), so shaders read vertices
straight from it and the GPU writes fences into it. On Windows that memory is a view of a section
(`MapViewOfFile3`), not plain `VirtualAlloc` memory, and nobody has tried whether the driver takes it.
- **How to tell:** `itc.log` says "guest physical memory imported ... (zero copy)", or warns "importing guest
  physical memory failed ...; using a mirror".
- **Without it the game isn't playable:** 6 frames/s in a race instead of 235 (Linux, RTX 5080, 2x 21:9,
  240 limit, `ITC_NO_HOST_IMPORT=1`).
- **If it's refused,** in this order:
  1. The handle type `HOST_MAPPED_FOREIGN_MEMORY_EXT` instead of `HOST_ALLOCATION_EXT`, if the driver reports
     it for the pointer.
  2. The other way round: let Vulkan allocate the memory and export it
     (`VK_KHR_external_memory_win32`), and map that handle into the three windows. A bigger change:
     the address space is reserved before Vulkan starts.

## 4. Needs a Windows version
The first is needed for a correct picture, the second for correct sound. Both are
`cfg(all(target_os = "linux", target_arch = "x86_64"))` today, with fallbacks:
- **Texture write tracking (`gpu/watch.rs`):** closes the pages cached textures come from (in all
  three windows) and catches the first write with a SIGSEGV handler.
  - **Without it** every texture is hashed every frame, resolves are copied to guest memory at once, the index
    cache is off, and so are the high-resolution surfaces. The resolution setting then does nothing (1280x720),
    and 21:9 is wrong: the picture is squeezed into the middle of a 16:9 frame. A race ran at 90 frames/s
    instead of 235, with 8.5 ms of CP time a frame instead of 1.3 (Linux, `ITC_TEXTURE_WATCH=0`).
    Until this exists, test at 1x and 16:9.
  - What to write: `mod sys` in `gpu/watch.rs`, i.e. `set` (protect pages in all three windows) and `install`
    (the handler). The rest of the file is shared, including the rule for a page another thread just
    opened (`recently_opened`: retry the store). `enabled()` follows from `install` returning true.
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

## 5. Optional, later
- **Shared present on Windows:** `VK_KHR_external_memory_win32`, in `gpu/vk/present.rs` (export,
  OPAQUE_FD at 143/333/336) and `gpu/window.rs` (import). On Linux this removed a GPU→host→GPU copy
  of every frame (093503e). Measure on Windows before deciding whether it's worth it.
- **Debug tools that stay Linux-only** (fine for a player build, keep them compiling out):
  - `game/watch_write.rs` (ITC_WATCH_WRITE, ITC_FETCH_TRACE_RING range mode; `/proc/self/maps`);
  - the `/proc` readers. `overlay/stats.rs` already has Windows versions; `platform/linux.rs` reads
    `/proc/self/status` for the debugger check, and Windows has `IsDebuggerPresent`.
- **Audio:** `apu/mod.rs:116` sets SDL's audio driver order on Linux only. On Windows SDL picks
  WASAPI by itself.

## 6. Check at run time
- **The address space:** `reserve_address_space` must get exactly `0x1_0000_0000`, and
  `VirtualAlloc2` / `MapViewOfFile3` need Windows 10 1803 or later.
  - Windows charges commit for what's committed: about 2.5 GiB below the windows, plus the 512 MiB
    section and the function table. Linux uses `MAP_NORESERVE`. Fine with a normal pagefile, but a
    failure there shows up as "can't commit guest memory".
- **Fault handling order:** several vectored handlers (platform reporter, texture watch, XMA trap)
  must not swallow each other's faults. Each should handle only its own pages and return
  `EXCEPTION_CONTINUE_SEARCH` otherwise, also for every other exception code: Rust panics pass through
  vectored handlers too, and the runtime unwinds to end guest threads.
- **Frame pacing at 240:**
  - `game/framerate.rs` (~600: sleep to within 1 ms, then yield);
  - the vblank thread in `gpu/mod.rs` (`vblank`, ~277, sleeps to the next vblank at `rate` Hz);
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
  - **Story script:** `ITC_FRAME_CLOCK=1 ITC_NO_AUDIO=1
    ITC_AUTOPRESS_SEQ=@scripts/autopress/throttle_first_race.txt itc game --headless --autopress
    --seconds 190`, with a fresh `--user` dir and, for comparing, `frame_limit = "30"`,
    `resolution = "1x"`, `msaa = "off"` and `aspect = "16:9"` in its `settings.toml`. For the script at 240,
    leave `menu_limit` at its default, 30, or its presses go off too early. In PowerShell set each variable with
    `$env:NAME = "value"` first.
  - **Byte-compare:** menu frames 2380-3180 against Linux frame dumps (`ITC_DUMP_FRAMES=dir:20:400-5400`).
    - Only on the same GPU model, and even then the Windows driver may round differently: a few pixels off
      by 1 isn't a bug. On another GPU compare by eye.
    - The first run of a newly built program starts later and shifts the menus a frame: compare second runs.
    - Race frames depend on how long loading takes (`d3d-mirror.md`, step 4), so compare menus only.
  - Then an attract race and a story race at 30, 60 and 240 in a window, with audio on.
- **Tests:** `cargo test --release`: 180 on Linux, 113 of them in `itc-runtime`.
  - `crates/recomp/tests/semantics.rs` can't pass on Windows as it is: the program it generates maps guest
    memory with a Linux `mmap` system call. Use `VirtualAlloc` there, or skip it.
  - The runtime tests that load the game's XEX look for it at a fixed Linux path (`GAME_XEX` in
    `crates/runtime/src/tests.rs`) and skip themselves when it isn't there.
  - The shader tests run `spirv-val` only if it's installed.
  - `gpu/watch.rs` and `game/watch_write.rs` tests are Linux-only.
  - The platform tests (MXCSR, address space) should pass on Windows too.

## Done when
- `itc.exe` builds from a clean checkout plus `game\`, following written steps (add them to the
  README).
- `itc.log` says guest memory is imported (section 3).
- The story script reaches the race, with the menu frames matching Linux (on the same GPU, see section 6).
- Audio has no lost XMA commands; write tracking is on (2x and 21:9 look right).
- 240 holds in a window.
- The Linux build is unchanged: same flags, and `nix-shell --run "cargo build --release"` is still
  clean.
