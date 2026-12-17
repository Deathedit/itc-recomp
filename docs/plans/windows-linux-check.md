# For the Linux side: check the `windows-build` branch

The Windows session (2026-12-17) got the game running natively. On the way it changed code that Linux runs too, but
could only type-check it for Linux (`cargo check --target x86_64-unknown-linux-gnu`, tests included, no errors).
**Nothing on this branch has been linked or run on Linux.** State of the Windows build: `docs/plans/windows.md`.

Please do these, in this order. Only the first decides whether the branch can be merged.
1. Run the Linux build: the checks below.
2. One GPU profile, to compare with Windows (a few minutes).
3. Frame dumps, for a byte comparison on Windows.

Write the results at the end of this file. The branch starts at `2b6325d` (main); if main has moved on, the likely
conflicts are in the files under "What changed".

## 1. What changed for Linux, and what to check
Meant to behave exactly as before. `Cargo.lock` and the Linux section of `.cargo/config.toml` are unchanged.

| file | change | what could be wrong |
|---|---|---|
| `gpu/watch.rs` | `on_segv`'s decision (`page_of`, `RETRY`, `recently_opened`) moved to a shared `on_fault(addr) -> bool`; `on_segv` calls it or chains | the order in the signal handler, the thread-local now outside `mod sys` |
| `apu/xma.rs` | `mod trap`: `on_fault` / `on_step` shared, the signal handlers in `trap::sys`; the page opens and closes through `platform::protect` instead of `libc::mprotect` | this one changed most. The trap flag is now cleared after the page is closed, not before. The unused `OLD_SEGV` is gone |
| `gpu/vk/share.rs` (new) | the fd export and import from `present.rs` and `window.rs`; the fields `memory_fd` are now `share` | who owns the fd: an import that succeeds takes it (`mem::forget`), else it's closed on drop |
| `platform/linux.rs`, `debug.rs` | `dladdr` moved to `platform::module_base` | the "host pc is module offset" line of a crash report |
| `apu/mod.rs` | full paths for the SDL audio hint | nothing expected |
| `crates/recomp/tests/semantics.rs` | the path in the generated `Cargo.toml` is written with `{:?}` | nothing expected |

**Checks:**
- **Build:** `nix-shell --run "cargo build --release"`, no warnings.
- **Tests:** `nix-shell --run "cargo test --release"`. 181 expected: the 180 there were, plus
  `trap_tests::every_register_write_is_taken` in `apu/xma.rs`.
  - That test has never run on Linux. It installs the SIGSEGV and SIGTRAP handlers in the test process, where the
    `gpu::watch` tests install theirs, in parallel. If it fails or hangs, look at the chaining between the two
    first; then it may be the test and not the game.
- **Story script** (`throttle_first_race.txt`, 190 s, headless, fresh `--user`), on main and on the branch: menu
  frames 2380-3180 byte-identical. Compare second runs.
- **A race in a window with sound**, 2x or 3x at 21:9:
  - `itc.log` has "registers trapped", "texture write tracking on" and "showing the renderer's present images
    directly";
  - the `[xma]` lines: as many locks as kicks, about 3 register faults per kick, 0 errors;
  - the `[audio]` lines: 187.5 frames/s, 0 underruns;
  - frames/s as on main;
  - `/proc/<pid>/fd` doesn't grow when the resolution is switched a few times (the fd import).
- **Optional:** the portable build (`scripts/steamrt/build.sh`).

**A question about the XMA trap.** While one thread steps its instruction the page is open to all. If a second thread
writes the same register in that moment, one command can be lost. It was like that before the branch; the new test
showed it when eight threads wrote at once, so the test now takes turns. The logs give no sign that the HAL ever does
this. Is it known that only one guest thread at a time touches these registers (a HAL lock)? If so, please write it
down at `mod trap`.

## 2. Why does Windows need more GPU time at 3x?
Same card (RTX 5080), but a race at 3x 21:9 with the 240 limit averages 183-224 frames/s on Windows, GPU-bound. The
log of 2026-12-16 from Linux shows 240 at 3.3 ms a frame.

