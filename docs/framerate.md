# Frame rates above 30 (running findings)

Goal: Settings › Frame limit 30 / 60 / 120 / 240, where the game *simulates* at that rate at normal
speed (no interpolation). The game steps a fixed amount per frame (notes.md, "Frame rate"), so every
per-frame quantity must be scaled by k = rate / 30. This file lists every site patched or examined, with
the evidence, and the measurements, so someone else can pick the work up from here.

## Status

| rate | how to get it | state |
|---|---|---|
| 30 | default | unchanged: no site is patched; the hook returns at once for every site but the frame tick |
| 60 | overlay Frame limit "60", `frame_limit = "60"`, `ITC_FRAMERATE=60` | experimental: physics right, races render at 60, menus mostly; see Known issues |
| 120, 240 | overlay Frame limit "120"/"240", `frame_limit = "120"`/`"240"`, `ITC_FRAMERATE` | physics right in the attract race (8 s measured) |

**The rate is a limit (2026-12-12).** Above 30 the game runs at normal speed at whatever rate the
machine reaches up to the limit, down to 30 frames/s; below 30 it slows down as on the console.
- **Pacing:** a host limiter (`framerate::pace`, in a hook on the game's post-Swap wait `sub_8258DAA8`)
  holds each frame to at least 1/limit s from the last one. The game's own vblank wait
  (gfx+0x130) is set to 0, so a late frame goes on at once instead of waiting for the next vblank.
  No debt is kept after a late frame.
- **Variable step:** at each frame tick, k is the last frame's measured length,
  k = 1 / (30·dt), clamped to [1, limit/30]. The data words are rewritten when k moves by more than
  0.1%, and the pad repeat when its rounded counts change.
- **Car physics:** the per-car loop rewrites each car's step fields for the current k every frame
  (rule `car`). Two steps share a frame below k = 2 (rules `steps`, `step`).
- **Fixed step:** `ITC_FIXED_STEP=1` and `ITC_FRAME_CLOCK` (tests) keep k = limit/30 and the game's
  vblank wait, byte-identical to before.
- **Stats:** Full stats show "speed 0.83x" (game time over wall time) in place of the target while
  the game runs slow.

The rate can change while the game runs. A new Frame limit, from the overlay or
`ITC_FRAMERATE_SWITCH`, takes effect at the game's next frame tick (82107930, main thread):
- the `[[data]]` words are rewritten from their original values for the new rate;
- the game's vblank wait (gfx+0x130) is set to 2 at 30 and 1 above;
- the vblank thread picks up the new rate at its next tick.

The `[[insn]]` sites read the rate each time they run. D3D's PresentationInterval (device+0x33B8)
is immediate (0x80000000) at every rate and isn't touched. Measured with the race clock (826C2D80)
in the attract race, switched mid-race:
- 30: 1.00x;
- 30 -> 60: 1.00x;
- 60 -> 120: 0.90-0.97x, at 108-120 frames/s;
- 30 -> 240: 0.42-0.50x, at 100-120 frames/s (the renderer can't keep up; before the limiter
  above, which makes this 1.00x);
- 240 -> 30 and 30 -> 60: 1.00x again.

State the game computed before a switch keeps the old scale until it is recomputed (a countdown in
frames, for example), so expect a short glitch at the switch.

**Menu limit** (overlay "Menu limit": 30 / 60, default 30; `menu_limit` in settings.toml;
`ITC_MENU_RATE=30|60` at startup, or `off` for no cap, for tests). Every scene but a race runs at most at that rate, through
the same switch at the frame tick, keyed on the scene id at 826032DC (1 = race, including free roam
on the highway; 2 = the Quest Mode hub and its shops; 3 = movies and loading; 4 = title and main
menu). At 120/240 the menus otherwise navigate too fast, and at 60 the car shop list jumps (Known
issues).
- **The pad's button repeat** (delay +0x114, period +0x118) is set once, by the pad constructor
  (825920E8, r31 = the pad), at the rate of the moment: the game's 9 pads are built at startup, so
  at 240 they hold 160/32 frames. A switch rewrites them in every pad the constructor hook saw
  (checked by vtable, 8206CC00 or its subclass 8206C0C4).
- **Script clock:** once a rate above 30 is chosen, `--autopress`/`--replay` count game time in
  1/240000 s (each game frame at its step: exact at the fixed rates), so a script stays aligned
  across switches and variable frames.
- **Checked** (story, `throttle_first_race.txt`, menus at 30): at 120 and 240 the scenes change at
  the same game frames as at 30 (title 275, hub 1158, movie 2080, race 3163), the script buys the
  RX-8 (the 30 script, which loops in the shop at 60 without the cap), and the race runs at the
  chosen rate; the race scene lasts as long as with no cap (60: 18.6 s both). Free roam after
  Course In is scene 1 (runs at the chosen rate).
- **A race standing still** counts as a menu: once the race world's clock (826C2D80, advanced by
  the world step every frame the race simulates) hasn't moved for 3 frames, the Menu limit applies,
  until it moves again. That covers the pause menu (the clock stops for as long as it's open) and the
  black cuts of the race intro (half a second each). The race behind the pause keeps its 21:9 width
  (that follows the scene, not the rate).
- Not capped: the results overlay and the attract demo while their race runs (scene 1).

## Mechanism (how sites are patched)

- `config/framerate.toml` is the single list of sites.
  - **`[[insn]] addr, rule`:** the recompiler (`crates/recomp`, `Emitter::insn_hooks`) emits
    `abi::insn_hook(ctx, addr)` after that instruction. Only plain instructions can be hooked, and the
    recompiler checks this.
    - The runtime (`crates/runtime/src/game/framerate.rs`) decodes the instruction word from guest
      memory and rescales whatever the instruction set:
      - the immediate of `li`/`addi` or `mulli`;
      - the immediate of `cmpwi`/`cmplwi` (the CR field is recomputed);
      - the value loaded by `lfs`/`lfd`/`lwz`, including the indexed and update forms.
    - With `reg = N` (or `freg = N`) it rescales that register instead. This is used for a function
      argument, with the hook on the function's first plain instruction.
    - Changing the list of `[[insn]]` addresses needs a regenerate (`target/release/itc-recomp
      config/itc.toml`). Only the touched shards rebuild (~8 s).
  - **`[[data]] addr, rule, type, count, stride`:** guest memory is rescaled once at load, before the
    entry, so static initialisers see the patched value. No regenerate is needed.
  - **Rules:**
    - `div`: x/k
    - `div2`: x/k²
    - `mul`: x·k
    - `pow`: x^(1/k)
    - `lerp`: 1-(1-x)^(1/k)
    - `interval`: 1 above 30
    - `steps`: x below k = 2, x/2 from 2 up (the car physics steps per frame)
    - `step` / `step_mul`: x·2/(k·steps) and x·k·steps/2 (the car physics step, see below): steps
      times the step is the frame, any k ≥ 1
    - `car`: r3 is a car; its step fields are rewritten for k (no rescale of the instruction)
    - `frame`: no rescale; marks the game's frame tick
    - `flipbook`: (x+1)·k−1, a flipbook entry's length (a cycle is length + 1 frames); an unstarted
      entry's tick 255 becomes 255·k first (see the race sites)

    Integers round to nearest, and a non-zero value stays non-zero.
- At 30 nothing is patched and no hook is installed: the generated calls go to an empty default. The
  exception is a debug tool (probe, write watch, frame scan) that wants the frame tick.
- **Pacing:** above 30 the vblank thread runs at `rate` Hz (60 Hz at 30). With the limiter (the
  default above 30) the game's vblank wait is 0 and `pace` holds the frames; with a fixed step the
  presentation interval patch makes a frame one vblank. `ITC_VBLANK_HZ` still overrides the vblank
  rate (debug).
- **Scripts:** `--autopress` and `--record`/`--replay` count frames at 30 frames/s whatever the rate
  (`framerate::script_frame`). Above 30 this is game frames × 30 / rate.
  - Movies (scene 3 at 826032DC) count the vblanks that go by instead, because they play at their own
    30 frames/s on wall time at any rate.
  - `ITC_AUTOPRESS_RAW=1` counts presented frames instead.

## Tools (debug)

- **`ITC_FRAME_PROBE=path,...` (+ `ITC_FRAME_PROBE_FILE`):** one CSV line per game frame, taken at the
  scene manager's frame tick on the main thread (a consistent point).
  - Columns: frame, game time (frame / rate), wall time, presented frames, script frame, then the values.
  - Value formats: `:x` hex, `:i` int, default float.
  - Paths are as for ITC_PEEK (`826C2E34*100#3`).
- **`ITC_WATCH_WRITE=path[:len][@frame],...`** (up to 8):
  - From that game frame, the host page of each address is read-only.
  - A write into [addr, addr+len) records the host pc and the guest back chain (lr and 3 return
    addresses), as `#n ADDR: pc xCount < chain`.
  - Logged every 5 s.
- **`ITC_FRAME_SCAN=frame:count[:file]`:** finds per-frame state.
  - From that game frame it compares .data/.bss and every user/virtual heap allocation, frame to frame.
  - It keeps:
    - integers that move by a constant ±1..4;
    - floats with a constant delta;
    - millisecond clocks (+33/34).
  - With count 2, it lists every word that moved by such a step in that one frame.
- **Finding what times a texture** (the flipbook below was found this way):
  - `ITC_TEX_TRACE=base,...` (hex): per frame, which of those texture bases draws fetched (renderer
    side). `ITC_TEX_MEMO=0` too, or a texture used earlier in the frame is skipped.
  - `ITC_FETCH_TRACE=base,...`: when D3D flushes a fetch constant with one of those bases, the slot and
    guest back chain; for the first 6 also the texture object on the slot (device + 0x3000 + 4·slot)
    and the words pointing at it.
  - `ITC_FETCH_TRACE_RING=lo-hi`: at the first hit, for 3 frames, the code that stores a pointer within
    16 texture objects of it into that range (the draw-record ring is about 40100000-40700000). This is
    the write watch's range mode (`watch_write::arm_range`): every store into the range faults, and
    only stores leaving a word in the value range are recorded.
- **`ITC_FIND=frame[-last/step]:value[/mask],...` or `lo-hi`:** at those game frames, every writable
  word (scan ranges and physical allocations) with that value, then two levels of words pointing into
  the 0x100 bytes before each hit. The heap layout differs run to run, so addresses only hold within
  one run.
- **`ITC_PERIOD_SCAN=from:count:period[:file]`:** over count frames, the words whose values repeat with
  that period (and change); period 0 writes every changing word with its values, for offline matching
  against a known per-frame sequence.
- **`ITC_DUMP_NO_IMAGES=1`** (with `ITC_DUMP_RESOLVES`): the draw trace lines without the images.
- **`ITC_FRAMERATE_SKIP=addr,...`:** leaves those `[[insn]]` sites alone (bisecting).
- **`ITC_FRAMERATE_SWITCH=rate@frame,...`:** changes the rate once that many frames have been
  presented, as the overlay does (testing live changes).
- **`build/fr/*` (scratch, not committed):**
  - `dis.txt`: disassembly from the generated comments.
  - `xrefs.py`: lis/addi constant-address references.
  - `show.py ADDR [func|N]`, `refs_to.py`, `consts.py`.
  - `run.sh NAME RATE SECONDS [args]`.
  - `cmp.py A B`: car-0 trajectory by game time since the race start, plus path deviation.
  - `sheet.py`: frame contact sheets.

## Patched sites

### Pacing and frame tick
| site | what | rule |
|---|---|---|
| 820923D4 `li r6,2` (sub_82092358, app init) | presentation interval passed to 8258D568: the game's vblank wait threshold gfx+0x130 (8258DAA8) | interval |
| 82107930 `addi r10,r10,1` (sub_82107910, scene manager) | frame counter 826C5B90; the probe/scan/script clock tick | frame |

D3D's own throttle (822A0718) is inactive: device+0x33B8 (D3DRS_PRESENTINTERVAL) stays 0x80000000
(IMMEDIATE) for the whole run (ITC_PEEK on 40024EB8), so only the game's own wait paces.

### Car physics (the central point)
- **The per-frame loop:** `sub_820C3020` is called per car, per frame, from 821714D8 < 82174BC0 (the race
  step). It runs **2 physics steps** per frame (`li r29,2` at **820C3060**). Each step calls:
  - 820BFD30: reads the car's input struct *(826C5B30 + 4·i), with dt 1/60 from 82601838;
  - 820B6498: the step itself;
  - 820C1D78.
- **The step's constants:** 820B6498 runs car+0x940 = 10 substeps of car+0x93C = 1/600. The car also
  holds car+0x930 = 1/60 and car+0x934/0x938 = 60.0. The car init sub_820B0EE8 sets all of them at
  820B10C4..1134.
- **After the steps:** 820C23E8 runs once per frame (the odometer etc.).
- **At 60:** `li r29,2` becomes 1 (rule div). Each frame runs one of the same 1/60 steps, so the physics
  is step for step what it is at 30.
- **At 120/240:** a frame is shorter than a step, so the step shrinks to the frame. The steps per frame
  stay 1. The 10 substeps stay, so a substep is a tenth of the step.
- **Between 30 and 60** (the variable step): two steps share the frame, each shorter than 1/60.
- **The car's fields** are set once by its init, so the per-car loop (820C3030) rewrites them for the
  current k every frame. Before, a rate change mid-race left existing cars at the old step.

| site | what | rule |
|---|---|---|
| 820C3060 `li r29,2` | physics steps per frame | steps (2 below k = 2, else 1) |
| 820C3030 `mr r31,r3` (entry of sub_820C3020, r3 = car) | car+0x930/0x934/0x938/0x93C for k, per frame | car |
| 820B10DC `lfs 1/60` (820029E8) | car+0x930 step dt | step |
| 820B1104 `lfs 60.0` (82002978) | car+0x934/0x938 (1/dt) | step_mul |
| 820B112C `lfs 1/600` (820029E4) | car+0x93C substep dt | step |
| 82601838 (.data 1/60) | dt passed per step: 820BFD60 (input), 820C011C (820B62E8), 820C3098; no other readers (the other `0x1838(r)` users have other bases) | step (data) |

### Physics world (collisions)
| site | what | rule |
|---|---|---|
| 8260327C (.data 1/30) | sub_820FF050 → world step 820B92C8(dt) → contact solver 820B87B0 (clock 826C2D80, last dt 826C2D84) | div (data) |
| 820B90B8 `lfs 1/30` (820029EC) | sub_820B8D30 (world init): world+4 default dt | div |

The world dt has **no effect on the car trajectory** (bit-identical car positions with and without, in
the scripted first race); it times contacts.

### Race, per-frame quantities
| site | what | rule |
|---|---|---|
| 820C0158 `lfs 1/30` | sub_820C0150: speed (car+0x30) × 1/30 = metres per frame (finish-time interpolation, ...) | div |
| 820C25E8 `lfs 1/30` | sub_820C23E8: odometer += speed × 1/30 × 0.001 | div |
| 821631A4 `lfs 1/30` (826193A4) | sub_82163140: the finish time's sub-frame part (1 − remaining / m per frame) × 1/30 × 1000 ms | div |
| 8261710C (.data 1/30) | ×1/30 in sub_82127200/82127300/82127480/821279E8/82127B90 (angle/vector rates → per-frame steps, under the race-level update), and the unused global 826C5D58 (initialiser 825D9888) | div (data) |
| 82617730 (.data 1/30) | sub_82145CA8 (per car of the race manager 826D82F4): 1/30 × 1/3.6 / length × speed, the track fraction per frame | div (data) |

### Race, flipbook textures
| site | what | rule |
|---|---|---|
| 82146AC0 `lwz r11,0xC(r3)` | sub_82146AC0, one flipbook entry {count, frame +4, tick +8, length +0xC, starts +0x10+4i, then (?, texture id) pairs}: the tick goes up 1 a frame, the frame moves on at the next start, both reset once the tick is past the length. Called for every entry of the track's table (scene+0x424) by sub_82146B20, once a frame from sub_820F6068. Lookups: sub_82146B80 (scene+0x1B4) → texture id → sub_82597118, in the draw setup sub_82146BD0 and sub_82148658. The race intro's blinking no-entry signs are a 16-frame, 1-frame-each entry (8x too fast at 240 before). Entries start unstarted (frame 255, tick 255) and the first step resets them when 255 > length; with only the length scaled, a long entry stayed at frame 255 and the lookup returned null (a crash at race start at 240) | flipbook |
| 82146AFC `lwzx r10,r10,r3` | the same: the next frame's start | mul |

### Menus, UI, input
| site | what | rule |
|---|---|---|
| 825920E8 `li r9,20` / 825920EC `li r8,4` | sub_825920D0 (pad object ctor): button repeat delay +0x114 and period +0x118. A held button's counter (+0x11C+4i, sub_82592188) fires at 1, at the delay, then every period (sub_82592548) | mul |
| 8211D4F4 `lfs f30,2.0` (820021E8) | sub_8211D2F8 (vtable 8207A9B0, animation controller update): animation time +0x14 += 2.0 a frame (the title/menu animations) | div |
| 8209D040 (entry of sub_8209D038) | fade in over r3 frames: 826A50DC/E0 count down, alpha 826A50D4 = 255 × left / total (sub_8209D130, from the scene manager). 79 callers | mul, reg 3 |
| 8209D0D0 (entry of sub_8209D0C8) | fade out over r3 frames (826A50E4/E8, 826A50AC) | mul, reg 3 |
| 82222330 `cmpwi r10,0x258` | sub_822221A0 (title update): 600 idle frames (82814E34→+0x24) start the attract race | mul |

## Examined and rejected / not needed
- **The 229 copies of 1/30 (0x3D088889):** almost all are per-TU `static const float` copies of a header
  constant in .data, and they are unreferenced.
  - The 14 static initialisers 825D94C8..825D9978 compute 9.8·(1/30)² into 826C5B54..826C5D78; **none of
    those globals is ever read**.
  - Only 38 copies have code references.
  - The `addi` references (82602854/920/990/A1C, 82616C84, 82636284, 82637BA8/C0C/C58, 82638140) are
    loop-end pointers into tables that happen to sit at those addresses, not uses of 1/30.
- **8296BD2C** (the game's never-reset vblank twin counter): only written.
- **Message queue counters:** 400CA99C (+2 a frame) and 0014E114 (+1 a frame) are the dispatcher
  821062E8's ring counters (+0x258/+0x25C, 50 slots). They are not timers.
- **8260185C:** decremented once per frame by the scene manager (82107A2C). No reader found that times
  anything.
- **8212E660** (counter +0x7100, 1/600 = 820029E4 × f1): a sample/shake accumulator. It only checks
  > 2 samples, so it was left alone.
- **The boot logos:** the Ubisoft logo is a movie (UBI_LOGO.wmv, wall time). The Genki logo and the
  disclaimer reach the title at the same wall time at 30 and 60 (scene 4 at 9.3 s in both runs).

## Open sites (found, not yet patched)
- 820029EC (.rdata 1/30), the remaining references:
  - 820B1854: sub_820B1790, car+0x958 counts frames (up to 30) while a speed ratio is over 0.5 and
    over 30. The factor 1 − n/30 scales car+0x11C. Candidates: the `li r11,0x1E` at 820B182C (mul), the
    compare (mul) and the 1/30 (div).
  - 8210D9F8: `lbz +8 ×10 ×1/30`, frames → tenths of a second.
  - 8210EFA8: +0x3C −= f29 per frame, × 1/30.
  - 8211F590 (+`li r29,0x1E`, `divw` by 30): something every 30 frames.
  - 8212A5A8.
- **Race state found by write watch** (attract race), not yet classified:
  - 4C0A07C4: float += 1/30 per frame, written by 8212B748+0x48 (< 82126220 < 8215DEA0) and 8212B4A8.
    Particle/skid ages, 0.6-0.7 s; other copies at 4C0A01F4.. and 4C0B01F4...
  - 431008A4: written by 821724F8+0x1a8 (< 82172E60 < 82174BC0).
  - 4309ECE0: written by 82169030+0x1c4.
- **The race start offset** (below, +0.38 s at 60, +0.7 s at 120): the countdown and the start sequence
  have not been looked at.
- **The car shop list** (Known issues).

## Measurements

**Attract race**, car 0 (*(826C2E34) + 0x100 position, +0x30 speed m/s), aligned at the first motion
(`build/fr/cmp.py`):

| run | result |
|---|---|
| 30 vs 30 | identical paths (the race starts ±2 frames apart from run to run: the boot movie runs on wall time) |
| 60, pacing only | game runs 2x: position at game time t = the 30 run's at 2t |
| 60 + physics world dt | identical to pacing only (world dt doesn't move the car) |
| 60, all sites (a421d77+) | same path: nearest-point deviation 0.05-0.4 m over 16 s (1.3 m at 16 s); constant time offset +0.37 s (+0.48 in the first second) |
| 120, all sites | same path: deviation 0.04-0.6 m over the 8 game seconds measured; offset +0.55-0.7 s |

The offsets are constant after the first seconds: B launches slightly slower (speed at 2 s 31.4 vs
34.6 m/s) and is identical afterwards.

**Frame rate actually reached** (headless, this machine):
- Menus/title: 60.0 frames/s at 60.
- Boot logos: ~31 frames/s at 60 (the movie paces).
- **The race: 60 frames/s at 60** since the renderer work of 2026-12-03 (notes.md, "Renderer
  performance"; before it 30, with draws 12.5-18.7 ms of CP time, 3.8-6.4 ms of it texture hashing).
  Attract race: 1501 frames at 16.7 ms (p99 16.9, none over 22 ms), CP busy 6.4 ms and GPU 7.5 ms a
  frame. First story race (`scripts/autopress/throttle_first_race_60.txt`): 1070 frames, mean 16.70 ms,
  2 dropped; `ITC_FRAME_PROBE` game time over wall time 0.999 over 1000 race frames (16.67 game s in
  16.68 wall s), so **the race runs at normal speed**. Because the game steps per frame, a race that
  can't reach the rate still runs in slow motion. At 120 the race doesn't reach 120 (not measured
  again).

**Menu flow, scripted** (`scripts/autopress/throttle_first_race.txt`, script clock at 30):
- 30: reaches the race as before.
- 60: title, profile, Quest Mode, New Game and the shop open in the same order. In the car shop one
  Down press moves the cursor ~5 rows when the button is released (Known issues), so the script buys
  the wrong car and loops in the shop. `scripts/autopress/throttle_first_race_60.txt` holds Down for
  the whole step (`D!`): it buys another car than the RX-8, but reaches the first race and finishes it.

**Headroom: the race at 480** (2026-12-17, a test only). 480 isn't a setting. A scratch build had 480 added to
`RATES` (`game/framerate.rs`) and ran with `ITC_FRAMERATE=480`. The game at 480 wasn't checked (physics, timers,
animations): these numbers are about speed alone. Demo race, 21:9, MSAA off, medium shadows and reflections,
headless; RTX 5080 (driver 620.85.02), Ryzen 7 9800X3D. The race's frames from 300 after its start to its end,
about 1,700 a run: the demo race lasts about 2,000 frames at any rate (8.6 s at 240, 4.9 s at 480). One run each.

| resolution | vertex cache | frames/s | frames over 3.1 ms | GPU ms a frame (median) | CP ms a frame (median) | PCIe received, highest |
|---|---|---|---|---|---|---|
| 1x | off | 432 | 11.9% | 2.00 | 1.30 | 19.8 GB/s |
| 1x | on | 473 | 1.5% | 1.40 | 1.70 | 1.2 GB/s |
| 2x | off | 356 | 29.4% | 2.90 | 1.30 | 16.5 GB/s |
| 2x | on | 470 | 1.8% | 1.70 | 1.50 | 1.2 GB/s |
| 3x | off | 294 | 71.8% | 3.30 | 1.20 | 13.5 GB/s |
| 3x | on | 391 | 18.4% | 2.40 | 1.50 | 1.1 GB/s |

- 480 leaves 2.08 ms a frame. With the vertex cache, 1x and 2x come close to it. At 3x the GPU needs 2.4 ms.
- The CP thread (the D3D records to Vulkan) stays under 2.08 ms in every run.

## Known issues (60)
- **Battle races end early above 30:** the first story race (an SP battle) lasts 23 s at 30,
  18.6 s at 60 and 10.3 s at 120, with or without the menu limit: the battle gauge (or something
  it reads) still moves per frame. Not found yet.
- **Race speed:** fixed: the race renders at 60 (above), and with the limiter a slow frame no longer
  costs a whole vblank or slows the game (see Status).
- **Car shop list:** one Down moves the cursor once while held, then jumps ~5 rows on release
  (frames 2376-2396 of the scripted run). It isn't the pad repeat: the same happens with the repeat
  sites skipped. Not found yet. Nothing in the frame scans moves at a constant step during it, except
  the +1.0 animation times.
- **Start offset:** a constant +0.37 s offset at the race start (above).
- **Menu animations:** only the animation controller's 2.0 step is scaled. Other UI timers may still
  run 2x (not measured one by one).
- **Not examined:** audio sync and input latency at 60.
