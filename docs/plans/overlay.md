# The runtime overlay: design mapped to code

The approved design is the "Runtime Overlay Design" artifact (interactive preview, scaling page,
implementation spec, the three components at 1080p). Decisions on top of it: **F1 only** opens the
panel (no F2; stats are switched Off / Compact / Full in Settings › Show stats), **Back+Start held
0.5 s** on a pad, header "RUNTIME 0.1-dev", the stats footer shows the renderer device's real Vulkan version and the
internal resolution > the window's (the size of the frame presented: "5160x2160 > 3440x1440" in a race at 3x
21:9 in a 3440x1440 window; menus, intros and movies stay 16:9, so 3840x2160 there).

Code: `crates/runtime/src/overlay/` (all of it new), the XDBF parser in `crates/xex/src/xdbf.rs`,
small marked hooks elsewhere (`// overlay hook`).

## Modules

| file | what |
|---|---|
| `mod.rs` | global state (one mutex), `ITC_OVERLAY` / `ITC_OVERLAY_SIZE` / `ITC_UNLOCK_ACHIEVEMENT`, build per frame, input (keys, mouse, pad), the pad filter, dump compositing, the per-frame cost log |
| `layout.rs` | the spec's scale rule and anchors; unit tests at 3440x1440, 1920x1080, 1280x800 (+ 2560x1440, 4K, 720p) |
| `draw.rs` | `DrawList` of axis-aligned quads (pixel rect, atlas UV rect, premultiplied colour per side), clip stack, the RGBA8 1024² atlas (shelf packer, dirty rows, emptied when full or on a scale change) |
| `paint.rs` | primitives: fill, rounded fill (disc quadrants), 1 px borders and rounded borders (ring quadrants), horizontal ramp, text, icons, images |
| `text.rs` | the embedded fonts (ab_glyph), glyph cache at the final pixel size, kerning, CSS line-box baselines, ellipsis, word wrap |
| `icons.rs` | the design's SVG line icons (gauge, close, sliders, trophy, lock, chevron) as polylines, rasterised by distance to the stroke |
| `ui.rs` | the three components: stats (compact / expanded), right panel (header, tabs, Settings, Achievements, footer hints, scrollbar), scrim, toast with its motion |
| `stats.rs` | where the numbers come from, 500 ms averages, 55-frame graph history |
| `settings.rs` | `Settings` ↔ `<user>/settings.toml` |
| `achievements.rs` | XDBF → list (PNG icons decoded), unlocks per profile, the toast queue and easing |
| `raster.rs` | the draw list on the CPU (frame dumps): same quads, nearest sampling, premultiplied over |
| `vk.rs` | `OverlayRenderer` (render pass over the swapchain image, WGSL → naga → SPIR-V pipeline, atlas upload), `GpuTimer`, `renderer_frame` (counters, VRAM, API version), `WindowDump` (`ITC_DUMP_WINDOW`) |

## Spec → code

- **Scale** `s = clamp(H/1080, 1.0, 1.2) × uiScale` (Auto = 1.0, or 1.5 above 1800 lines);
  `px = round(base × s)`; hairlines 1 px: `Layout::{scale, px}`. A scale change empties the atlas so
  glyphs and icons are rasterised again at the new pixel sizes.
- **Anchors**: stats in a corner at the margin (Settings › Stats corner moves it), panel right edge −
  margin, vertically centred, height `min(720, H/s − 32)`; toast centred, bottom 56 above the
  screen's. Nothing takes a width from W. Anchored to the swapchain, not the game image, so on 21:9
  the panels sit over the pillarbox bars. `Layout::{stats, panel, toast}`.
- **Default stats variant**: compact under 900 lines, else expanded (`Layout::default_stats`), used by
  `ITC_OVERLAY=stats` without a variant. Settings › Show stats defaults to Off.
- **Type scale / colour tokens / spacing**: constants and literal base sizes in `ui.rs`, taken from
  the component HTML (padding 10/12 and 16, rows 40, header 48, tabs 40, footer 36, controls 26,
  toggle 40×22, icon slot 40 / toast icon 44, radius 4 / 3 / round).