**Please run this** on Linux and paste the tables of the race (frames 1501 to 3000). The demo race starts by itself at
about 40 s:
```
ITC_NO_AUDIO=1 ITC_GPU_PASSES=500 target/release/itc game --headless --seconds 58 --quiet --user build/u-passes --log-dir build/l-passes
```
`build/u-passes` should be fresh, with `shaders.pack` and this `settings.toml`:
```
resolution = "3x"
vsync = true
frame_limit = "240"
menu_limit = "30"
msaa = "off"
aspect = "21:9"
shadows = "medium"
reflections = "medium"
```

**The same run on Windows:** 5.28, 4.82 and 5.29 ms busy a frame (frames 1501-2000, 2001-2500, 2501-3000), under
0.1 ms idle. Frames 2001-2500:

| ms | share | a frame | work |
|---|---|---|---|
| 2.121 | 44.0% | 5.2 | pass colour pitch 1040 format 0x3 2x (the scene) |
| 0.744 | 15.5% | 1.5 | pass colour pitch 280 format 0x3 4x (the cars' reflection map) |
| 0.279 | 5.8% | 12.0 | pass colour pitch 320 format 0x3 1x |
| 0.236 | 4.9% | 4.0 | resolve from pitch 1040 format 0x3 2x, 4032x1728 |
| 0.215 | 4.5% | 1.0 | pass colour pitch 560 format 0x4 1x (motion vectors) |
| 0.168 | 3.5% | 1.0 | pass depth pitch 1040 format 0x101 2x |
| 0.120 | 2.5% | 3.0 | pass colour pitch 560 format 0x0 1x |
| 0.112 | 2.3% | 1.9 | pass depth pitch 1040 format 0x101 1x |
| 0.094 | 2.0% | 12.0 | resolve from pitch 320 format 0x3 1x, 1008x432 |
| 0.092 | 1.9% | 1.0 | resolve from pitch 1280 format 0x0 1x, 5040x2160 |

The other lines are under 0.09 ms each.

**A guess, not checked:** vertex work, not pixels. The reflection map is tiny and still costs 0.74 ms, and a frame at 1x
still takes 3.1 ms on Windows (2x: 3.7, 3x: 4.3, from the story race, headless). Shaders read vertices straight from
guest memory in RAM, over PCIe, and Windows may map or cache the imported section differently.
- If the passes with many vertices and few pixels (reflection map, depth, motion vectors) are the ones that are faster
  on Linux, that fits.
- If all passes are slower by the same factor, look at clocks and the driver instead. The GPU ran at about 2830 MHz in
  P0 on Windows. Please note the driver version and the clock on Linux (`nvidia-smi`).
- Also useful, if you know it: was anything tried on Linux against reading vertices over PCIe, and what came of it?

## 3. Frame dumps for a byte comparison
From the branch on Linux, the second run of:
```
ITC_FRAME_CLOCK=1 ITC_NO_AUDIO=1 ITC_AUTOPRESS_SEQ=@scripts/autopress/throttle_first_race.txt \
  ITC_DUMP_FRAMES=build/frames-linux:20:2380-3180 \
  target/release/itc game --headless --autopress --seconds 190 --user build/u-dump --log-dir build/l-dump
```
with a fresh `build/u-dump` and `resolution = "1x"`, `aspect = "16:9"`, `msaa = "off"`, `frame_limit = "30"`,
`menu_limit = "30"` in its `settings.toml`. That's 41 frames, about 113 MB. Please pack `build/frames-linux` for the
user to copy over; they don't go in git.

## Results from Linux
2026-12-17, branch at `49edc2a` against main's code. RTX 5080, driver 620.85.02, Ryzen 7 9800X3D.

### 1. The checks: nothing broke on Linux
| check | result |
|---|---|
| build | no warnings |
| tests | 181 of 181, three times; the 114 runtime tests another 60 times, no failure or hang |
| story script, menu frames 2380-3180 | 41 of 41 byte-identical to main, first run against first and second against second |
| story script, log | draws within 0.02% of main (load times vary), 0 skipped, 0 XMA errors, as many faults per kick as main |
| attract race in a window, 3x 21:9 | 240 frames/s, as main; "registers trapped", "texture write tracking on" and "showing the renderer's present images directly" are there |
| sound | 190 frames/s, 0 underruns, as main (SDL's dummy device, hence not 187.5); kicks and locks within 1 per 10 s |
| eight live resolution switches | `/proc/<pid>/fd` stays at 86-88, as main |
| `platform::module_base` | matches `/proc/self/maps` (a throwaway test; no real crash report was made) |
| portable build | builds, glibc 2.30 |

The window was on an invisible Wayland display (`weston --backend=headless`). **Not checked:** a real screen and real
speakers.

**Found on the way, not from this branch:** main crashed once while closing ("pthread_mutex_lock ... assertion failed").
The audio thread was in `SDL_GetAudioStreamQueued` (`queued_frames`, `apu/mod.rs`) after `main_loop` had returned and
dropped the window, and SDL with it (read from the core dump and the code, not tested). The branch has the same code. One of four window runs; only at exit.

**The XMA question: no, there is no common lock.** Only six functions touch the registers (8245C638, 8245D138,
8245D208, 8245D288, 8245D350, 8245D4D0). Their callers (8246B0C8, 8246B1C8, 8246C320) hold a spinlock, but it is the
voice's own (voice + 0x10C), and the voices are spread over two worker threads.
- **Measured** (a throwaway build, one story run): 18,569 faults, 13,799 and 4,690 of them from the two workers. 150
  times one had to wait for the other, and 75 stores landed while the page was open for the other thread.
- **Lost commands:** none seen. Kicks and locks stay within 0.4% of each other and nothing underruns. The counts can't
  rule out a rare loss: it takes the same register, or a store while the handler refills the page.
- **A fix for both systems,** if wanted: let the recompiler emit a direct call for the register accesses of those six
  functions. No page to open, no faults, no window.

### 2. GPU at 3x: Windows is slower where there are many vertices
Same run, twice: 3.42/3.39, 3.28/3.25 and 3.73/3.36 ms busy a frame (frames 1501-2000, 2001-2500, 2501-3000), about
0.8 ms idle. The clock was 2812-2827 MHz in P0, the same as on Windows. Frames 2001-2500, second run:

| Linux ms | Windows ms | Windows / Linux | a frame (Linux) | work |
|---|---|---|---|---|
| 1.279 | 2.121 | 1.66 | 6.0 | pass colour pitch 1040 format 0x3 2x (the scene) |
| 0.391 | 0.744 | 1.90 | 2.0 | pass colour pitch 280 format 0x3 4x (the cars' reflection map) |
| 0.211 | 0.279 | 1.32 | 12.0 | pass colour pitch 320 format 0x3 1x |
| 0.212 | 0.236 | 1.11 | 4.0 | resolve from pitch 1040 format 0x3 2x, 4032x1728 |
| 0.158 | 0.215 | 1.36 | 1.0 | pass colour pitch 560 format 0x4 1x (motion vectors) |
| 0.093 | 0.168 | 1.81 | 1.1 | pass depth pitch 1040 format 0x101 2x |
| 0.072 | 0.120 | 1.67 | 3.7 | pass colour pitch 560 format 0x0 1x |
| 0.065 | 0.112 | 1.72 | 2.3 | pass depth pitch 1040 format 0x101 1x |
| 0.091 | 0.094 | 1.03 | 12.0 | resolve from pitch 320 format 0x3 1x, 1008x432 |
| 0.089 | 0.092 | 1.03 | 1.0 | resolve from pitch 1280 format 0x0 1x, 5040x2160 |

- **The guess fits.** Resolves (no vertices) take the same time. The depth passes and the reflection map (many
  vertices, few pixels) take 1.7-1.9 times as long. So it's not the clock, and not the pixel work.
- **The vertices do come over PCIe:** `nvidia-smi dmon -s pucvt` shows 8-11 GB/s received during the race. The link here
  is PCIe 4.0 x16.
- **Look at this first on Windows,** during a race: `nvidia-smi --query-gpu=pcie.link.gen.current,pcie.link.width.current
  --format=csv`. A link at x8 or 3.0 would explain it by itself. If it is 4.0 x16 as well, the imported section is
  read more slowly than Linux's memory.
- **Tried on Linux against reading vertices over PCIe:** nothing found in the notes. Indices are cached in a buffer of
  their own (`vk/index_cache.rs`, until the game writes the page); vertices aren't. The same idea for vertex ranges, in
  video memory, would help both systems.

### 3. Frame dumps
`private/frames-linux.tar` on the Linux machine (109 MB, 41 frames of 1280x720, not in git): the branch's second run.
SHA-256 `4e9acabc030674a78dbcb4d939c2c2a2222797934f29148b543cc8310bba3460`. They are byte-identical to main's.
