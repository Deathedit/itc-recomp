# Frame rates above 30 (running findings)

Goal: Settings › Frame limit 30 / 60 / 120 / 240, where the game *simulates* at that rate at normal
speed (no interpolation). The game steps a fixed amount per frame (notes.md, "Frame rate"), so every
per-frame quantity must be scaled by k = rate / 30. This file lists every site patched or examined, with
the evidence, and the measurements. A successor should be able to continue from here.

## Mechanism (how sites are patched)

- `config/framerate.toml` is the single list of sites.
  - `[[insn]] addr, rule`: the recompiler (`crates/recomp`, `Emitter::insn_hooks`) emits
    `abi::insn_hook(ctx, addr)` after that instruction (plain instructions only; the recompiler checks).
    The runtime (`crates/runtime/src/game/framerate.rs`) decodes the instruction word from guest memory
    and rescales what it set: `li`/`addi` immediate, `mulli` immediate, `cmpwi`/`cmplwi` immediate (the CR
    field is recomputed), the value an `lfs`/`lfd`/`lwz` (and indexed/update forms) loaded.
    Changing the list of `[[insn]]` addresses needs a regenerate (`target/release/itc-recomp
    config/itc.toml`), only the touched shards rebuild (~8 s).
  - `[[data]] addr, rule, type, count, stride`: guest memory rescaled once at load, before the entry
    (so static initialisers see the patched value). No regenerate.
  - Rules: `div` x/k, `div2` x/k², `mul` x·k, `pow` x^(1/k), `lerp` 1-(1-x)^(1/k), `interval` (1 above
    30), `frame` (no rescale: the game's frame tick, used by the probe). Integers round to nearest and a
    non-zero value stays non-zero.
- At 30 nothing is patched and no hook is installed (the generated calls go to an empty default), unless
  a debug tool (probe, write watch) wants the frame tick.
- Rate: `ITC_FRAMERATE=30|60|120|240` or `frame_limit` in `<user>/settings.toml`; read once at startup.
- Pacing: the vblank thread runs at `rate` Hz above 30 (60 Hz at 30), and the presentation interval patch
  makes a frame one vblank. `ITC_VBLANK_HZ` still overrides the vblank rate (debug).
- Scripts: `--autopress` and `--record`/`--replay` count frames at 30 frames/s whatever the rate
  (presented frames × 30 / rate), so the same script works at every rate once the game is scaled.
  `ITC_AUTOPRESS_RAW=1` counts presented frames (useful while menus are not scaled yet: the menus then
  behave frame for frame as at 30).

## Tools (debug)

- `ITC_FRAME_PROBE=path,...` (+ `ITC_FRAME_PROBE_FILE`): one CSV line per game frame, taken at the scene
  manager's frame tick on the main thread (a consistent point): frame, game time (frame / rate), wall
  time, values (`:x` hex, `:i` int, default float). Paths as ITC_PEEK (`826C2E34*100#3`).
- `ITC_WATCH_WRITE=path[:len][@frame]`: from that game frame, the host page of the address is read-only;
  writes into [addr, addr+len) record the host pc and the guest back chain (lr and 3 return addresses).
  Logged every 5 s. Found the car position and input writers below in one run each.
- `build/fr/*` (scratch, not committed): `dis.txt` (disassembly from the generated comments),
  `xrefs.py` (lis/addi constant-address references, plus `*(global)+off` dereferences), `show.py ADDR
  [func]`, `refs_to.py`, `consts.py WORD`, `run.sh NAME RATE SECONDS [args]`, `cmp.py A B` (car-0
  trajectory by game time since the race start + path deviation), `sheet.py` (frame contact sheets).

## Central points

### Pacing
| site | what | rule |
|---|---|---|
| 820923D4 `li r6,2` (sub_82092358, app init) | presentation interval passed to 8258D568: the game's vblank wait threshold gfx+0x130 (8258DAA8) | interval |

D3D's own throttle (822A0718) is inactive: device+0x33B8 (D3DRS_PRESENTINTERVAL) stays 0x80000000
(IMMEDIATE) for the whole run (ITC_PEEK on 40024EB8), so only the game's own wait paces.

### Car physics: steps per frame (the big one)
- `sub_820C3020` (per car, per frame; from 821714D8 < 82174BC0, the race step) runs **2 physics steps**
  per frame (`li r29,2` at **820C3060**): per step 820BFD30 (reads the car's input struct
  *(826C5B30 + 4·i), dt 1/60 from 82601838), 820B6498 (the step: car+0x940 = 10 substeps of
  car+0x93C = 1/600, car+0x930 = 1/60, car+0x934/0x938 = 60.0, set by the car init at 820B10C4..1134),
  820C1D78. Then 820C23E8 (odometer etc., 1/30 from 820029EC).
- At 60: `li r29,2` → 1 (rule div). Each frame runs one of the same 1/60 steps, so the physics is
  step-for-step what it is at 30.
- 120/240 need half/quarter steps: car+0x930 (step dt), car+0x940 (substeps), car+0x934/938 (1/dt), and
  the 1/60 constants read per step (82601838 in 820BFD30 and 820C3098). Not done yet.

### Physics world (collisions)
- 8260327C (.data 1/30, a per-TU `static float`) → sub_820FF050 → world step 820B92C8(dt) → contact
  solver 820B87B0 (clock 826C2D80, last dt 826C2D84). Rule div. **No effect on the car trajectory**
  (bit-identical car positions with and without, in the scripted first race); it times contacts.

## Examined and rejected / not needed
- The 229 copies of 1/30 (0x3D088889): almost all are per-TU `static const float` copies of a header
  constant in .data, unreferenced. The 14 static initialisers 825D94C8..825D9978 compute
  9.8·(1/30)² into 826C5B54..826C5D78; **none of those globals is ever read**. Only 38 copies have code
  references (list in "Open sites").
- 8296BD2C (the game's never-reset vblank twin counter): written only.

## Open sites (found, not yet patched)
- 820029EC (.rdata 1/30, 8 refs): 820B1854 (a 30-frame fade counter at +0x958, `li r11,0x1E` 820B182C),
  820B90B8 (stores 1/30 into the physics world +4), 820C0158 (speed × 1/30: m per frame), 820C25E8
  (odometer += speed·dt·0.001), 8210D9F8 (frames → seconds), 8210EFA8, 8211F590 (+`li r29,0x1E`,
  `divw` by 30: something every 30 frames), 8212A5A8.
- 8261710C (5 refs in 82127xxx), 82617730 (82145CF8), 826193A4 (821631A4: race time display, frames →
  ms), 82602854/920/990/A1C, 82616C84, 82636284, 82637BA8/C0C/C58, 82638140 (addi: struct bases).
- Race time is stored packed (min/sec/frame, frame field 6 bits at bits 22-27?) — see 821631A4.

## Measurements

Attract race, car 0 (*(826C2E34) + 0x100 position, +0x30 speed m/s), aligned at the first motion:

| run | result |
|---|---|
| 30 vs 30 | bit-identical (deterministic) |
| 60, pacing only | game runs 2x: position at game time t = the 30 run's at 2t |
| 60 + physics world dt | identical to pacing only (world dt doesn't move the car) |
| 60 + steps per frame | same path: nearest-point deviation 0.1-2 m over 26 s; time offset +0.38 s at the start, drifting to +0.8 s |

Frame rate: menus reach 60.0 frames/s; the race renders at 30 (frame time > 16.7 ms, vblank-quantised).
The renderer's per-frame log shows ~12 ms of draws, 4.1 ms of it texture hashing.