- **Primitives**: rounded fills and borders come from anti-aliased disc and ring quadrants in the
  atlas (the spec's "SDF, square corners acceptable" — corners are round). Text from glyphs
  rasterised at the final pixel size; icons at their final size (16/18/20/22/12 base px × s).
  Graph = 55 rects with 1 px gaps (3 px bars at s = 1; 4 px pitch kept at 1.2 so the 55 fit),
  meters = track + fill, scrim = one quad with a horizontal ramp (black 0 → .55 from 35 % of W).
  Premultiplied alpha; order scrim, stats, panel, toast.
- **Stats behaviour**: values refresh every 500 ms (`stats::Sampler::tick`), the graph adds a bar per
  game frame. The game runs at **30 fps** (it swaps every second vblank), so the target is 30 / 33.3 ms
  instead of the mock's 60 / 16.7: the graph spans 0 to 66.7 ms with the target line at 33.3, bars
  over 40 ms (1.2 × target, as 20 ms is for 16.7) are warn, FPS text is white ≥ 95 % of 30, warn below,
  bad under 50 %. Meters: accent < 70 %, warn 70–89 %, bad ≥ 90 %.
- **Panel input**: F1 / Back+Start 0.5 s toggle; ↑↓ / d-pad move focus, ←→ change, Enter / Space / A
  activate (toggle, next option, next filter), Q / E / LB / RB switch tabs, Esc / B close; the mouse
  hit-tests the same rounded rects that are drawn (`PanelOut::hits`), the wheel scrolls. Focused row:
  1 px inset accent (.55) outline over an 8 % accent fill. Content scrolls (4 px scrollbar) and
  follows the focus. Footer hints switch to pad glyphs after pad input.
- **Toast timing** (`achievements::ToastQueue`, tests in `achievements.rs`): in 280 ms (rise 20 and
  0.96 → 1 on cubic-bezier(0.2, 0.8, 0.2, 1), 200 ms fade), ring pulse 700 ms (0.7 → 1.6, fading),
  hold 4500 ms with the 2 px gold bar draining, out 400 ms (fade, sink 8, ease-in); FIFO with a
  250 ms gap; hold 2500 ms when more than three are waiting. Toasts draw above the panel and scrim.
  The motion is applied to the toast's quads (`DrawList::transform_from`).

## Settings (`<user>/settings.toml`)

| row | wired to |
|---|---|
| Window | Windowed (default) / Borderless: SDL's desktop full screen (the display at the desktop's resolution, no mode change), live; Alt+Enter and F11 switch it too. `window = "borderless"`. Checked on Linux (notes.md, Overlay) |
| Resolution | 1x/2x/3x/4x: the renderer's internal scale, live (`ITC_RES_SCALE`) |
| VSync | the window's present mode: FIFO, or mailbox / immediate when off (swapchain recreated) |
| Frame limit | 30 / 60 / 120 / 240: races run up to that rate at normal speed (a limit: below it the step follows the frames, down to 30); docs/framerate.md. `ITC_FIXED_STEP=1` keeps the old fixed step; `ITC_VBLANK_HZ` is a debug fast-forward |
| MSAA | Off (1x) / Game (2X/4X, default): `gpu::vk::set_msaa_setting`, applied live at the next frame boundary (`Renderer::switch_msaa`: MSAA targets recreated, contents moved as EDRAM words, ~2 ms); `ITC_MSAA` (0 = 1x, else game) overrides; notes "MSAA setting" |
| Aspect ratio | 16:9 (default) / 21:9: gameplay only (races, free roam) fills the window up to 2.4:1; menus and the HUD stay 16:9. `gpu::vk::set_aspect_setting`, applied at the next frame boundary; `ITC_ASPECT` overrides; gpu-renderer "21:9 gameplay" |
| Shadows | Low / Medium / High (default): the shadow maps' render targets (1024x1024 depth and colour, the 512x512 pair) at 1x, at most 2x, or at the resolution. `gpu::vk::set_detail_settings`, applied at the next frame boundary (the targets are dropped and made again); `ITC_SHADOWS=low\|medium\|high` overrides; notes "Shadows and Reflections settings" |
| Reflections | Low / Medium / High (default): the cars' 256x256 reflection map, as Shadows; `ITC_REFLECTIONS` overrides |
| UI scale | `uiScale` |
| Show stats | Off / Compact / Full |
| Stats corner | the stats anchor |
| Master volume | `apu::set_master_volume` (the output gain) |
| Music, Effects | `apu::set_category_volume` (XAudio's voice categories 1 and 0; the game reads them back via the change mask) |
| Controller mapping, Keyboard bindings | SOON, as in the design |

`ITC_VOLUME*` set in the environment override the stored volumes at startup. Checked 2026-12-17 from the mix: Music at 0
silences the title music, Effects at 0 the intro's sounds, Master scales the output; the game polls the change mask
every audio frame, so a change applies at once.

## Achievements

- List: the XEX resource named after the title id (`555307EE`) is an XDBF blob. Namespace 1 holds
  the metadata (`XACH` rows of 0x24 bytes: id, name/description/unachieved string ids, image id,
  gamerscore, flags; bit 3 of flags = shown before it's earned), namespace 2 the PNG images,
  namespace 3 the string tables per locale (`XSTR`). **27 achievements, 1000 gamerscore**: 15 rivals
  (Bloodhound … King Speed, "???"; 8 of them secret), 8 time attacks, 4 Xbox Live wins.
- Unlocks: the game has no XamUserWriteAchievements import; XAPILIB's XUserWriteAchievements sends
  XGI message **0xB0008** through `XMsgStartIORequest(0xFB, …)` with `{count, XUSER_ACHIEVEMENT*}`
  (`{user index, id}` each). The wrapper is sub_82294E58, called only from sub_82290A30. `xam.rs`
  hands each id to `overlay::unlock_achievement`. (0xB0025, once taken for this, is XSessionWriteStats.)
- Rival achievements are also read from the save whenever the game loads or writes it
  (`game/save_achievements.rs`, notes.md "Rivals from the save"): earned before, they show without toasts.
- Persisted in `<user>/achievements/<XUID:016X>.toml` (`[[unlocked]] id, name, time`).
- The list shows the real 64x64 icon (resampled to the slot) once unlocked, a lock before, "?" for
  secret ones ("Hidden achievement / Keep racing to reveal this one."); descriptions are the
  "how to earn" text until unlocked, then the earned text.
- `ITC_UNLOCK_ACHIEVEMENT=2,5@900` unlocks ids at a presented frame (default 300) for testing.

## Rendering paths

- Window: `gpu/window.rs` blits the game frame, then `OverlayRenderer::record` builds the list and,
  if anything shows, records the atlas upload (dirty rows), a render pass (load, initial
  TRANSFER_DST, final PRESENT_SRC) with one indexed draw; otherwise the window's own barrier to
  PRESENT_SRC runs as before. Swapchain recreation calls `set_targets` (views + framebuffers).
- Frame dumps: `gpu::dump_frame` asks `overlay::composite_for_dump` for a copy with the overlay
  (CPU raster); `ITC_OVERLAY_SIZE=3440x1440` letterboxes the frame into that size first, so
  layouts at any resolution can be checked headless. A unit test renders the same list through the
  Vulkan pipeline offscreen and compares it with the CPU raster.
- `ITC_DUMP_WINDOW=dir[:every]` copies the presented swapchain image (windowed runs).

## Stats sources

| value | source |
|---|---|
| fps, ms, 1 % low, graph | interval between the game's swaps (`gpu::present` → `stats::frame_presented`); 1 % low = 99th percentile frame time of the last 300 |
| speed (Full) | game time stepped over wall time (`framerate::game_speed`); shown in place of "target" when under 0.98x (the game below 30 frames/s, or a fixed step below its rate) |
| CPU | process user + system time over wall time × cores: `/proc/self/stat` (Linux), `GetProcessTimes` (Windows) |
| GPU | busy time per renderer batch from `vkCmdWriteTimestamp` at the start and end of each command buffer (`GpuTimer`, read without waiting once the timeline passes it, overlaps counted once) over wall time |
| RAM | RSS `/proc/self/statm` over `MemTotal` (Linux); working set (`GetProcessMemoryInfo`) over `GlobalMemoryStatusEx` (Windows) |
| VRAM | `VK_EXT_memory_budget` heapUsage of the largest device-local heap over its size (size only without the extension) |
| draws, resolves / frame | the renderer's frame stats at `end_frame` (drawn, resolves) |
| pipelines, textures cached | sizes of the renderer's pipeline and texture caches |
| Vulkan x.y | the renderer device's `apiVersion` |
