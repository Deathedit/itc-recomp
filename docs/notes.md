# Findings: Import Tuner Challenge (Xbox 360), all-Rust recomp

## default.xex (itc-dump, 2026-12-01)
- XEX2, module flags 0x1 (title), original name `TXR.pe`, title id 555307EE, media 1E9F4315, version 1, disc 1/1.
- Encrypted, retail key; basic compression (no LZX). Image fnv1a `3ef5210bacfc98d2`.
- Base 0x82000000, image 0x9B0000, entry **0x82296C80**, stack 0x40000, image flags 0x8, system flags 0x600, no export table.
- Pages: 0x82000000 RO 0x90000 | 0x82090000 **code 0x570000** | 0x82600000 data 0x380000 | 0x82980000 RO 0x30000 (64 KiB pages).
- PE sections: .rdata 0x82000600, .pdata 0x82077400 (+0x17000), .text 0x82090000 (+0x54C200),
  seven `.embsec_` executable sections 0x825DC200–0x825FC200 (check: code or embedded data?),
  .data 0x82600000, .XEXID, .idata 0x82980000, .XBLD, .reloc.
- .pdata: 11,730 functions covering 0x50C0D4 bytes.
- TLS: 64 slots, **no raw data** (so TLS+0x10 = 0xFFFFFFFF, as in MX).
- Static libs all XDK 2.0.3215 (X3DAUD/XACT/D3D9 qfe 1): XAPILIB D3D9 D3DX9 XGRAPHC XBOXKRNL XNET XAUD X3DAUD XMEDIA XONLINE XHV XMP LIBCPMT XACT.
- Imports: xam.xex 63 functions; xboxkrnl.exe 125 functions + 10 variables; all ordinals named by Xenia's tables.
  Notable: RtlRaiseException, RtlUnwind, RtlCaptureContext (C++ exceptions/SEH likely used),
  VdSwap, VdInitializeRingBuffer, VdEnableRingBufferRPtrWriteBack, VdIsHSIOTrainingSucceeded,
  VdRetrainEDRAM(Worker), VdInitializeScalerCommandBuffer, VdGetSystemCommandBuffer, KeLockL2/KeUnlockL2.

## Runtime (stream B, 2026-12-01)
- Plan and layout: `docs/plans/runtime.md`. 47 unit tests (`cargo test -p itc-runtime`).
- `itc --dump-imports`: 198 imports bind; the 18 stubs left are Winsock/XNet (no network),
  RtlCaptureContext, RtlUnwind and __C_specific_handler.
- **SEH is not implemented.** RtlRaiseException logs and stops the run. If the game throws C++
  exceptions (it imports all three), unwinding needs a runtime design (hooks on the CRT's
  `__CxxThrowException`, or `.pdata`-driven unwinding).
- Critical sections are used as XAPI lays them out (big-endian): LockCount +0x10 (-1 = free),
  RecursionCount +0x14, OwningThread +0x18 = the owner's KTHREAD. If the XDK inlines the
  uncontended path of EnterCriticalSection (an interlocked increment of LockCount), the runtime
  must stay compatible with it. Watch for hangs in RtlEnterCriticalSection.
- Timebase 49.875 MHz: `mftb` in the recompiled code must use the same rate.
- Guesses for XDK 2.0.3215, to check against the first real calls (`[vd]` lines log each Vd
  import's r3–r10 once):
  - VdSwap (pointer vs value width/height)
  - VdGetSystemCommandBuffer
  - VdInitializeScalerCommandBuffer (dest/count on the stack)
  - XamUserGetXUID (with or without the type argument)
  - XamShowDeviceSelectorUI
- XamUserReadProfileSettings answers every setting with source 0 (default), so the game uses its
  own defaults.
- Content packages are folders, `USER/content/<type:08X>/<file name>`. A package is mounted as
  `<root>:` until XamContentClose. Saves go there, `cache:` goes to `USER/`.
- The GPU skips draws, so the first frames show only clears: resolves fill their destination with
  RB_COLOR_CLEAR. A black or flat-colour window with "draws skipped: N" in `itc.log` is the
  expected I4 result.
- Interrupt callbacks run on host threads: the vblank thread (source 0, cpu 2) and the CP thread
  for PM4 INTERRUPT (source 1). Each writes the cpu number to PCR+0x10C before the call.
- Window keys:
  - arrows: d-pad
  - Enter: Start; Backspace: Back
  - Space/Z: A; X/Esc: B; C: X; V: Y
  - Q/E: shoulders
  - WASD: left stick; IJKL: right stick
  - LShift: right trigger; LCtrl: left trigger

## C++ exceptions / SEH (checked 2026-12-01)
- Only 5 RTTI type descriptors (`.?AV`) in the image; the `lis rX,0xE06D` ('msc' exception code) sites are all in
  the CRT/library range (0x825ADB98, 0x825B4CE8, 0x825B514C, 0x825B53EC, 0x825B5C1C, 0x825B5FFC).
  So C++ throws exist only as library support (bad_alloc etc.); game code doesn't appear to use them.
- Thunks: RtlRaiseException 0x825DB964, RtlUnwind 0x825DBF64, RtlCaptureContext 0x825DBF74,
  __C_specific_handler 0x825DB844 (SEH, only reached on a raised exception).
- Decision: the runtime logs and stops on RtlRaiseException (as now). Revisit only if a run hits it.
## Recompiler (Stream A, 2026-12-01)
`itc-recomp config/itc.toml` (crates/ppc, crates/analyse, crates/recomp) writes generated/guest-00..46,
guest-big, guest-index, report.txt, symbols.tsv, shards.txt and config/switch_tables.toml. Analysis ~100 ms,
emission ~230 ms; output is deterministic and files are written only when their bytes change.

- **M1 decoder** (`itc-dis <xex> hist|dis|sections`): 1,412,113 words in code, 12,543 zero, 752 import-thunk
  words (188 thunks at 0x825DB4A4..0x825DC1C0, inside .text), 267 opcodes used, **0 unknown**.
  VMX/VMX128 operands of all 27,887 vector instructions match XenonRecomp's libopcodes.
  The seven `.embsec_` sections are real code (85 .pdata functions).
- **M2 analysis**: 16,249 functions, 1,411,934 instructions: 11,724 from .pdata (11,730 entries; 6 skipped as
  helpers or zero-size), 4,510 call/tail/gap targets (leaf functions and vtable thunks
  without .pdata), 15 funclet entries (`bl` into the middle of a function: a separate function to the
  parent's end, overlapping it). Non-zero words outside functions/helpers/thunks: 0.
  - Helpers (inlined at every call, recorded and checked in itc.toml): __savegprlr_14 825A6E50,
    __restgprlr_14 825A6EA0, __savefpr_14 825A78E0, __restfpr_14 825A792C, __savevmx_14 825A7980,
    __savevmx_64 825A7A14, __restvmx_14 825A7C18, __restvmx_64 825A7CAC.
  - setjmp 825AC4B0, longjmp 825AC390; 4 setjmp sites (8236549C, 82365774, 8240BE08, 8240C3D0).
    jmp_buf: f14-31 at 0, r1 0x90, r13-31 0x98, cr 0x130, lr 0x134.
  - Jump tables: 327 (304 bounded by a compare, 2 by a mask, 1 inline, 19 "byte range" = every
    B + (byte << s) inside the function, 1 config override). 233 bctr are indirect calls (function
    pointers, incl. arrays of function pointers in .data). Unresolved table-like bctr: 0.
    Unresolved call/branch targets: 0. Label checker failures: 0. 39 functions end in a no-return call.
  - Data in .text: one word (825B8AF4) in `invalid_instructions`.
- **M4**: 0 untranslated instructions. Shards: 47 x ~30k instructions + guest-big (5 functions over
  4,000 instructions, 31k instructions); 114 MB of Rust.
- **M3 build cost** (16-thread host, `-j 10`, rustc 1.98.1, x86-64-v3, lld). Max RSS = the largest single
  rustc; with -j 10 up to ten run at once.

  | build | wall | CPU | max RSS (one rustc) |
  |---|---|---|---|
  | release, all guest crates (`-p guest-index`, opt 2, cgu 4) | 38 s | 340 s | 0.7 GiB |
  | dev, all guest crates (opt 1) | 36 s | 330 s | 0.75 GiB |
  | one typical shard (guest-00), dev / release | 4.6 / 4.7 s | | 0.41 / 0.46 GiB |
  | slowest shard (guest-41: one 265-arm function), dev / release | 12 / 13 s | | 0.58 GiB |
  | guest-big (opt 1) | 5.5 s | | 0.7 GiB |
  | guest-index | 0.5 s | | |

  Shard times: min 3.6 s, mean 7.3 s, max 19 s (inside a full build). Release opt-level 3 costs the same as 2
  (35 s): the front end dominates. Opt-level is applied through generated per-crate profile sections in the
  root Cargo.toml (Cargo has no glob for package names). Cross-shard calls are `extern "C-unwind"`
  declarations resolved by the final link: a test binary depending on guest-index linked with lld in dev and
  release (35 MB) and read all 16,235 function pointers.
- **M5** `cargo test -p itc-recomp --test semantics`: guest functions assembled from hand-encoded words go
  through the real analysis + emitter and run against mapped guest memory; 62 checks pass (rlwinm/rlwimi/
  rldicl/srawi, carry/overflow, compares, CR logic, mfcr/mtcrf, fctiw/fctiwz in all four rounding modes,
  frsp/fadds/fused fmadd, lwarx/stwcx., vperm/vsldoi/splats/vpermwi128/vrlimi128/vmrghw, lvsl/lvlx/lvrx,
  vpkd3d128/vupkd3d128, setjmp/longjmp).
- Semantics notes: CA from 32-bit sums and record forms on the low word (Xenia); VMX float ops are not
  flushed to zero (VSCR NJ not modelled); vmsum3/4fp128 are exact-then-rounded (Xenia DOT_PRODUCT);
  vmaddfp is fused. lwarx/stwcx. = reservation value + compare-exchange (an ABA store is not detected).
- For the runtime: C++ EH (RtlUnwind is imported) is not handled by the recompiler; candidates to hook are
  the context restore at ~0x825B8A00 (ends `mtlr r3 ... blr`) and the funclet caller 0x825A6EF4
  (`mtctr r4; mr r12,r5; bctr`).

## Integration (2026-12-01)
Runtime linked against `generated/guest-index` (47 shards + guest-big, release build 38 s incl. runtime).
Build: `cargo run --release -p itc-recomp -- config/itc.toml` once (generated/ is git-ignored), then
`cargo build --release -p itc-runtime`; run `target/release/itc game [--headless] [--seconds N]`.
Optional, for first runs without shader stalls: `cargo run --release -p itc-tools --bin
itc-shaderpack -- game` once (packs into `generated/`, then moves it to `user/shaders.pack`;
a second argument names another user dir; `docs/plans/pipeline-libraries.md`).

- **I1** reached: CRT init and main run; 14 guest threads (worker pool started at 825BA558 → 8258DE50,
  GPU thread 822B69A8, 8245BE08/8245BED0, movie decoder threads 824908A0/824908D0/82490900).
- **I2** reached: VdInitializeEngines → VdSetGraphicsInterruptCallback(8229DEA0, 40021B00) →
  VdSetSystemCommandBufferGpuIdentifierAddress → VdInitializeRingBuffer (ring at physical 0, 2^13
  dwords... logged 64 KiB) → VdEnableRingBufferRPtrWriteBack(0011203C, block 2^7) → VdQueryVideoMode →
  VdRetrainEDRAM → VdIsHSIOTrainingSucceeded. Front buffers: two 0x398000 physical allocations,
  A0114000 / A04AC000.
- **I3** reached: XE_SWAP at a steady **30 frames/s**, alternating 00114000 / 004AC000 (1280x720);
  ~25 resolves/frame, 1 draw/frame (the movie quad).
- **I4**: frames go through the window path (SDL3 + ash on the RTX 5080, B8G8R8A8 swapchain). Content is
  black: every resolve has RB_COPY_CONTROL = 0 (plain copy, no colour clear), so this game/XDK clears
  EDRAM with a **clear quad draw** (D3D Clear), not resolve-with-clear. All visible content therefore
  needs the draw path (Xenos shaders → SPIR-V), the next milestone. `ITC_DUMP_FRAMES=dir[:every[:from-to]]` writes
  presented frames as PPM for checking.
- Boot file order: DEBFONT.XPR, txr_xact.xgs, BUILD.TOC/BUILD_CRS.TOC/.DAT, SB_SYSTEM_SE.XWB/.XSB,
  TXR\MOVIE\UBI_LOGO.wmv (the startup movie, WMV via XMEDIA, decoded on the guest CPU).
- Network stubs hit at boot (socket/bind/ioctlsocket/XNetGetTitleXnAddr/XNetXnAddrToMachineId): harmless.
- NtSuspendThread on the calling thread now blocks until resumed (was logged thousands of times and ignored).

## Shaders (crates/xenos, 2026-12-01)
- `xenos::translate`: raw microcode → WGSL → naga 30.0.2 (validate) → SPIR-V 1.0, plus a post-pass that
  merges WGSL texture/sampler pairs into the contract's combined image samplers (samplers are declared in
  set 2 at the texture's binding and removed) and turns a VS output into the PointSize builtin.
- Corpus (game/DATA/SHADERS, 78 containers): **78/78 translate and pass naga + spirv-val**
  (`cargo test -p xenos --test corpus -- --nocapture`). 24 of them need loop/switch control flow
  (loops over light constants, predicated jumps); the rest are flattened.
- Opcodes the corpus uses: CF alloc cexec_p cexec_pc cjmp endloop exec exece loop nop; fetch vfetch,
  tfetch2D, tfetchCube; 15 vector (add cndeq cndge cube dp3 dp4 mad max min mul setp_gt_push setp_ne_push
  sge sgt sne); 27 scalar (adds adds_prev addsc0/1 exp frcs log maxas maxs muls muls_prev mulsc0/1 rcp
  retain_prev rsq setp_eq/gt/inv/ne/pop sges sgts sqrt subsc0/1 truncs). Every opcode in XenosRecomp's
  `shader_code.h` is translated; the structured fuzz test validates all of them.
- PS bool/loop constants are numbered absolutely in the microcode (b208, i16): the shader indexes the
  0x4900/0x4908 register blocks directly, no stage offset.
- **Container microcode has unpatched vfetch fields** (format 0, stride 0, offset 0, constant 95 for
  stream 0): D3D fills them from the vertex declaration when it binds the shader. The microcode the
  runtime captures from IM_LOAD has the real ones; the corpus VS translate with a "vertex format 0" note.
- Gaps / approximations (also reported per shader in `ShaderInfo::notes`): memexport (eA/eM) ignored;
  VS kill-vertex (oPts.z) and edge flag ignored; interpolators always perspective (no flat/centroid
  from SQ_INTERPOLATOR_CNTL); point-sprite coordinates in param_gen z/w since round 4; instruction-forced point
  filtering emulated by snapping to level-0 texel centres; getCompTexLOD from derivatives (0 in VS,
  cube); getWeights 0 for cube; getBCF 0; render-target format clamps (fixed16 ±32, 7e3) not applied;
  call stack 4 deep; texture sign modes 2/3 in the shader only with `FLAG_TEXTURE_SIGNS`.

- Round 3 (renderer stream owns xenos this round): `SystemConstants` gains `color_exp_scale` (2^RB_COLOR_INFO
  exp bias) and `color_clamp` per colour target, applied to oC i before export (7e3 [0, 31.875] with alpha
  0..1, 16-bit fixed ±32); its `Default` is "no transform", not zeros. `Options::ps_dropped_outputs` builds a
  PS variant that doesn't export colours without an attachment (alpha test still runs). vfetch constant
  select 3 (invalid) clamps to constant 95 (the fuzz test found an out-of-bounds `fk[48]`).
- Round 4: point sprites. `Options::vs_point_sprite` makes a VS variant for quads without a geometry
  shader: r0.x = `vertex_index >> 2`, and after the position transform the clip position moves to corner
  `vertex_index & 3` (x = bit 0, y = bit 1) of a square of `SystemConstants::point_size_xy` pixels, or of
  oPts.x clamped to `point_minmax` when the shader writes it and it is > 0; the corner is exported at
  `POINT_COORD_LOCATION` (17). `Options::ps_point_coord` reads it into param_gen's z/w (0 otherwise; was
  always 0). Tests: `point_sprite_vertex_shader`, the param_gen test, and the fuzz test randomises both
  flags.

## Renderer (crates/runtime/src/gpu, 2026-12-01)
Design and module list: `docs/plans/gpu-renderer.md`.
- **The startup movie, the Genki logo, the disclaimer and the title screen ("PRESS START BUTTON")
  render** through translated shaders at 30 frames/s (headless or windowed, RTX 5080). Title screen:
  ~96 drawn draws + ~48 no-op draws per frame, 10 translated shaders (0 failures), 10 pipelines.
  Khronos validation is clean (`ITC_VK_VALIDATION=1`).
- **RB_MODECONTROL**: 4 = colour+depth draw, 5 = depth only, 6 = copy (resolve). The integration notes'
  "25 resolves/frame with mode 4" were colour draws: ~48 single-vertex point lists per frame with
  RB_COLOR_MASK 0 (no-ops) and the real draws. Real resolves per movie frame: 1–3 (front buffer, and an
  intermediate 1024x576 2X-MSAA k_2_10_10_10_FLOAT target resolved as k_2_10_10_10 and sampled back).
- The game clears with a rectangle-list draw: 3 screen-space vertices (x, y, z + a float4 colour, 7 dwords
  each), VTE 0x300 (no viewport), corners (−0.5,−0.5)…(1279.5,719.5) with the right angle at vertex 1
  (diagonal 0–2). Its colour is black during the movie. `ITC_TEST_SHADERS=1 ITC_TEST_COLOR=1,0.5,0,1`
  showed the whole frame orange (clear → geometry shader → target → resolve with red/blue swap → present).
- Registers checked against the game's writes: PA_CL_VPORT_XSCALE is **0x210F** (…ZOFFSET 0x2114),
  RB_STENCILREFMASK 0x210D, RB_ALPHA_REF 0x210E. The game: PA_SU_VTX_CNTL = 4 (pix_center 0: D3D half
  pixel), RB_SURFACE_INFO 0x14000500 (pitch 1280, 1x), depth D24FS8 at EDRAM tile 0x2D0.
- **Physical memory: VK_EXT_external_memory_host import of the memfd MAP_SHARED mapping works** on the
  NVIDIA driver (one 512 MiB buffer, zero copy); resolves write it from a compute shader. The mirror
  fallback (`ITC_NO_HOST_IMPORT=1`) works too.
- After the title the attract-mode race renders in 3D (a night highway, ~1600–2600 draws and 26 resolves
  per frame, 77 shaders translated, 0 failed). It ran at ~4.5 frames/s: every D3D fence (EVENT_WRITE_SHD /
  scratch / MEM_WRITE) was a submit + wait (~230–300 per frame, ~190 ms of CP time).
- **Round 2 (renderer stream): the race runs at 30.0 frames/s** (title 30), 4–6 submits and 0 CPU waits
  per frame; fences (~430–570 per race frame) are `vkCmdUpdateBuffer` writes into the imported guest
  memory, submits signal a timeline semaphore and their ring/pools are reclaimed by value. Measured steps:
  GPU fences alone gave 4.4 frames/s, because the waits were really GPU time: the resolve compute shader
  writing host memory over PCIe (~170 ms per frame). Resolving into a device-local shadow of guest memory
  and bulk-copying the span back gave 20; untiling this frame's resolved textures on the GPU from the
  shadow (22–24 per race frame) instead of waiting + hashing gave 30. CP time in draws: ~12 ms per race
  frame (5 ms of it hashing textures), 0.4 ms at the title (was 7.4).
- Race render state seen (`ITC_RT_TRACE`-style trace of one frame, removed after use): a 512x512 and a
  1024x1024 8888 pass, a depth-only 1024x1024 D24FS8 pass resolved twice as k_24_8_FLOAT shadow maps,
  a 4X-MSAA 256x256 pass (7e3 / 7e3-as-16 / 8888), the 512x288 16_16 pass, the main 1024x576 2X-MSAA 7e3
  scene (~400 draws; some with polygon offset, scale −128 / offset −0.0001), quarter-res 256x144 bloom
  passes, then the 7e3 target is redrawn and resolved "as 16_16_16_16" (format 12) twice, and a 1280x720
  8888 final pass. No gamma render targets, no gamma or signed textures, no point lists drawn.
- Format 12 (2_10_10_10_FLOAT_AS_16_16_16_16) shares format 3's EDRAM bits: as separate images the
  "as 16" resolves read a stale image; keyed by storage format they read the composite, and the race
  gains a reddish haze (to compare with real hardware). The two shadow maps now reach memory; the
  visible difference in frame dumps is small (night scene).
- Texture fetch slot 6 is bound once with a fetch constant whose dimension disagrees with the shader's
  (logged once each way; a dummy of the shader's dimension is bound).
- The mirror fallback (`ITC_NO_HOST_IMPORT=1`) still renders title and race (title 11–30 frames/s, race
  ~5: resolves are CPU readbacks with a wait each).
- The movie: three k_8 linear 1280x720 planes (luma at fetch slot 0), uploaded each frame (~90
  uploads/s); a 30-dword PS converts YUV.
- CPU resolve conversion was the CP thread's bottleneck (19 frames/s at the title); the compute path
  restores 30.
- Creating the renderer's and the window's Vulkan devices at the same time segfaulted in the driver;
  they're serialised.
- naga rejects a WGSL texture and sampler sharing a binding; host shaders declare samplers at
  binding 128+s and remap them with `spv::Options::binding_map` (xenos merges them in a SPIR-V post-pass).

## Draw path verified on main (2026-12-01, after merging both streams)
45 s headless run, `ITC_DUMP_FRAMES=build/frames:90`: frame 90 = Ubisoft logo movie (purple tunnel),
frame 720 = title screen ("PRESS START BUTTON", ESRB notice), frame 1170 = loading tips ("Wing Angle",
NOW LOADING) before the attract race. 30.0 frames/s at the title with 144 draws/frame; 62 runtime tests pass.

## Race check on main after renderer round 2 (2026-12-01)
75 s headless run: race at a steady 30.0 frames/s with 1,850–2,400 draws/frame. Frames 1800/2100 show the
night highway with cars (lit tail lights), buildings, street lights and the logo overlay. The whole image has a
strong reddish-brown haze, low contrast: most likely the HDR/bloom composite through the 7e3 render target
(format 3 drawn, resolved as format 12; 7e3 clamps not modelled) or the bloom/luminance chain (AdaptLuminancePS,
AvgLum4x4*, Bloom1-4PS in DATA/SHADERS). Next renderer task: compare against real footage, check the 7e3 pack/
unpack in resolves and the luminance adaptation inputs.
## Renderer round 3: image correctness (2026-12-01)
### The race haze (fixed)
- **Cause: 16-bit fixed resolves were packed snorm and sampled unorm.** The race's post chain (traced with
  `ITC_DUMP_RESOLVES`): the 1024x576 2X 7e3 scene is resolved to **k_16_16_16_16** (format 26, not a float
  format) with **exp bias −3**, then the full-screen passes sample it unsigned (fetch signs 00) with a
  **vertex colour of 8.0** (rectangle vertices, 10 dwords: pos, colour, uv) that undoes the bias: the game
  expects the round trip to be the identity. Resolves wrote x·32767 (snorm) and the texture read /65535
  (unorm), halving every pass: the tonemap pass (`ps b6f20bd0`: scene × 8 + bloom, exponential tonemap off,
  c33.w = 0) and its own resolve (k_16_16_16_16, bias 0) each lost 2x, so the colour-correction pass
  (`ps 744412e3`) got a quarter of the intended brightness. That pass lifts black on purpose
  (`sat(x + c38.x)`, per-channel gamma `pow(x, c37.zyx)`, contrast `(x − 0.5)·c38.y + 0.5`, saturation lerp
  c38.z; bool b128 on): with c37 = 1/(1.3, 0.645, 0.5), c38 = (0.05, 0.85, 0.5) black maps to exactly
  (0.1326, 0.0942, 0.0912), the measured minimum of the pass's output. A dark scene under that fixed red
  floor was the haze. The motion-vector pass (k_16_16, values around 0.5 = still) had the same 2x error.
- Fix: k_16_16 and k_16_16_16_16 resolve destinations are unorm (like 8_8_8_8), CPU and GPU paths.
- Before/after, attract race frame 1800 (different camera shots, same frame number): mean RGB 44/29/28 with a
  black floor of 34/24/23 → 76/82/78, the final pass's minimum 0. The night highway, buildings, signs, lit
  cars and street lights read with full contrast. Some replay cameras keep a warm sepia grade (frame 1500:
  the same pass with the per-channel gamma above and saturation 0.5); that's the game's own constants (they
  change per camera: frame 1800 has c37 = 0.667 for all channels, c38 = (0.05, 1.975, 0)).
- No luminance adaptation runs in this race: AvgLum*/AdaptLuminance aren't among the frame's shaders; the
  bloom chain is 256x144 7e3 passes (bright pass `e938a33d`: 16-tap max − threshold c33.x, Gaussian
  `5da76661` in four directions, combine) resolved to k_16_16_16_16 with bias −3.
### The post-race black screen: not the renderer
- Reached at ~146 s now (30 frames/s): `ITC_AUTOPRESS_SEQ=S,A,S,A,S,A,S,A,S,A,S,A,D,A,A,A,S,S,S,S,A,-` with
  `--autopress` and a fresh `--user` buys the RX-8 and starts the first battle (frame ~3081, 107 s); with no
  input after it the car sits still and the battle ends at frame ~4260. From then on every frame is the same
  56 draws (48 masked no-op points + 8): a 1280x720 2X 7e3 target rendered with predicated tiling in three
  bands of 256/256/208 rows, each band = clear quads (vertex colour black) + a resolve with window offset
  (0, −256·n) to 00C5B000 (k_2_10_10_10, the right addresses, all bands read back 0.0), then a textured quad
  copies 00C5B000 into the 1280x720 8888 front buffer target and resolves to 004B2000.
- The only predicated packets (`ITC_TRACE_PREDICATION`) are per-band SET_CONSTANT (0x2D, window offset and
  scissor) with masks 3/0xC/0x30 against selects 0x80000002/8/0x20, run exactly once per band; DRAW_INDX_2
  is never predicated. So no draw is dropped: the game submits no scene geometry, only its clear + present.
  That's the game-state side (the main thread waits in sub_82297D58 via sub_820920D8 < sub_82099A98 <
  sub_82099D50 < sub_8209A760; no file activity).
### Gaps closed
- PS output transform: RB_COLOR_INFO exp bias and the EDRAM format's range clamp (7e3, 16-bit fixed) per
  target; k_16_16(_16_16) targets are R32G32(B32A32) float so the ±32 range fits.
- 7e3 clears decode the 32-bit EDRAM word (were read as half floats); 16-bit fixed clears decode ±32; the
  7e3 encoder no longer turns values just under 0.25 into 0.
- Gamma (sign 3) and biased (sign 2) texture components: the shader applies them (`FLAG_TEXTURE_SIGNS`, set
  when a bound texture uses them; Xenos piecewise-linear degamma, after filtering).
- Resolves of every destination format run on the GPU: 8/16 bpp (one invocation per word, bits outside the
  rectangle kept), 7e3, 10_11_11, 11_11_10, besides 32/64 bpp. 8/16 bpp tiled surfaces interleave their
  32-row tile rows unless the pitch is a multiple of 128/64 texels, so their shadow span is the whole
  surface. A GPU test compares 14 formats x tiled/linear x endian with the CPU resolve byte for byte.
- EDRAM overlaps: when a pass or a resolve uses a target whose tiles another target wrote later, those
  tiles are copied in (same storage format and MSAA, any base and pitch; `edram.rs`). Different formats or
  sample counts are counted and logged once per pair, not converted. In the attract race ~3 copies per
  frame (e.g. the 560-pitch 8888 pass over the front-buffer target), all redrawn by the game anyway; the
  title/race render the same with `ITC_NO_EDRAM_SYNC=1`.
- Validation: `Undefined-Value-ShaderOutputNotConsumed` (a PS writing oC0 in a depth-only pass) is gone via
  `ps_dropped_outputs`; `ITC_VK_VALIDATION=1` is silent through the title and the race.
- Debug: `ITC_DUMP_RESOLVES=dir[:frame[-last]]` (default 1800) logs the frame's draws (targets with exp bias, MSAA,
  blend; textures with format, signs, exp adjust, swizzle; PS constants, bools and rectangle vertices of
  full-screen passes) and resolves, and writes each resolve's source as PFM (floats) + PPM; the CP's frame
  debug line counts predicated packets skipped; `ITC_TRACE_PREDICATION=frame`.
## Renderer round 4: MSAA, EDRAM transfers, point sprites (2026-12-02)
- **Real MSAA.** 2X/4X targets are 2/4-sample images; resolves average the selected samples (colour) or
  take the lowest selected one (depth/stencil) in multisampled compute resolve variants; clears are
  `vkCmdClearAttachments` limited to the cleared rectangle (they had cleared whole rows, which also wiped
  the 4X first-race bands' neighbours). Guest 2X sample 0 (upper) = host sample 1. `ITC_MSAA=0` restores
  1x images. Race fps: 30 before, 30 after (CP draw time ~9.4 ms a race frame). Edges: the attract race at
  the same moment differs by a mean 0.35/255 over 7.7% of the pixels, all on edges: poles, wires and the
  sign's slanted border are smooth instead of stair-stepped, car outlines and lane lines lose their
  jaggies. In the first race (4X 1280x512 bands), the car's roof line, rear window and light rims are
  smooth where 1x showed 1-pixel steps.
- **Overlap pairs the game hits** (attract race, ~920–1816 each per 75 s, counted in the summary line):
  7e3 2X (pitch 1040) ↔ 8888 1x (1280, the front buffer target); 7e3 4X (280) over 7e3 2X; D24FS8 4X over
  7e3 2X; D24FS8 1x at tile 0x340 over 7e3 2X and back; 8888 1x over D24FS8 1x; 8888 4X over 7e3 4X and over
  8888 1x (560); 16_16 over 8888 (560). The first race adds 7e3 4X / D24FS8 4X / 8888 1x combinations
  around its 1280x512 bands. All are converted by bit reinterpretation through an EDRAM-layout buffer
  (store pass per sample, load pass per sample, stencil bit by bit): ~1600 a race frame, 0 unconverted,
  ~0.4 ms CPU a frame, 30 fps unchanged.
- **Exact 24-bit unorm.** `u32(d × 16777215 + 0.5)` and `f32(v) / 16777215` are off by one for 4,194,304 of
  the 2^24 values (f32 rounding); `to_unorm24`/`from_unorm24` are exact (exhaustive test). The depth
  resolve uses them too.
- **Point sprites: unused by the game.** The primitive histogram (summary line, drawn/all per type) over
  the first race: 0x1 points 0/204720 (all masked no-ops, ~48 a frame), 0x4 triangle lists, 0x6 strips,
  0x8 rectangle lists. Sprites are implemented anyway (see Shaders round 4 and `gpu-renderer.md`).
- Tests: `edram_transfers_reinterpret_bits` (8888 → 7e3, 1x → 2X with the sample order and averaged
  resolves, 32 → 64 bpp, → D24S8 4X with the depth half swap, and a D24FS8 / 8888 4X / 2_10_10_10 round trip
  that must return the source words), `gpu_resolves_match_the_cpu` from 1x/2X/4X sources,
  `unorm24_round_trips`, `tiles_and_copies`, `draw::point_sprites`, xenos `point_sprite_vertex_shader`.

## Input/Audio/Saves (2026-12-01)
### Input (`crates/runtime/src/input.rs`)
- Gamepads: SDL3 gamepad subsystem, initialised in `startup` on the main thread, events off, an
  `input` thread calls `SDL_UpdateGamepads` every 4 ms (works headless, no window needed).
  Hot-plug: rescanned every 500 ms, the first four gamepads take ports 0-3 (logs
  `[input] gamepad connected`). XInput deadzones (left 7849, right 8689, triggers 30); inside the
  deadzone a value reads 0, outside it reads raw, as XInput does. The packet number moves only
  when the state changes. XamInputSetState: the two motor speeds go to `SDL_RumbleGamepad`
  (refreshed every 500 ms). XamInputGetCapabilities: gamepad subtype, both motors.
- Port 0 is always connected: it merges the first gamepad with the window keyboard (keys listed
  under "Window keys" above; the window only reports the keyboard, no extra hook was needed).
- `--autopress`: from presented frame 150, presses for 8 frames every 90 frames, START then A in
  turn. `ITC_AUTOPRESS_SEQ=S,A,D,U,L,R,B,X,Y,LB,RB,BACK,-` replaces the alternation with a list
  (the last entry repeats, `-` = nothing), `ITC_AUTOPRESS_PERIOD` changes the spacing and
  `ITC_AUTOPRESS_UNTIL` stops it. Paths that work from a fresh `--user` dir (frame numbers are
  presented frames):
  - plain `--autopress`: title, "Choose a Gamer Profile" (closed by A), main menu (~810),
    Quest Mode, New Game, Car Shop (~1200).
  - `ITC_AUTOPRESS_SEQ=S,A,S,A,S,A,S,A,S,A,S,A,D,A,A,A,S,S,S,S,A,-`: buys the RX-8 (colour,
    plate, "Would you like to buy this car? Yes"), the story intro, then the first battle race
    (~frame 3300; about 4.5 frames/s with the renderer as of today).
  - `S,A,S,A,S,A,S,A,D,D,D,D,D,D,A`: the System menu.
- `--record FILE` writes one line per changed port-0 state (`frame buttons lt rt lx ly rx ry`,
  buttons hex); `--replay FILE` plays it back instead of live input.

### Audio (`crates/runtime/src/apu/mod.rs`)
- XAudioRegisterRenderDriverClient: the client is {callback, argument}; an `audio` host-guest
  thread calls it whenever fewer than the target frames are queued on the SDL stream. Each call
  submits one frame: 6 channels x 256 planar big-endian floats, 48 kHz (187.5 calls/s).
- The game's callback (8245FBE0) wakes one XAudio worker per hardware thread and waits for all of
  them; the workers meet at a spin barrier indexed by PCR+0x10C. That only finishes if each
  worker's PCR processor number is its affinity: ExCreateThread's flags>>24 and
  KeSetAffinityThread now set it (kernel/thread.rs `set_affinity`).
- Output: SDL3 audio stream, 6 channels, works with `--headless`. Queue target = 2x the device
  buffer (8 frames, 43 ms on PulseAudio here), `ITC_AUDIO_LATENCY=ms` overrides it.
  `ITC_NO_AUDIO=1`: no device (the pump still runs in real time). `ITC_DUMP_AUDIO=file.wav`:
  the mix as a 6-channel float WAV. `ITC_VOLUME` (master, applied on output),
  `ITC_VOLUME_EFFECTS` / `ITC_VOLUME_MUSIC`: the two XAudio voice categories the game reads.
- Every 10 s `itc.log` has `[audio] N frames/s, U underruns; mix peak, rms`.
- **At exit** (`apu::shutdown`, from `main_loop` before the window drops): the stream is destroyed under OUT first.
  Dropping the window quits SDL, audio included, and the XAudio thread asking its stream how much is queued
  (`queued_frames`) crashed about one exit in five to twenty (SIGSEGV or SIGABRT in `SDL_GetAudioStreamQueued`;
  the second or two closing sometimes hung was most likely the core dump being written). Fixed 2026-12-17 (`d881434`).

### XMA (`crates/xma`, `crates/runtime/src/apu/xma.rs`)
- `crates/xma` is a Rust port of FFmpeg's wmaprodec.c XMA paths (Xenia's fork), LGPL-2.1-or-later,
  see its NOTICE; kept as a separate crate. It matches stock FFmpeg 9's xma2 decoder to within
  1 LSB. All 19 XMA banks in DATA/AUDIO decode with 0 errors, and decoded length equals the XWB
  duration for every entry (tests in `crates/xma/tests/bgm.rs`). `cargo run -p xma --bin
  xma-wav` writes an entry as a WAV.
- The game drives the XMA decoder through XAudio's HAL (no XMA* imports besides
  XMACreateContext/XMAReleaseContext). On the console it wrote one bit per context to the kick
  (0x650+), lock (0x690+) and clear (0x6A0+) registers and polled 0x606 (the context being
  decoded). Only six HAL functions touch the registers (8245C638, 8245D138, 8245D208, 8245D288,
  8245D350, 8245D4D0). They are hooked and written in Rust (`apu/hal.rs`), calling `xma::kick`,
  `lock`, `clear` and `current` directly: no guest code touches the register page. Until
  2026-12-17 the page was closed and each access faulted, was single-stepped with the trap flag
  and taken as a command (about 3 faults per kick, platform-specific handlers, and a window in
  which a second thread's store could slip through).
- A decoder thread runs each kicked context (input buffers 0/1, read offset, loops with subframe
  start/end/skip, the output ring of 256-byte blocks of big-endian s16), ported from MX vs ATV's
  xma.cpp. Every 10 s: `[xma] 10 s: contexts, kicks, locks, clears, resets; frames
  (errors), buffers used, loops, ...`. A reset is the HAL giving up on a lock after 125 ms; the
  decoder only counts it.
- Measured (`ITC_DUMP_AUDIO`, 90 s, `--autopress`): Ubisoft movie peak 0.91 rms 0.14 (0-8 s),
  title music and menu sounds from 15 s on, rms 0.02-0.04, peaks 0.25-0.52, no samples over 1.0,
  0 XMA errors, 0 audio underruns. Race (story race): rms 0.059.

### Post-race black screen: a load-timing race (`crates/runtime/src/game/mod.rs`)
- Symptom: after the first story race the screen stayed black at 30 frames/s. The game drew only
  clear quads and a front-buffer copy, with no scene. The renderer agent confirmed nothing was
  predicated away. There were no file or content calls, and the main thread just waited per frame.
- Scenes: the scene id is at 826032DC and the previous id at 826032E0. 4 = title/main menu,
  2 = Quest Mode hub, 3 = movie, 1 = race. After a race the game goes back to the hub, scene 2:
  ctor 82106DB8, vtable 82006B9C. Its init is 82197278, its start callback is vtable slot 9
  (82197B00), and its update is slot 6 (82197D50).
- The hub preloads 12 screens in a block at hub+0x350, allocated with 82295398. Each screen has
  a state at +0x2584 and a loaded flag at +0x2588. 82197278 picks the screen to open (+0x27B68):
  - 4 (the car shop) when you have no car (save data +0x18B8 <= 0);
  - 3 when coming from a race whose state *(*826C5B2C+0xA3AF4) is 0 or 1;
  - else 0 (the results/garage screen).
  82197B00 runs every frame. It posts command 1, the screens' tick. Once 82197130 sees all 12
  loaded flags, it posts the command that opens the chosen screen: 6, 0x13 or 0xA. It never
  posts that command again.
- Screens dispatch commands through (state, command) tables registered with 82106158. For the
  results screen (ctor 82190B18), (9, 6) -> 8218D9B8 sets state 4 (open), but state 2 has no
  entry for command 6. State 2 (8218E420) holds the screen for a 60-frame fade-in, counted on
  826D841C, before it moves to 9 or 4, however fast the load was.
- At host speed the hub's load (~32 MB from BUILD.DAT, measured with ITC_LOG_READS) finishes in
  ~0.45 s. In the trace, all screens were loaded at 126.66 s while the results screen was still in
  state 2 with the counter at 0x0E of 0x3C. Command 6 was dropped, 8218D9B8 was never called, and
  every screen ended in state 9 with nothing open. A 12x DVD (~12 MB/s) takes ~2.7 s for the
  same load, longer than the fade-in.
- The fix, on by default (`ITC_NO_GAME_FIXES=1` turns it off): `game::install()` swaps the
  function-table slot of 82197B00 for a wrapper. While any loaded screen is still in state 2, the
  wrapper zeroes that screen's loaded word for the duration of the original call, so 82197130
  answers 0, then restores it. The rest of 82197B00 runs, including the tick that advances the
  fade. The open command goes out on the first frame after the fade, which is the console's
  order. Each hub entry now waits ~1.7 s (log: `[game] hub ...: holding its start ...` /
  `fade-in over`). After the race the garage opens with Iwasaki's dialog (frame 4050 of
  `throttle_first_race.txt`).
- Condition: this only works while 82197B00 is reached only through the table. Today it is
  vtable slot 9, called through the 8223D4C0 stub with `bctr`, and there are no direct
  `bl 0x82197B00` in generated/. A direct call added by a later recompiler change would bypass
  the fix silently. If that happens, move the fix to a recompiler hook (config/hooks.toml).
- `ITC_DISC_MBPS=12` (kernel/file.rs, off by default) makes reads from read-only devices (the
  disc) take bytes/rate in the reading thread, to look for other races of this kind. It also fixes
  this one without the wrapper, but slows every load, and the race intro alone is ~127 MB.
  `ITC_LOG_READS=1` logs every read (size, offset, file).
- Tools used: ITC_WATCH with ITC_WATCH_PEEK (`r4*350*2584`: watched-call arguments followed
  through pointers), ITC_PEEK (globals), and ITC_SAMPLE (per-thread back-chain histograms). See
  debug.rs.

### Saves (`crates/runtime/src/xam.rs`)
- Where: `<--user dir>/content/<content type:08X>/<package file name>/`, a folder per package
  (type 1 = saved game), plus `<package file name>.name` beside it holding the display name
  (UTF-8) for the enumerator. The game mounts its package as `TXR360:` and its save file is
  `TXR360:\TXR_DATA_1` (0x1F978 bytes, string at 82011EC8; the save/load calls are 8228FBA4 /
  8228FC34 through a virtual storage object).
- Checked with the real game, from a fresh `--user` dir: after the profile dialog (25.5 s) it
  calls XamShowDeviceSelectorUI(user 0, type 1, flags 0x200, u64 bytes, device*, overlapped),
  then XamContentGetDeviceData(1), XamContentCreateEnumerator(device 1, type 1, 100 at a time)
  and XamEnumerate. The selector's arguments were wrong before (the device id was written into
  the overlapped). With a package present the game enumerates it, opens it (XamContentCreate
  `TXR360:`, OPEN_EXISTING) and closes it again: its storage state machine (820A5AD0) opens and
  closes every package once as a scan.
- When the game saves: only when you ask it to, from Garage > System > Save Game Data. There is
  no autosave after buying a car or after a race; Garage > System only appears after the first
  story race, which became reachable with the post-race fix above. Main menu > System has Load
  Game Data but no save. Script: `scripts/autopress/save_after_first_race.txt` (~205 s).
- The flow: Save Game Data -> select device (vtable+4 820A5750, XamShowDeviceSelectorUI) ->
  enumerate (state 5) -> scan (state 6, open + close each package) -> idle (3) ->
  "Accessing Storage Device" for 90 frames -> space check 8228FC50 -> "Cannot find Import Tuner
  Challenge game data. Would you like to create new game data?". The cursor starts on No.
  Then Yes -> 8228FB00 -> 820A0490 -> vtable+0x3C (820A52E0, requires state 3) -> state 7:
  - XamContentCreate(`TXR360:`, "SystemData.bin", type 1, flags 0x12: CREATE_ALWAYS);
  - create `TXR360:\TXR_DATA_1`, one 0x1F978-byte write;
  - XamContentClose;
  - a re-scan (enumerate: 1 package; OPEN_EXISTING, close);
  - "Game data has been saved."
  Display name "GAME DATA   2026/12/1 22:22" (UTC, from the XConfig time zone). The car count at
  +0x18B8 is 1. XamContentSetThumbnail and XamContentGetCreator are imported but not called on
  this path. SetThumbnail now stores `<package>.thumb` in case another path uses it.
- Bug that blocked it: ITC keeps only the low 32 bits of the device's free bytes (820A0320
  `rlwinm r3,r3,0,0,31` on vtable+0xC's u64 at +0x28) before comparing them with
  82295C18(0x1F978) at 8228FD2C. We reported 8 GiB free = 0x2_0000_0000, so the low word was 0
  and the game said "Not enough storage room ... You need 240KB". XamContentGetDeviceData now
  reports 3.75 GiB total / 3.5 GiB free (both below 4 GiB).
- Load: the game loads by itself. Right after "Choose a Gamer Profile" (~26 s) it selects the
  device, enumerates, scans, then XamContentCreate(OPEN_EXISTING) + one 0x1F978-byte read of
  `TXR_DATA_1` + close, and shows "Loaded game data successfully.". Round trip: run 1 is
  save_after_first_race.txt; its user dir is copied into run 2's, which runs
  `continue_after_load.txt`. In run 2, Quest Mode resumes the saved game (1,500,000 CP, WED,
  2 DAYS, the red RX-8). Frame 1800 is Course In and frame 2700 is the RX-8 on the C1. Only A
  closes the message; the title then wants START again. The earlier
  "Unable to find Import Tuner Challenge game data" came from a hand-made package: the game only
  accepts a package whose file name (XCONTENT_DATA +0x108) is `SystemData.bin` (compare loop at
  8228FCE0), so packages under any other name are skipped after the scan and never read.
- Storage manager (one 0x3E8-byte record per user at *(mgr+0x2C)): +0x24 device id (the
  selector writes it), +0x28 free bytes, +0x3BC user, +0x3C0..+0x3D4 request flags (select,
  device data, save, load, ...), +0x3D8 package count, +0x3DC state (3 idle, 4 selecting,
  5 enumerating, 6 scanning, 7 saving, 8 loading), +0x3E0 last result. The garage UI's save
  dialog state is at *(826D8478)+0x284 (mode) / +0x288 (message: 0 selected, 1 no data / create,
  5 overwrite, 6 exit?, 7 no room, 0xB no device) / +0x28C (frame counter).
- XamUserReadProfileSettings: the game asks for 26 settings. Stored values come from
  `<user>/profile/<id>.bin`; otherwise 23 get a fresh profile's dashboard defaults and 3
  title-specific ones get no value. The game imports no XamUserWriteProfileSettings, so there
  are no writes to persist.

## Combined check on main after the input/audio merge (2026-12-01, 9506edd)
75 runtime + 16 xma tests pass. 100 s headless `--autopress` run with `ITC_DUMP_FRAMES=build/frames:300`
and `ITC_DUMP_AUDIO`: 30.0 frames/s throughout (50–875 draws/frame); frame 900 = main menu (Quest Mode
highlighted), frames 2100/2700 = Quest Mode car shop with the 3D RX-7 and the "You don't have enough CP" dialog
(plain autopress keeps pressing A). Audio 6 ch float 48 kHz: movie peak 0.91 / RMS 0.11, menus peak 0.24–0.51 /
RMS 0.012–0.036, no clipping.

## Check on main after renderer round 3 (2026-12-01)
77 runtime + 25 xenos tests pass. Attract race frame 1800 (75 s headless run) now shows a normally lit night
highway: concrete walls, GP Sports / sponsor boards, green overhead signs, street lights, cars with tail lights,
full contrast; the reddish floor is gone (cause: unorm16 resolves were packed signed). 30 fps, audio 187.5
callbacks/s with 0 underruns.

## Check on main after the saves merge (2026-12-01)
79 runtime tests pass (150 runs in a row after fixing the flaky one: `profile_and_input` gave XGetVideoMode
a 32-byte buffer for the 0x30-byte XVIDEO_MODE and zeroed 16 bytes of a neighbouring test's allocation;
found with a gdb hardware watchpoint). Round trip from the committed scripts: run 1
(`save_after_first_race.txt`, fresh user dir) wins the first race and saves from Garage > System
("Game data has been saved." at frame 6300; `content/00000001/SystemData.bin/TXR_DATA_1`, 129400 bytes);
run 2 (`continue_after_load.txt`, a copy of that user dir) opens TXR_DATA_1 at 35 s, Course In at frame 1800
shows the saved 1,500,000 CP / Wed / 2 days, frame 2700 is the red RX-8 on the C1.

## Check on main after renderer round 4 (2026-12-02)
82 runtime + 26 xenos tests pass (3 runs). 75 s attract race: 29.9–30.0 frames/s with real 2X/4X MSAA and
cross-format EDRAM transfers on; a full-resolution crop of frame 1800 shows smooth car outlines, lane lines,
sign borders and walls, with no artefacts from the transfers.

## Overlay (crates/runtime/src/overlay, 2026-12-02)
Design → code map, settings wiring and stats sources: `docs/plans/overlay.md`.
- Alt+Enter or F11 switches between a window and borderless full screen (Settings › Window). Checked on Linux
  (2026-12-17): played on a 3440x1440 screen, switched live with F11, Alt+Enter and the F1 panel; started from
  `window = "borderless"`, a 1280x720 window opens at the display's 3440x1440, races widen to it (2x: 2.6875x2),
  menus keep 16:9 with side bars.
- F1 toggles the panel (Settings / Achievements); Back+Start held 0.5 s on a pad. While it's open the game
  gets neutral pads (`overlay::filter_pad`) and the keys go to the panel. Stats: Settings › Show stats
  (Off / Compact / Full). Settings persist to `<user>/settings.toml`.
- Achievements: XDBF resource `555307EE` in default.xex: **27 achievements, 1000 G** (ids 2-28; id 2
  "Bloodhound", defeat the rival). String tables are namespace 3 (not 5 as some docs say); names end in
  `\n` (trimmed). Unlocks: XAPILIB XUserWriteAchievements = `XMsgStartIORequest(0xFB, 0xB0008,
  {count, ptr})` (sub_82294E58), entries `{user u32, id u32}` (no XamUserWriteAchievements import).
  **Until 2026-12-17 `xam.rs` listened to 0xB0025, which is XSessionWriteStats** (sub_825766E0: session,
  XUID, views; leaderboards), so no unlock from the game ever reached the overlay. Stored per profile in
  `<user>/achievements/<XUID>.toml`. `ITC_UNLOCK_ACHIEVEMENT=2,5@900` unlocks for testing (toast + list + file).
- **How the game awards them** (sub_82290788 judges, sub_82290A30 sends one XUserWriteAchievements per
  earned id; table 82011FB8 = {mode, id} x 27): mode 0 the 15 rivals (ids 2-16), mode 1 the 8 time attacks
  (17-24: the course just raced, *(826D82E8)+0x17BC, against the targets at 82012090), mode 2 the Xbox Live
  wins (25-28: 1, 10, 50, 100). Callers: after a race (82164664, mode 1) and online (82264D2C, mode 2).
  **Nothing calls it with mode 0 here**, so how the game itself awards a rival is still open.
- **Rivals from the save** (`game/save_achievements.rs`): `TXR_DATA_1` is the game data block (*826C5B58)
  byte for byte (58 of 58 words compared after a load), and a rival is beaten when the halfword at
  `0x199FA + rival * 0xC` isn't 0 (sub_82290698). Each whole read or write of the save applies the game's
  rival lists (id 9 needs nine rivals, 13 three, the rest one) and unlocks what it shows: quietly at a load,
  with a toast at a save. The user's save (file dated 2024-09-04): ids 2-8, 120 G.
- Rendering: the window blits the game frame, then one render pass draws the overlay's quads (one atlas,
  premultiplied, WGSL → naga; naga 30 spells push constants `var<immediate>`). Frame dumps use the CPU
  raster of the same list; `ITC_OVERLAY=stats[:compact|full],panel[=settings|achievements],toast` forces
  elements on, `ITC_OVERLAY_SIZE=WxH` letterboxes dumps to check layouts, `ITC_DUMP_WINDOW=dir[:N]` copies
  the presented swapchain image, `ITC_WINDOW_SIZE=WxH` sets the window.
- Cost (release, RTX 5080, 1920x1080 window, logged every 10 s as `[overlay] build + record`): stats
  only 33-37 us/frame, compact stats + Settings 56-59 us, full stats + Achievements + toast 90 us (380 us
  before caching kerning and word wrap per thread). Hidden: nothing built or recorded. The attract race
  stays at 30 fps with the overlay hidden and shown (headless and windowed); `ITC_VK_VALIDATION=1`
  (now also on the window's instance) reports nothing for the overlay pass.
- Checked dumps: title screen with stats + Achievements + two animated toasts (1280x720); attract race at
  3440x1440 (full stats, Settings, toast; panels over the pillarbox), 1920x1080 (Achievements with real
  icons for unlocked ids), 1280x800 (compact stats, Settings at s = 1); the windowed swapchain copy at
  1697x1372; the quest race of the save flow with compact stats and a toast.

## Check on main after the overlay merge (2026-12-02)
96 runtime + 26 xenos tests pass (2 runs). 75 s attract race with
`ITC_OVERLAY=stats:full,panel=achievements,toast ITC_OVERLAY_SIZE=3440x1440 ITC_UNLOCK_ACHIEVEMENT=2@1500`:
30.0 frames/s; the stats panel sits top-left and the achievements panel right, both over the 21:9 side bars
and small relative to the screen; the "Bloodhound" toast with its XDBF icon appears bottom centre at frame 1800.

## Bugs found while playing
### Car shop: black band over rows 256–512 (fixed, 2026-12-02)
- Symptom: Quest Mode › Car Shop (car list, Car Select, Color Select, the "buy this car?" dialog) showed
  an opaque black band over screen rows 256–512, full width, from the first frame of the shop; the car
  above it was right, and the bottom 208 rows showed the *top* of the car again (roof and windshield where
  the wheels belong).
- Not a translucent strip or a blur: the shop draws its 3D scene into a 1280x720 2X 7e3 target with
  predicated tiling in three bands (256/256/208 rows, as in the post-race screen above). `ITC_DUMP_RESOLVES`
  (frame 1600) showed every band's source correct (band 2, resolve #486: the car, mean r 0.22), each
  resolved with window offset (0, −256·n) to k_2_10_10_10 at **00C5B000 / 00D9B000 / 00EDB000 with heights
  720 / 464 / 208**: D3D moves RB_COPY_DEST_BASE to the band's first row (0x140000 = 256 rows × 1280 × 4)
  and shortens the height. A textured quad (ps 023bfde2…) then samples 00C5B000 as the scene, under the UI.
- Cause: `resolve::decode` applied the window offset to the source only ("source = destination + offset")
  and kept the screen-space rectangle as the destination, so band 2 (rows 256..512 relative to a base
  already at row 256) went to rows 512..720 clipped by its height (its top 208 rows: the repeated roof),
  band 3 (rows 512..720 against a height of 208) wrote nothing, and rows 256–512 were never written. The
  code dates from the first GPU commit; it only matters for predicated tiling, which the attract race
  doesn't use (its 26 resolves a frame have no window offset), so the race is unaffected.
- Fix: the window offset moves the rectangle like any draw's vertices, and that one rectangle is the
  source pixels in EDRAM and the destination texels (`Resolve::rect`; `window_offset` kept for traces).
  Test: `gpu::resolve::tests::window_offset_moves_the_destination_too` (three bands into one tiled
  1280x720 surface, every band at its rows).
- Before/after (mean brightness of rows 0–256 / 256–512 / 512–720): Car Select frame 1600 106/2/108 →
  105/49/98; the car list, Car Select (RX-8 and RX-7), Color Select and the purchase dialog render whole.
  Attract race: 30.0 frames/s, frame 1800 renders normally.
### Pad: Back+Start "doesn't open the overlay" (2026-12-02)
- Report: with an "Xbox 360 Controller" on port 0, F1 opened the panel and the pad's B closed it, but
  holding Back+Start never opened it. The play log (`build/play/itc.log`, git 1eaf8b7) has no toggle from
  the `input` thread except that B close (47.1 s); the open/close pair at 6.6 s / 7.0 s is on the **main**
  thread, i.e. window keys or the mouse (F1, Escape, the close button), 429 ms apart. The log didn't say
  which, nor anything about the pad's buttons.
- Not reproduced off the hardware: a uinput device built like xpad's wired pad (045e:028e,
  BTN_SELECT/BTN_START/BTN_MODE, hat d-pad; `[input]` names it "Xbox 360 Controller" with SDL's mapping
  `back:b6,guide:b8,start:b7`) opens and closes the panel with Back+Start held 0.5 s, once per hold, in
  the exact build of the play log and in this one, headless and windowed, START pressed first or both
  together; a 0.3 s hold does nothing. The code path (SDL_GetGamepadButton BACK/START → port 0 →
  `overlay::gamepad`) is right; the main-thread SDL loop doesn't see pad events (they're disabled).
- Found on the way: a held F1 toggled the panel at every OS key repeat (SDL KeyDown `repeat`), so holding
  it past the repeat delay opened and closed it. Now only the arrows repeat; F1/Escape/Enter/Q/E repeats
  are swallowed.
- Added: `ITC_LOG_PAD=1` logs each pad's SDL mapping at connect, every button change (XInput bits, names
  and the raw SDL joystick buttons) and the combo's progress ("Back+Start down: the panel opens after
  500 ms", "released before 500 ms"); `[overlay] panel opened/closed (F1|Escape|click|B|Back+Start)`
  names its source. Tests: `overlay::tests::back_start_toggles_once` (4 ms polling on a driven clock:
  either order, held 3 s = one toggle, short hold, one button alone) and `f1_repeat_toggles_once`.
- To check on the hardware: run with `ITC_LOG_PAD=1`, hold Back+Start, and read the `[input] port 0
  buttons` lines. If BACK or START never shows, SDL isn't reporting that button (look at the raw button
  bits and the mapping line; Steam's desktop layout, which this machine runs, maps Back to Escape and
  Start to Tab as keyboard keys on top of the pad).
### First race: the road beside the car flickers dark (2026-12-02)
- Report: in the first story race (RX-8, `lose_first_race`), the road surface flickers. Reproduced
  headless: in single frames (3486, 3504, 3545, 3549, … about one in ten, the same game frames every run)
  the road right of and behind the player's car turns near black (patch mean 15 against 37) with sharp
  edges along triangle borders. `ITC_MSAA=0`, `ITC_NO_EDRAM_TRANSFER=1`, GPU-synchronous draws, CPU
  resolves, no depth bias, and the shadow map replaced by a constant all leave it as it was.
- Evidence: per-draw traces of bad and neighbouring frames are the same (shaders, constants, fetch
  constants, render state, vertex and texture data hashes). Skipping draws by pixel shader found the
  near road is drawn by ps ffe4ad2cbd083d2f (vs 51a9b940ff432202), and in a bad frame its pixels are 0
  in the scene resolve. The scene has a **depth pre-pass** (vs 9e91e58efe65b1fc, depth only) over the
  same geometry; the road then draws with z func GEQUAL. Forcing that draw's depth test to ALWAYS
  removes every bad frame, so the road was failing GEQUAL against its own pre-pass depth. Both vertex
  shaders compute oPos with the same four instructions, but the viewport and NDC transform came from
  the pass's first attachment: the colour pass is sized by the colour target (1040x1256 at EDRAM base 0),
  the depth-only pass by the depth target (1040x680 at base 936). The pixels-to-NDC-and-back round trip
  then rounds differently in the two passes, depths differ by an ulp per vertex, and whole triangles
  flip pass/fail as the camera moves.
- Fix (`gpu/vk/mod.rs`): every draw uses one viewport size, 8192x8192 (a power of two, so the NDC scale
  is exact) when the device allows it, for the viewport, `ndc_transform` and the point-sprite size; the
  scissor still clamps to the real target. After: lose_first_race frames 3450-3650 have 23 odd frames,
  none above 12 (the remaining ones are camera motion and the intro close-up) against 55-58 before
  with scores up to 84, and no frame has the dark road (patch means 33-38).
- Debug aids kept: `ITC_DUMP_FRAMES=dir:every:from-to` and `ITC_DUMP_RESOLVES=dir:frame-last` (frame
  ranges); the trace shows each texture's clamp modes and border colour.
- Hardware check (2026-12-02, `build/play2/itc.log`, ITC_LOG_PAD=1): the user's wired 360 pad (045e:028e,
  back:b6 start:b7) reports BACK and START fine; taps of 130–230 ms log "released before 500 ms", and the
  0.5 s holds at 35.8 s and 36.9 s opened and closed the panel. So the combo works on the hardware; the
  earlier "doesn't open" was short presses. The 0.5 s hold is kept (user OK'd).

## MSAA setting (2026-12-02)
- Settings › MSAA: **Off (1x)** / **Game (2X/4X)** (default), saved as `msaa = "off" | "game"` in
  `<user>/settings.toml` (the old `"2x"`/`"4x"` values load as game). A forced level isn't offered:
  host samples that differ from the EDRAM mode (4 host samples for a 2X target) would break the
  sample-select mapping of resolves and transfers, and the game already picks 2X for the race scene
  and 4X for the first race's bands. `ITC_MSAA=0` forces 1x and any other value forces game; either
  way the setting is ignored.
- **Applied live.** The overlay hands the choice to `gpu::vk::set_msaa_setting`; the renderer checks it
  in `end_frame` (after XE_SWAP's flush, between frames). `Renderer::switch_msaa`: every target whose
  key has an EDRAM MSAA mode gets a new image with the new host sample count (keys, EDRAM use and
  write sequence unchanged), its rows move over through the EDRAM transfer path (store the old
  image's words, load them into the new one: going to 1x keeps guest sample 0, going up replicates
  the one sample into all, which is what a fresh 1x draw would have left), then one `submit(true)`
  waits for the batches that may still use the old images and frees them. Pipelines and transfer
  pipelines are keyed by sample count and stay cached (switching back reuses them). 1x targets and
  textures aren't touched.
- Checked (`ITC_MSAA_SWITCH=frame:0|1,...`, a test hook that sets the setting at presented frames):
  attract race switching at 1500/1650/1800/1950: each switch recreates 5 targets in 1.8–2.1 ms, the
  race stays at 29.8–30.0 frames/s; frame-to-frame differences across the switch (1499→1501: mean
  8.6–8.8) are the same as the neighbouring frames' (7.4–9.2), no band or flash; a 2x crop shows the
  car roof smooth at 1499 (on) and stair-stepped at 1501 (off). First race (`lose_first_race`, 4X
  bands) switching at 3500/3600: 7 targets, 2.6 ms, 30 frames/s, the RX-8 and the tutorial arrows
  intact. `ITC_VK_VALIDATION=1` over four switches in the race: no messages (layer output captured).
  Test: `edram_transfers_reinterpret_bits` now switches its 2x target off and on and resolves the
  same words after each switch.

## Frame rate (2026-12-02)
(Superseded: frame rates above 30 were made to work later, `docs/framerate.md` and "Frame limiter
(2026-12-12)" below. The findings here still hold.)

**Verdict: the game steps a fixed amount per frame. It can present above 30 only by running faster
than real time, so the frame limit stays at 30.** Evidence:
- **Pacing (two vblank waits, both at 2).** `sub_82092358` (the app's init) calls the graphics
  wrapper's init `8258D568(gfx, 1, 0, 2)` with a constant presentation interval 2 (`li r6,2` at
  820923D4). That stores the minimum vblanks per frame at gfx+0x130 (1→1, 2→2, 4→3,
  0x80000000→0) and sets D3D's PresentationInterval (device+0x33B8). Per frame, `82091A60` →
  `8258DC58`: D3D Swap/Present (822A8A60), then `8258DAA8`, which calls D3D's throttle 822A0718 and
  waits on the event at 8296BD34 until the game's vblank counter 8296BD30 has reached gfx+0x130 and
  moved since the call. The counter is bumped (with a never-reset twin at 8296BD2C) and the event
  set by the game's vblank callback `8258D4D8`, registered through D3D's SetVerticalBlankCallback
  (`8229DA20`, device+0x3B28) at 8258D7E8, and reset to 0 by `8258D958` (from 82098940, frame start).
  On the GPU side 822A0718 writes `WAIT_REG_MEM` (0xC0043C00, memory, ==) on the word at
  (device+0x2A14)+4 and an INTERRUPT whose callback 822A0688 gets `(interval << 16) | threshold`; the
  interrupt handler `8229DEA0` (source 0 = vblank: checks MMIO 0x1951 at 7FC86544, counts vblanks at
  device+0x3B2C, counts down device+0x3B34 and, at 0, writes 0 to that word and records the flip at
  device+0x3B30; then calls the vblank callback). So the 30 frames/s is the 60 Hz vblank thread
  (`gpu::vblank`) divided by 2, twice over. Nothing waits with KeWaitForSingleObject on a kernel
  vblank event; the waits are the game's own event and the ring's WAIT_REG_MEM.
- **Simulation step.** No timer read feeds the main loop. Timer imports: KeQueryPerformanceFrequency,
  KeQuerySystemTime, KeTimeStampBundle (no KeQueryPerformanceCounter). mftb appears only in library
  code (D3D 8229D714/822B2148, XAudio 8245D298, XAPI). XAPI's QueryPerformanceCounter is `825BA0C8`
  (mftb); its game-side users are the framework timer `8258D030/8258D090/8258D0D8` (seconds = ticks /
  frequency), used only by the worker thread function `82095AF0` to add up job time (+0xFC), plus
  XAudio/XMedia/CRT. GetTickCount (`822956F0`, KeTimeStampBundle+0x10) is called by game code for
  wall-clock timeouts: 10 s (0x2710 ms) against a stamp at 826C72EC (8209E9A8 / 82260758), a 10 s loop
  in 823848B0, and the Live/profile code at 8214A280–8214FB68. The main thread's frame (`82093DC0`, called per frame under 82099A98) dispatches
  update lists with no delta argument. The game's data holds 1/30 (0x3D088889) 229 times (mostly
  tables at 826xxxxx) and frame counters drive timing (e.g. the hub's 60-frame fade-in on 826D841C,
  "Post-race black screen" above).
- **Experiment (`ITC_VBLANK_HZ`, debug knob in `gpu::vblank`).** At 120 Hz the same interval-2 pacing
  gives 60 frames/s in the menus. Title → attract race took 716 frames / 24.0 s at 60 Hz and 738
  frames / 12.5 s at 120 Hz: the idle timer counts frames, the wall time halves. In the attract race
  (a replay), frame N at 120 Hz best matches frame N−22 at 60 Hz for every N checked (1460, 1500,
  1540; mean abs difference 15–17 against ≥19 for the neighbours) although the 120 Hz run rendered
  33 frames/s against 28: a measured delta would have drifted ~14 frames over those 80, a fixed step
  keeps the offset. (The race doesn't reach 60 there: the render thread spends ~76 % of its time in
  D3D waiting on the GPU, `ITC_SAMPLE`.) Audio stays right (XAudio is pulled by the SDL device at
  187.5 callbacks/s, 0 underruns; XMA is driven by register kicks, 0 errors), but everything the game
  times in frames — physics, animations, music cues, the hub fade — runs 2x.
- Corollary: when rendering drops below 30 (the race at 26–29 in some runs), the game runs in slow
  motion, as a console would; there is no catch-up from the vblank count.
- **Unlock options assessed.** Scaling the step by a measured delta needs every per-frame quantity
  (229 baked 1/30 constants, integer frame counters, per-frame animation speeds); there is no single
  dt to hook. Rendering decoupled from simulation with interpolation needs to know every object's
  transform and camera; not feasible in a recomp without deep game knowledge. Neither is safe or
  switchable, so nothing beyond the debug knob is implemented; Settings › Frame limit shows only
  "30 (game)" (older stored values load as 30). `ITC_VBLANK_HZ=N` stays as a fast-forward for
  testing (frame-based autopress scripts still line up), with a warning in the log.

## Renderer performance (2026-12-03)
Goal: races at a steady 60 at `ITC_FRAMERATE=60`. The guest render thread calls D3D BlockUntilIdle
(8229F1B0 → fence wait 8229E908, spin 8229D8A0) every frame, so a frame costs guest build time + CP
time + GPU time in series, and missing the vblank deadline costs a whole vblank (33 ms). Measured on
the attract race (`--headless --seconds 60`) at 60, means over race frames (≥1000 draws), from the
`[vk]` and `[gpu] frame` debug lines (`cp ms: busy` is the CP thread's time minus its idle waits):

| step (commit) | CP busy | textures | draws | GPU | race frames/s |
|---|---|---|---|---|---|
| before (3b4c1b3) | 17.3 ms | 4.2 ms (281 hashed) | ~12 ms | 11.4 ms | 30 |
| write tracking (1c74d29) | 13.4 ms | 0.15 ms | 8.4 ms | 11.4 ms | 30-40 |
| cheaper draws, deferred fences (61a33da) | 6.9 ms | 0.06 ms | 4.2 ms | 7.5 ms | 59.7 (p99 17.0 ms) |
| buffered logging, timers off (6b95eb8) | 6.4 ms | 0.06 ms | 3.8 ms | 7.5 ms | 60.0 (p99 16.9, max 17.1) |

**Write tracking (`gpu/watch.rs`).** Physical memory is one memfd mapped at A0/C0/E0000000, so a
texture's pages are mprotect'ed read-only in all three windows once its bytes have been read
(snapshot generation → protect → read, so a store during the read is never lost). A guest store
faults; the SIGSEGV handler (chained to the previous one, SA_ONSTACK) opens the page in all windows
under a spinlock, records the global generation for it and returns, so the store runs again. Per
frame a texture whose pages weren't written since its check is skipped. GPU writes (resolves,
memory-write fences) mark pages without protection changes. Textures straddling pages check every
page; a fault on a page another thread just opened is retried (bounded); a fault we don't own goes
to the previous handler. Kernel file reads into guest memory go through a host buffer (a read()
into a protected page fails with EFAULT instead of faulting). A texture the CPU rewrites at 3 checks
in a row (streamed/animated ones) goes back to hashing for 300 frames, so it doesn't fault every
frame. `ITC_TEXTURE_WATCH=0` restores rehashing. Tests: `cpu_writes_mark_pages_until_protected_again`
(straddling ranges, the E window alias, an unaligned store across pages) and
`other_threads_and_gpu_marks` (8 writer threads).

**Cheaper draws (61a33da).** Per race frame (~2300 draws): indices DMA'd as whole dwords and
expanded in place (1.06 ms); constants hashed from borrowed register blocks with the last 4 blocks
remembered per batch (0.55 ms); set 1 keyed by the bound textures only, with a last-key fast path
(0.48 ms); FxHash instead of SipHash in the renderer maps; IM_LOAD reuses the parsed microcode when
the guest bytes match; the front buffer untile copies runs of 4 texels. **D3D fences** (memory-write
packets, ~450-570 a frame) used to break the render pass and add two barriers each; now the newest
value per dword is written at the end of the batch with one barrier and one `cmd_update_buffer` per
run: GPU 11.4 → 7.5 ms. The words still land before the batch's timeline signal, which is what
the CPU side waits on.

**Logging.** Every ~30 s a frame took 22 ms in one XE_SWAP: the CP's debug line write() blocked on
a page under writeback (`ITC_CP_SLOW`). Log lines now go to a buffer written by a `log` thread
every 50 ms (and by `log::flush` at once, as before on crashes/exit). The fine draw timers cost ~0.5
ms of clock reads a frame; they're behind `ITC_RENDER_TIMERS=1`.

**First story race** (`scripts/autopress/throttle_first_race_60.txt`; at 60 the shop's Down bug picks
another car): 1070 race frames, mean interval 16.70 ms, 2 over 22 ms (texture upload bursts, CP
13 ms); CP busy 6.9 ms, GPU 7.2 ms. `ITC_FRAME_PROBE` game time / wall time over presented frames
5100-6100: 16.67 / 16.68 s (0.999): the race runs at normal speed. At 30 (default,
`throttle_first_race.txt`): every interval 33.3 ms (p99 33.6), CP busy 7.4 ms, GPU 7.1 ms.

**Correctness.** Road flicker check (first race at 30, frames 3450-3650, every frame dumped): no
odd-frame spike score over 12 (max 7.8 at 3454-3463, a gradual brightness change from mean 45 to 33
over ten frames, not single dark-road frames; frame 3600 looks right). Car shop at 30 (frames 1400-2400 every 25th): no black band
over rows 256-512. `ITC_VK_VALIDATION=1`: no messages in the attract race at 60 (110 s) or through
the first race at 30. `cargo test -p itc-runtime`: 104 passed (101 + the two watch tests + the
untile test).

## Renderer performance, round 2 (2026-12-11)
Audit at 120/240 with the D3D mirror (attract race, `ITC_NO_AUDIO=1`, 10 s windows; per-thread CPU
from /proc, `perf record -t` on the CP and render threads). The game waits for a vblank per frame,
so a frame over the period costs a whole one: at 240 a race frame took 6.5 ms (render thread 2.4 ms,
then 4.1 ms in BlockUntilIdle waiting for the CP), so two vblanks, so 120 frames/s at half speed.
The CP's ~6 ms: NVIDIA driver 27% (~25 state calls a draw), `read_indices` 12%, allocation 12%, memory
copies 7%, PM4 decoding 9%. The render thread spent ~30% in D3D's fence/ring spins (CBlocker::Check
8229D8A0 under BlockOnFence/BlockOnSecondaryPosition) and ~16% in our wait for the CP.

| | CP per race frame | GPU | frames/s at 120 | at 240 |
|---|---|---|---|---|
| before | 5.65 ms | 3.2 ms | 118 | 118 (0.49x) |
| index cache | 4.9 ms | 3.0 ms | 119.5 | 126 |
| + state skipping | 3.7 ms | 2.8 ms | 120.1 (1.00x) | 163 |
| + layout memo, reused lists | 3.3 ms | 2.8 ms | 120.1 (1.00x) | 160-238, mean 204 (0.67-0.99x) |

Single 10 s runs vary: the same "before" setup measured 95.7 to 118 frames/s at 120 on different runs.

- **Index cache (`vk/index_cache.rs`).** The final index list (endian swap, VGT_INDX_OFFSET, restart,
  strips and rectangles expanded, sprites) lives in a 64 MB host-visible buffer (device-local if
  possible), keyed by everything those steps read, until the game writes a page of the guest range
  (`watch`). D3D's ring (below 0x11A000) and packet indices go through the upload ring; a list whose
  range was written stays uncached for 300 frames; a full cache is dropped after the GPU is done with
  it. Attract run at 60: 2.17 M hits, 1214 lists built. The index buffer is bound once per command
  buffer and each draw passes its first index. `ITC_INDEX_CACHE=0` turns it off.
- **Vertex cache (`vk/vertex_cache.rs`, 2026-12-17, on by default).** Shaders fetch vertices from guest memory
  in RAM, over PCIe: at 3x a race frame read about 75 MB on Windows, and the passes with many vertices took 1.7-1.9x
  as long as on Linux. The pages draws read are copied once to the resolve shadow (device-local, same offsets), and
  a draw whose ranges are all current there gets set 0 over the shadow. Write-protected (`watch`); a written page
  stays uncached for 300 frames; D3D's ring, resolved ranges and pages the GPU writes in the same batch are never
  copied. The copies run in a command buffer in front of the batch's. Windows, 3x 21:9 demo race: 198 -> 240
  frames/s, GPU 5.0 -> 2.5 ms, PCIe 15 -> 1 GB/s, 23 MB copied in all; frames byte-identical. Linux, the
  same race: GPU 3.3-4.0 -> 2.3-2.7 ms, PCIe 8-11 -> under 0.7 GB/s (docs/plans/windows-linux-check.md, section
  4). `ITC_VERTEX_CACHE=0` turns it off; `ITC_VERTEX_CACHE_CHECK=1` compares the copies with guest memory at every use.
- **State skipping.** A draw binds and sets only what differs from the previous draw in the same
  command buffer (`DrawState`); forgotten at a new command buffer and after the EDRAM load pass (the
  only other graphics recording in those buffers). `ITC_STATE_SKIP=0` sets everything every draw.
- **Layout memo.** A texture's layout and guest ranges are kept per fetch constant (6 words) instead
  of being rebuilt per draw; the per-draw texture use and binding lists are reused.
- **Checked:** attract race frames 2400-2520 (every frame) byte-identical to runs with both switches
  off, for both of the race's colour filters (warm and greyscale, picked per run); title and menus,
  every 100th frame 300-2000, identical. Story playthrough to the garage (every 75th frame): 57 of 75
  identical, the rest after a cutscene that started a frame apart; every frame 3260-3420 of a second
  pair of runs identical. 105 tests pass.
- **Comparing runs:** the attract race starts a frame earlier or later from run to run (loading runs
  in real time) and picks one of two colour filters, so compare consecutive frames with an offset
  search, against a reference run with the same filter.
- **Left:** the attract demo ends after about the same number of frames at 120 and 240, so it is
  shorter in game time at 240 (a frame-count site not rescaled; demo only). The render thread still
  waits for the CP each frame, so at 240 a frame over 4.17 ms drops to two vblanks. Remaining CP
  time is PM4 decoding, shader state loads and the driver; step 6 of the D3D mirror removes the
  decoding.

## Resolution scale (2026-12-12)
The overlay's "Resolution" row (1x, 2x, 3x, 4x; was a SOON slider in percent) renders at that
multiple of 1280x720 and presents the larger frame; applied live at the next frame. Design in
`docs/plans/gpu-renderer.md` (Resolution scale): scaled render targets, 1x resolves into guest memory
as before, plus a scaled copy of each resolve destination that textures and the swap use.

- **Checked:** 1x unchanged: attract race frames 2400-2520 of the new build byte-identical (at a
  1-frame offset) to the main binary's for two of three runs; the third (a short run under load)
  got a variant no run of either binary showed. The attract race has more than two variants (filter
  and camera vary with load timing; five main-binary runs gave four), so compare against several
  reference runs, with `ITC_MENU_RATE=off`. 2x/3x/4x: attract race, title, menus, car shop (its 3D
  preview is rendered to a texture), movies, story race with HUD all correct and sharper; the 2x race
  box-downsampled to 720p differs from 1x by 3-5 levels mean (finer geometry and texture detail).
  Validation layer at 2x: no messages. Live switches 1x-4x-1x-2x-3x-1x mid-race: no glitched frame.
  Tests pass (xenos adds a `SystemConstants` layout test).
- **Cost** (attract race, 120 cap): 1x and 2x hold 120 (GPU 2.2 and 4.2 ms); 3x 86 frames/s (GPU
  9.0 ms), 4x 61 (GPU 15.1 ms), GPU-bound; GPU memory 0.9 / 1.7 / 2.8 / 4.4 GB.
- **Left:** see the renderer plan's Left (8/16 bpp destinations and mipmapped textures over resolved
  memory stay at 1x).

## Frame limiter (2026-12-12)
The Frame limit is now a limit: below it the game runs at normal speed at the rate reached (down
to 30), instead of in slow motion. Design in `docs/framerate.md` (Status): a host limiter in place of
the game's vblank wait (hook on `sub_8258DAA8`), and a step k from each frame's measured length.
The car's step fields, which the car init sets once, are rewritten per frame by a new site in the
per-car loop (820C3030). Two physics steps share a frame between 30 and 60.

- **Speed** (race clock 826C2D80 over wall time, race frames only; this machine was slow that
  day):

  | case | before | after |
  |---|---|---|
  | limit 240, ~227-236 frames/s reached | 0.958x | 0.990x (story race 1.02x) |
  | limit 120 at 4x scale, GPU-bound ~61 frames/s | 0.503x | 0.996x |
  | limit 60 at 4x and 2.4:1, ~45 frames/s (two steps a frame) | — | 0.993x |
  | live 240 → 60 → 240 mid-race | — | 1.000x, car speed continuous |
- **Physics:** at ~45 frames/s against a fixed 60, car 0 keeps the same line (0.1-0.5 m off). It drifts
  0.5 s behind between 10 and 20 s of race clock, then holds; fixed 60 vs 30 already showed +0.37 s.
- **Unchanged:** `ITC_FRAME_CLOCK` runs (fixed step) are byte-identical to the previous main build
  (attract frames 2400-2520, 121/121, once a perturbed run hit the same random version). The scripted
  story at 240 reaches its scenes at the same game frames (275, 1158, 2080, 3163) and finishes the
  first race. Tests pass (rules checked for any k).
- **Left:** the battle race still ends early above 30 (Known issues in framerate.md). Fades and pad
  repeat take the k of the moment they start.

## 21:9 gameplay (2026-12-12)
The overlay's "Aspect ratio" row (16:9 / 21:9, `ITC_ASPECT`): races and free roam fill a 21:9 window
(up to 2.4:1), with menus, loading screens, movies, the HUD and the pause menu kept 16:9. Design in
`docs/plans/gpu-renderer.md` (21:9 gameplay): the resolution scale made per axis, a hook on the
camera's projection build, and 2D UI narrowed to the centre 16:9.

- **Finding the camera:** the scene's VS c0-c3 is the view-projection (c1.y 4.659 matched the
  projection at 826BAC50). `ITC_WATCH_WRITE` on it led to `sub_820A3978` → `sub_82593500(cam, w, h)`,
  which stores w/h at +0x178/+0x17C and the aspect at +0x188, then `sub_825932E8(cam, &fov, &aspect,
  near, far)` builds the projection at +0x50 (row-major, reversed Z). Patching the matrix after the
  fact doesn't hold (rebuilt every frame); the hook scales the aspect argument for the two main camera
  objects (826BAC00, 826BAE50) during the call.
- **UI rule:** in the race frame the scene is composited into the 1280x720 back buffer (VS 2d09c3,
  PS 023bfd) and the HUD drawn over it (sprites, triangle lists for the speedometer, the minimap
  drawn to a 320-wide target first, then composited). Draws there that sample no frame-sized scaled
  texture are UI. The minimap needed the width test (a first rule "no scaled texture at all" left it
  wide); fades and the pause menu's band need edge vertices kept (`FLAG_UI_EDGES`); a long line strip
  running off-screen showed the edge band has to be narrow (4 game pixels).
- **Checked:** 16:9 unchanged: attract race frames 2400-2520 byte-identical to the pre-UI build's
  (121/121) once a perturbed run (`taskset`) got the same random variant. 21:9 at 1x (1680x720) and
  2x (3360x1440): the attract race has a wider view with cars at the 16:9 size and no edge pop-in;
  story first race: loading, countdown, HUD, minimap, pause menu (race wide behind it), race end
  fade (full width), loading and garage at 1280x720; the HUD's centre 1280 columns match the 16:9
  frame. Scale switches only at race start and end. Validation layer at 21:9: no messages. Tests
  pass (xenos layout test at 192 bytes; overlay row and settings file tests).
- **Cost** (attract race; the machine was slower that day, frame rates not comparable): GPU 1.49 →
  2.01 ms at 1x, 4.20 → 5.50 ms at 2x (+31% pixels).
- **Left:** see the renderer plan's Left (live overlay switch in a window, free roam).
- **Cockpit mirror (2026-12-13):** the rear-view mirror came out 21:9 wide, past its frame: it's
  rendered to a 512x128 target and pasted onto the scene as a screen-space quad, which the wide scene
  stretched. Such pasted images (viewport transform off, at most half the target wide, under half
  its height) now stay 16:9 like the UI (renderer plan, "Pasted images"). Checked in the first race
  cycling views with Y: the mirror sits in its frame and shows the same view as at 16:9; nothing
  else in the race matched the rule.

## Renderer performance, round 3 (2026-12-12)
At the 240 limit the attract race ran at ~186 frames/s although the GPU needed 1.4 ms and the CP
1.6-3 ms a frame. The game's render thread (guest 8, 72% of a core) spent ~26% in D3D's fence
spin (`CBlocker::Check` 8229D8A0 under BlockOnFence/BlockUntilIdle) and ~35% building PM4
(SetPending_*, DrawIndexedVertices). `ITC_D3D_TRACE` over 21 frames: ~1.2 ms a frame in
BlockUntilIdle waiting for the CP to catch up, ~0.5 ms in BlockOnFence for ring space (one real wait
a frame; ~215 calls return at once). A frame over 4.17 ms waits for a second vblank.

- **Not the kick-offs.** Kicking D3D's segment off every 32-128 draws (a hook after
  Draw(Indexed)Vertices) changed nothing: D3D already kicks every few draws. The CP read 88 kicks at
  once because it was still busy with the last batch. The CP is the slower side, so its time per draw
  is the lever. Removed.
- **Constants** (`cp::ConstGens`): constant writes (SET_CONSTANT, LOAD_ALU_CONSTANT,
  SET_SHADER_CONSTANTS) go straight into the register file with no MMIO mirror, and bump a counter
  per block. The renderer reuses an uploaded block while its counter is unchanged (it used to compare
  8 KB of floats per draw and keep a copy).
- **Shaders and pipeline memo**: the last draw's shader modules, ids and translations, and its
  pipeline, skip the cache lookups. The draw borrows them instead of cloning `Arc`s. The atomic
  decrement showed as 7.7% of the CP: a locked instruction waits for the ring writes before it
  (write-combined memory).
- **Inline shader loads** (IM_LOAD_IMMEDIATE) are looked up by a fast word hash checked against the
  stored words, with no allocation or byte-wise FNV on a repeat. **Draw packets** decode from a stack
  array. **Clock reads per draw and texture** happen only with `ITC_RENDER_TIMERS=1`.
- **Results** (race frames, 240 limit): attract race 1x 186 -> 237 frames/s (p95 8.4 -> 4.3 ms), story
  race 171 -> 235, attract race 2x 135 -> 160. CP per race frame 3.12 -> 2.32 ms.
- **Checked:** attract race frames 2400-2520 byte-identical to main-binary runs of the same variant
  (one at offset 0 for all 121 frames). Story to the first race and back (every 75th frame): scenes at
  the same frames; the differing frames show other random content (loading tip, licence plate). Tests
  pass.
- **Left:** the CP's own PM4 decoding (`execute_buffer` ~14%), texture lookups per draw (~9%),
  set 1 (~3%) and shader loads from memory (byte compare per IM_LOAD, ~3%). D3D mirror step 6
  removes the decoding.

## D3D mirror steps 6 and 7 (2026-12-12)
- **Step 6: the state copy in Rust** (`d3d/state.rs`). D3D's SetPending helpers walk the dirty bits
  of the device's register shadow and write one type-0 packet per run; they were ~13% of the render
  thread at 240. They now run natively, writing the same bytes (checked on 25 M flushes, attract and
  story), and the CP applies type-0 runs in bulk. Keeping the data in the ring, not in a side queue,
  keeps D3D's tiled replay, predication and kick-off cadence as they were. Frame rate unchanged
  (the CP's draw work limits), details in `docs/plans/d3d-mirror.md` "Results, steps 6 and 7".
- **Step 7: the hub's tiled pass as one tile** (`d3d/tiling.rs`). Tiling is only the hub's 3D
  scene (scene 2, every frame), not the races. One tile halves its draws (835 → 393 in the car shop)
  and cuts the CP's time 2-3x; at 2x and up the shop's car is now rendered at the chosen scale (the
  bands loaded at 1x). Targets with the mirror are at least 720 rows.
- **Profiling here:** `perf record -F 1500` with no call graphs (`-g` is refused: paranoid 2 and no
  kernel callchains), launched as the game's parent with `-D` for the start delay; attaching with
  `-p` fails. `perf report --comm guest-8` / `--comm gpu-cp` splits the render thread and the CP.

## GPU time at 2x and 3x (2026-12-12)
- **Per-pass GPU timer** (`ITC_GPU_PASSES=N`, `gpu/vk/passes.rs`): timestamps at the start of each
  render pass and each kind of copy; logs GPU ms per frame by label, and the GPU's idle time
  between batches. Attract race, main: at 2x 5.6 ms a frame, of which the resolve → scaled surface
  → untile → image chain was 55%; at 3x 10.0 ms and 67%.
- **Scaled surfaces are linear and host-order** now: only the GPU reads them, so the guest's tiling
  and endian were undone again by an untile pass for every texture loaded from them. Textures that
  need no conversion are one buffer-to-image copy; depth conversions still go through the untile
  shader (with a linear source). Pixels identical (2x, menu frames byte for byte).
- **Feeding the GPU** (`ITC_GPU_FEED`, default every 16 draws): the CP submitted only at the end of
  a ring segment (~380 draws), and the GPU, waiting for it, idled ~1 ms a frame at 2x. Submitting
  early whenever the GPU has finished halves that (6.5 → 10-11 batches a frame).
- **No effect, left out:** a 4-16 MiB D3D ring (the 1 MiB default is set at Direct3D_CreateDevice,
  RingBufferParameters at +0x48 of the presentation parameters) and spinning the CP instead of its
  100 us sleep. The render thread's ~3 ms a frame in BlockOnFence from StartNewSegment is D3D's own
  one-frame-ahead limit: the first new segment after a Present waits for that Present's fence
  (dev+0x34E4, set at 822A0E30), whatever the ring size.
- Race frames/s (7400-9300, frame clock, 240 cap): 2x 155-158 → 165, 3x 103-104 → 113-114.
  Left at 3x (8.5 ms): scaled copies 2.95, scene pass 1.6, present 1.4, resolves 1.1 (gpu-renderer.md
  "Left").

## CPU: XAudio's spin (2026-12-12)
- Profile of the attract race at 240 on 3 cores (`taskset -c 0-2`): gpu-cp 32%, render thread
  (guest-8) 25%, guest-main 14%, and guest-9 and guest-10 12-13% each, nearly all of it in one
  xaudio.lib function (8245A940): a rendezvous where each processing thread sets its byte of an
  8-byte word and spins until every flagged processor's byte is set. On the console each had a
  hardware thread; here they took cores from the CP and the render thread.
- It now runs natively with a short spin and then `yield_now` (`game/spin.rs`, `ITC_SPIN_YIELD=0`
  for the guest's own). guest-9/10 fell to ~2% of samples. Race frames 7400-9300 (frame clock),
  3 runs each, very noisy: 3 cores 164 → 177 frames/s; 16 cores unchanged within noise.
- D3D's fence spin (CBlocker::Check, ~8% of the render thread on 3 cores) was given a yield too:
  no gain on 3 cores, ~2% slower on 16 (4 runs each), so it was left out.
- What is left on the CPU (same profile): the CP (NVIDIA driver ~13% of it, `draw_with`, texture
  lookups, IM_LOAD byte compares in `load_from_memory`, malloc/free ~5%), and the game's own code
  on guest-main spread over many functions.

## CPU: guest code generation, cheap fixes (2026-12-12)
- Profile of guest-main (attract race, 3 cores): ~19% in `ldv`/`stv`, whose `[u8; 16]::reverse()`
  stays 16 byte moves at the guest crates' opt-level 2 and stalls the next wide load (store
  forwarding); ~25% register traffic through the context struct; 6-7% CR/XER; 4% calls.
- `ldv`/`stv`, `g8`/`from_g8` and `g16`/`from_g16` now reverse with one SSSE3 shuffle
  (`abi::mem::rev16`, `rev16x8`), and LLVM's DFA jump threading is on (`.cargo/config.toml`,
  `-enable-dfa-jump-thread`, for the `loop { match }` dispatch). CPU ms a frame over race frames
  7400-9300 (bench.py, interleaved runs): guest-main 2.10 → 1.83 (-13%), guest-8 3.03 → 3.05.
  Either alone: shuffle -7%, jump threading -5% (but guest-8 +3%). Pixels identical (menu
  frames 2370-2450). Frames/s can't show it: the GPU thread limits on 16 cores (224-229 for
  every binary) and the race variant swings 3 cores between 130 and 195.
- **No gain, left out:** skipping XER.SO in compares (no OE forms, no mfxer/mcrxr; the one mtxer,
  825B8A38, is the unwinder's context restore), static relocation model (GOT calls 88k → 6k),
  guest opt-level 3 and thin LTO (both ~10% slower on guest-main). The `[build]` rustflags are
  never used on this host: the target section's take precedence.
- Next, recompiler work: guest registers in locals instead of the context (est. 15-30%), guest
  memory through one fixed base, structured control flow instead of `loop { match }`, then PGO.
  (Registers in locals: below, 2026-12-13; 11% on guest-main for leaf functions only.)

## Scaled textures by a compute shader (2026-12-13)
- Profile at the user's settings (2x, 21:9 so 2.625x2, 240 limit; attract race frames 8101-8400,
  `ITC_GPU_PASSES`): GPU 6.85 ms busy a frame, of it "Scaled" 2.19 ms. Per copy, the
  buffer-to-image copies from scaled surfaces ran at 50-100 GB/s (2688x1152: 0.25 ms each, 3 a
  frame), while the untile compute shader moved the same bytes at ~700 GB/s; the depth maps took
  an untile and then the slow copy.
- Scaled textures (single-level 2D, 4/8/16 bytes a texel) are now created with `MUTABLE_FORMAT |
  EXTENDED_USAGE` and storage usage, and one dispatch of the store shader (`host_shaders::store_cs`,
  R32/R32G32/R32G32B32A32 uint view) writes them from the surface rows, converting 24-bit depth as
  the untile shader does. Sampled views restrict their usage to sampling. `ITC_SCALED_STORE=0`:
  the copy.
- "Scaled" 2.19 → 0.56 ms, GPU busy 6.85 → 5.05 ms. Race frames/s at 2.625x2 without the frame
  clock (race span of each run, 3 interleaved runs each): 121.0 115.4 123.6 → 154.0 153.4 151.3.
- `ITC_FRAME_CLOCK` runs keep the game's vblank pacing, so their frame intervals are 4.17 or
  8.33 ms only: below 240 they understate a gain (122.9 → 140.0). Measure frames/s without it.
- Checks: Khronos validation silent on both paths, tests pass, 4x runs. Menu frames 2390-2430
  differ from the copy path only in an animated element (rows 34-215), as much as two copy-path
  runs differ from each other; race frames (contact sheets of frames 7600-8800) show the same
  scenes, the random filter variant aside.

## Present through a shared image (2026-12-13)
- Before, every frame went GPU → host-visible slot (19 MB at 2.625x2, over PCIe: "Present" 0.87 ms
  of GPU) → `GpuFrame::read`'s CPU copy → the window's staging buffer (a second CPU copy) → an
  upload on the window's own Vulkan device → blit. Headless runs paid the first copy too.
- Now a present slot also holds a device-local image (B8G8R8A8, `MUTABLE_FORMAT |
  EXTENDED_USAGE`, dedicated memory exported as OPAQUE_FD). The store shader writes the frame into
  it through an R32_UINT view (from the scaled surface directly, or from the untiled rows), then a
  barrier releases it to `QUEUE_FAMILY_EXTERNAL`. The window (`window.rs`) imports each slot's
  image once (cached by slot id) when its device and driver UUIDs match the renderer's, waits for
  the frame's timeline value, acquires the image and blits from it. The previous frame's slot
  goes back to the renderer only after the window's fence.
- `gpu::consumer` says who reads frames: host (tests, a window that can't import), shared (the
  window imported), none (headless). The host copy is made only for host, or a frame
  `ITC_DUMP_FRAMES` will write. Slots are sized exactly; a free slot of another size (21:9 race
  between 16:9 menus) is retired once the GPU is past it. `ITC_SHARED_PRESENT=0`: the old path.
- Race at 2x and 21:9 (2.625x2), windowed, without the frame clock (race span, 3 interleaved
  runs each): 157.7 153.5 151.5 → 219.7 217.3 219.2 frames/s. Far more than the 0.87 ms: the two
  19 MB PCIe transfers a frame and the main thread's copies were in the renderer's way. Headless,
  "Present" is 0.002 ms.
- Checks: validation silent (windowed, title to race), tests pass, window dumps (`ITC_DUMP_WINDOW`)
  of menus and the 21:9 race look right, headless frame dumps match the earlier ones but for the
  stats overlay.

## CPU: guest registers in locals (2026-12-13)
- `crates/recomp/src/locals.rs` rewrites an emitted function so that the registers it uses
  (`ctx.r[N]`, `f`, `v`, `cr`, `lr`, `ctr`, `xer.so`/`ca`) are Rust locals. They are loaded on entry,
  stored back before calls and returns (only the ones the function writes) and reloaded after
  calls (all of them: no reliance on the ABI's nonvolatile registers). Functions that pass `ctx`
  anywhere else (mfcr, lwarx/stwcx, mtmsrd, mtcrf, setjmp frames) are left alone.
  `register_locals` in config/itc.toml picks `leaf` (default), `all` or `off`; `off` gives
  exactly the old output. `itc-recomp --register-locals MODE` overrides it, and `--locals-range
  LO-HI` limits it to a function address range (for bisecting).
- **Measured** (attract race frames between the 2.625x2 scale switches, 70 s headless runs, three
  interleaved per build, per-thread CPU from /proc):

  | build | guest-main ms/frame (all cores) | guest-main ms/frame (3 cores) |
  |---|---|---|
  | main | 1.86-1.90 | 1.78-1.89 |
  | `all` (15,798 functions) | 2.04-2.12 | 1.94-2.13 |
  | `leaf` (3,297 functions without calls) | 1.66-1.69 | 1.61-1.68 |

  `all` is ~5% slower than main, its binary is 30% bigger (92 vs 70 MB) and the guest crates
  take 2.7x longer to build: the stores and reloads at every one of the 72k call sites cost more
  than the context traffic they remove, and LLVM spills the locals of the big `loop { match }`
  functions anyway. `leaf` is 11% less guest-main CPU with a slightly smaller binary. The render
  thread (guest-8, mostly runtime code) and frames/s (GPU-bound) don't change.
- **LLVM miscompile.** With `all`, the game faulted 0.1 s in: bisecting by function range found
  `sub_823BB048`. Rewritten alone it stored 0 where its source stores a pointer loaded from the
  stack (on one path of its dispatch loop), and `sub_823BD5B0` later read that 0. A standalone
  copy of the function with stub callees reproduced it at opt-level 2 (not 0/1, not with
  `-C no-prepopulate-passes`), and `-opt-bisect-limit` named the machine pass:
  early tail duplication. The target rustflags now pass `-disable-early-taildup`; on main's code
  it makes no measurable difference.
- **Caveat:** between syncs the context is stale, so a fault's back chain, `ITC_SAMPLE` and the
  `--seconds` thread dump see a localized function's registers as of its entry. With `leaf`
  that's only leaf functions, which rarely move r1 or LR. The fault report now also prints the
  host pc as an offset into the binary (`llvm-symbolizer --obj=target/release/itc OFFSET`).
- **Checks:** recomp unit tests, the semantic tests with `all`, the runtime/abi/xenos tests; menu
  frames 2390-2430 byte-identical to main at the frame clock; race frames 2400-7400 identical,
  later ones differ only by the race's random colour filter; `throttle_first_race.txt` wins the
  race and reaches the garage (frame 4500).
- Next on the CPU side: fewer syncs at calls (reload only volatile registers, keep nonvolatile
  ones in locals; needs care with setjmp/longjmp and the unwinder), guest memory through one fixed
  base, structured control flow.

## The game's motion vectors, for a future DLSS / FSR (2026-12-13)
Not started; what's there to build on. Seen in a traced cockpit race frame (`ITC_DUMP_RESOLVES`,
first race, frame 3690).
- **Velocity buffer:** every race frame, for the motion blur, the game draws the scene again
  (about 400 draws, VS be1f6479dd33fcc4, PS a75784c9b19ecec1, with the scene's depth buffer) into a
  512x288 16_16 target, half the 1024x576 the scene renders at, resolved to guest memory (0598a000
  in that frame; texture format 25). The VS outputs this frame's and last frame's clip position;
  the PS writes `(cur.xy/cur.w - prev.xy/prev.w) * c511.x + c511.y`: R = x, G = y, NDC units, current
  minus previous, biased to 0.5 (decode `(v - c511.y) / c511.x`). Seen values 0.46..0.52; B = 0.
- **Consumer:** the motion blur, a screen-space rect list (VS c9d39c, PS 760ced2b054e8843) into the
  scene target sampling the scene (1024x576) and the velocity buffer.
- **For DLSS / FSR (upscaling or frame generation):** they want full-resolution float motion vectors
  plus depth and, for upscaling, a jittered projection (the camera hook on `sub_825932E8`,
  `game/widescreen.rs`, is where a jitter would go). Gaps: half resolution (coarse at edges), 16-bit
  fixed point, only in races (menus, garage and HUD have none), unknown whether other cars' own
  motion is in it (depends on whether each object gets its previous world matrix or only the
  camera's; check VS be1f64's constants on a car passing in a static-camera shot). Alternatives:
  upscale the buffer, or draw our own full-resolution vectors from the same draws (same VS, host PS
  into an RG16F target). Depth is the scene's EDRAM depth (base 936 in that frame). The 2D UI is
  drawn after, into the presented target, so it can be kept out of the upscaled image.

## Shader and pipeline caches (2026-12-13)
Translated shaders, the pipelines seen and the Vulkan pipeline cache are kept in `user/cache/`; at
startup the recorded pipelines are rebuilt on a worker thread (12 ms for the 114 of the story to the
garage). Second runs have no translations or pipeline creation on the CP thread: attract mode slow
draws 26 / 186 ms → 10 / 47 ms with a warm driver cache, 73 / 2812 ms → 8 / 40 ms with a cold one
(the rest aren't shader stalls). Details, checks and numbers: `docs/plans/pipeline-libraries.md`
"Done: persistent caches". The SPIR-V post-pass now hands out ids deterministically (two id orders
were possible for shaders with several textures). Off: `ITC_SHADER_CACHE=0`; `=verify` checks cached
translations against fresh ones.

## Two frames in flight (2026-12-13)
At 2x 21:9 (attract race, 240 limit) the GPU idled 0.8-1.0 ms a frame between batches. Keeping a
batch queued ahead (submitting while the GPU still had one) doubled the batches and changed nothing:
the CP had no work at those moments. The ring timeline (`ITC_CP_TIMELINE`, which now logs the wait
before each segment and how many batches the GPU was behind) showed why: after each swap the CP
waited 1.4-2.3 ms for the next segment, which arrived with the GPU idle. D3D's StartNewSegment
(8229EC00) blocks on the Present it just issued (dev+0x34E4, `BlockOnFence` from 8229ED40), so the
GPU finished frame N before the game recorded most of frame N+1. The `BlockOnFence` hook now makes
that wait on the Present before it (`ITC_FRAMES_AHEAD`, default 2; 1 = the game's own limit).
- Race frames/s, 3 interleaved runs each (race 1, race 2): 1 ahead 195-197, 162-171; 2 ahead
  200-203, 176-191; 3 ahead 201-205, 176-197 (no better than 2). GPU idle 0.82-1.01 → 0.34-0.36 ms
  a frame. Race 1 is partly at the 240 limit.
- Costs at most one frame of latency while the GPU limits (~5 ms here); at the frame limit the
  limiter paces the game and nothing more queues.
- Checks: story menu frames 2380-2440 byte-identical (frame clock); same warnings, no faults; race
  frames at 2x 21:9 look right.
- The ~0.35 ms of idle left isn't frame latency (3 ahead doesn't move it).
- Race "frames/s" here and below until "Partial resolves" are averages over the scale-switch spans,
  which include ~260 slow frames at each race's end: compare them with each other only. Inside
  the races most frames are at the 240 limit (see "Partial resolves no longer make ranges eager").


## Partial resolves no longer make ranges eager (2026-12-13)
Race 2 at 2x 21:9 spent 0.83 ms a frame in "Lazy" (16 copies of resolved textures from the shadow to
guest memory over PCIe); race 1 had none. When race 2 loaded, new resolve targets reused memory of
old lazy ranges. A resolve over part of its destination fills the rest of the shadow from guest
memory, so it materializes the lazy ranges it touches first, and `materialize` put every range it
wrote on the eager list, as if the CPU read it. The new resolves overlapping those (start, end)
pairs were then copied every frame. Only the GPU reads in that case: `materialize` now takes a
`lazy::Reader`, and `PartialResolve` copies once without making the range eager (the debug line
says which reader made a range eager).
- Race 2 frames/s, 3 interleaved runs: 174 185 201 → 206 209 204 (race 1 unchanged, 199-207).
  These span averages include ~260 slow frames at each race's end; frame by frame, race 2 went
  from 22-65% of frames at the 240 limit to 93-95%.
  GPU busy in race 2 4.32 → 3.59 ms a frame; no range goes eager in the attract run.
- Checks: story menu frames 2380-2440 byte-identical; race 2 frames look right; no faults.

## Scaled resolves straight into textures (2026-12-13)
- **Measuring at the limit.** Race frames/s averaged over the scale-switch spans read ~205 at 2x and
  ~209 at 1x, which looked like a CPU ceiling, but each span ends with ~260 slow frames. Frame by
  frame (`[gpu] frame` lines, race spans minus their last 260 frames), 1x holds 240 in 97-98% of
  frames; 2x 21:9 held it in 64-88% (race 1) and 88-98% (race 2), dipping to ~200 in heavy
  stretches. The GPU (~3.8 ms busy of a 4.17 ms frame) caused those dips.
- **The render thread at 240** (per-thread CPU from /proc, `perf record`): guest-8 is busy ~85%
  (10% in the kernel), gpu-cp ~60%, guest-main ~39%. Each frame the game calls BlockUntilIdle
  (from 82091BE4) and waits ~1 ms for the CP to read the frame; the rest of the gap to the Swap is
  the frame limiter.
- **Change** (`scaled.rs`): each resolve into a scaled surface was followed by the store shader
  copying the surface into the one texture that samples it, ~220 MB read and written a race frame
  (24 of 26 resolves). A surface now remembers that texture (its consumer). While the texture is
  current, covers the resolve's rectangle and is read by nothing else, the resolve writes its
  storage view directly: colour resolves only the image, the buffer then marked stale; depth
  resolves the buffer and the image (converted to float as the store does). When the buffer is
  needed while stale (another texture, a present, a partial resolve the image doesn't cover, a
  regrown surface), the image is copied back into it and the surface resolves into the buffer
  from then on. `ITC_RESOLVE_IMAGE=0`: the old path.
- **Shader.** A separately written entry point rounded differently (frames 1-4 levels off in
  places, `to_unorm`'s multiply-add compiled differently); the image variant is now the resolve
  shader itself with its two stores redirected, and writes exactly the store's bytes.
- **Results** (2x 21:9, 240 limit, 3 interleaved runs): GPU busy a race frame 3.73-3.98 → 2.96-3.22
  ms ("Scaled" 0.49 ms gone, resolves unchanged); frames at 240: race 1 77-88% → 98-99%, race 2
  88-98% → 98-99%; p99 frame 5.3-6.9 → 4.5-5.4 ms. As good as 1x.
- **Checks.** `ITC_RESOLVE_IMAGE_VERIFY=a|b` does the same GPU work both ways and keeps the store's
  result (a) or the direct write's (b): story frames 2380-4400 (every 20th, frame clock, 2x 21:9)
  identical, 102 of 102. With and without the change, frames match through 3220 and then differ
  by game timing, as with the shader cache (the old path is deterministic run to run, and the
  extra GPU work of the verify mode alone moves the race the same way). Validation silent, tests
  pass.

## Left-list gaps checked (2026-12-13)
`ITC_GAPS=1` counts every draw, texture and resolve that hits a known gap in the renderer and logs
the first of each with its frame and shader hashes. Run over the story to the first race (2x 21:9)
and 100 s of attract races (1x and 2x 21:9), MSAA on (the default). What the game hits:
- **2x MSAA targets**: nearly every draw with MSAA on. With `msaa = "off"` (the overlay setting)
  every target is 1x, so pipeline records from such a `user/` are all single-sampled; the shader
  pack builds 2x/4x fragment parts too when MSAA is on.
- **Slot 6 fetched as a cube while its fetch constant is 2D** (DXT 1024x1024 or 256x256, ~25,000
  draws in the story, PS 128e44f6...): the shader fetches unconditionally and adds the result times
  c64.y. We bind the zeroed cube fallback; hardware would read the 2D texture as a cube, so the game
  can only look right with c64.y = 0 there, which our result matches.
- **16_16 fixed render target resolved to k_16_16** (512x288 at 2x, the half-res velocity buffer):
  written by a pass-through colour shader (be2bad7b/81bd4f02), sampled unsigned with no exponent
  adjust, and decoded as value + c255.z (a 0.5 bias). The values stay in 0..1, so the unorm resolve
  loses nothing.
- **ParamShade** (SQ_INTERPOLATOR_CNTL bits 0-15): the game sets exactly the bits of the
  interpolators it uses (1 interpolator 0x1, 5 0x1F, 13 0x1FFF), so set means interpolated. Clear
  bits on a used interpolator (flat) only on the startup clears (equal vertex colours) and on a VS
  that exports nothing (9e91e58e: the PS reads an undefined value either way).
- **Point lists** (~1,400 a second): every one writes nothing (colour mask 0, depth off, a
  pass-through shader pair), counted as no-ops before any sprite work; likely D3D's own.
  `EVENT_WRITE_ZPD` (occlusion queries) never came in 60 s of attract.

Not hit at all: resolution-scale 1x fallbacks over scaled surfaces, 8/16 bpp resolves at a scale,
1D textures, mixed signs, texture exponent adjust (which isn't applied), rare formats, unsupported
resolve formats, depth resolves to non-32 bpp, gamma render targets, alpha-to-mask, user clip
planes, shader notes (memexport, unknown opcodes). The EDRAM "8/16 bpp formats" and "64 bpp
depth" items were never gaps (EDRAM has no such formats). Free roam, other tracks and modes aren't
covered: re-run with `ITC_GAPS=1` there.

## Patched vertex shaders on a first run (2026-12-14)
The game's D3D patches a vertex shader the first time it draws it with a vertex declaration
(`PatchVertexShaderToMatchVertexDeclaration` 822AE340 from `SetPending_Shaders` 822AED18), so the
patched microcode only exists at draw time: hooking the patch gives no head start. Comparing a
story run's dumped shaders (`ITC_DUMP_SHADERS`) with the pack: 36 of the 37 drawn vertex shaders
have a shader of the same length in the pack, and 30 of them differ from it only in vertex fetch
instructions. The patch rewrites every field of a fetch the declaration decides, including the
destination register and swizzle (fetches come out in stream order, e.g. `r1.xyzw` in the data
becomes `r2.zyxw` for a BGRA colour), and sets prefetch counts and mini fetches; the pack's
interpolator counts match the runtime's for all 30. A shader translated with those fields read
from push constants (`xenos::generic`) stands in for every patched copy while the copy's own part
compiles: pre-rasterization stalls in a cold story run went from 36 draws (663 ms) to 7 (125 ms).
Details and checks: `docs/plans/pipeline-libraries.md`. With `=keep` (generic pipelines for the whole run)
the race's timing drifts by about a frame against the reference although the frame clock is on
(why isn't known: something the game reads depends on how the GPU work runs), so race frames
were compared by eye.

## Frames that miss 240 (2026-12-14)
Attract races at 2x 21:9, 240 limit, MSAA off (the user's settings), frame by frame (race spans
minus their last 260 frames): 93%, 93% and 98% of frames at the limit. Of the ~250 slow frames,
~180 are GPU-bound (the frame's GPU work over 4 ms), ~60 CP-bound (CP busy over 4 ms, ~1 ms over
each), 5 had texture uploads. The GPU-bound ones come in stretches of ~100 frames (one per race,
where the camera runs along the perforated sound barriers under the lamps) at 9-14 ms of GPU time,
with the same draw counts as frames at 3 ms.
- Per pass (`ITC_GPU_PASSES=10`): the scene pass (pitch 1040, format 3) goes from 1.3 to 9.4 ms.
- Per draw (`ITC_GPU_DRAWS=1`, new): two shader pairs, VS ebd0f214/PS 82d3801f (0.27 → 4.4 ms) and
  VS 51a9b940/PS ffe4ad2c (0.12 → 3.2 ms). Both are the lit environment material: 24 texture
  fetches, 16 of them shadow-map taps (slot 8) inside a predicated branch taken in a light's area,
  translated as a `pc` dispatch loop (forward `cjmp`s) with an `if (p0)` around each instruction.
- Not the cause: anisotropy (the game asks for at most 2x; capping it at 1x changed nothing).
  Dropping the `discard` every pixel shader ends with (alpha test, kill) for shaders without kill
  was inconclusive: attract camera paths differ run to run even with the frame clock, so the heavy
  stretch didn't line up (means over the run 2.36 vs 2.29 ms).
- At 1x the same stretch is ~4x fewer pixels, so this is the cost of 2x 21:9 (4.8 Mpixels) at 240
  for this material; the game's design budget was 720p at 30/60.
- **Fix: if/else in the structured path.** The material's only unstructured jumps were if/else:
  a then-block ending in an unconditional jump past the else block. `is_simple` now accepts an
  unconditional forward jump that ends the innermost open if (closing alone right after it) and
  lands inside the enclosing if, and `emit_simple` writes `} else {`. Of the 81 shaders dumped from
  story and attract, 12 used the dispatch loop; the 3 lit-material ones (82d3801f, ffe4ad2c,
  d257286d) are now structured, the other 9 have loops. No other translation changed.
- **Results** (attract, 2x 21:9, 240, MSAA off, 120 s, before/after alternating, two runs each):
  race 1 93%/93% → 99%/99% of frames at 240, p99 11.7/11.0 → 4.6/4.6 ms; GPU-bound slow frames
  in race 1 101/96 (516/437 ms over) → 0/0. Races 2 and 3 unchanged (96-99%). With
  `ITC_GPU_DRAWS`, heavy lit stretches (4.5-8.7 ms a frame in the lit material) were in 5 of 6
  before runs and in none of 5 after runs (at most 1.1 ms); in ordinary frames the material costs
  the same (0.3-0.6 ms). The slow frames left are CP-bound (CP busy over 4 ms, ~1 ms over each).
- Checks: xenos tests (new `structured_if_else`) and the corpus test; `ITC_VK_VALIDATION=1`
  clean through the first attract race; story menu frames 2380-3180 byte-identical. Race frames
  can't be compared byte for byte at the moment: two runs of the same build diverge from the race
  start (frame 3200), with or without `ITC_GENERIC_FETCH=0`, as different camera positions; the
  lit walls look right by eye.

## CP leftovers: texture sets (2026-12-14)
Attract at 2x 21:9, 240 limit (the slow frames left after the lit-material fix were CP-bound).
- **Profile** (`perf record --user-callchains -e cycles:u --call-graph dwarf`: user-space call
  graphs work at paranoid 2, `-g` alone doesn't): of the CP thread, our code 55%, the NVIDIA driver
  29%, libc 13.5% (malloc/free ~6%, memmove ~4%). The biggest attributed driver caller was `set1`,
  the draw's texture descriptor set, plus its malloc/free.
- **Why:** set 1 has 96 bindings (32 slots each for 2D, 3D and cube) and every new set wrote all of
  them, dummies included. Sets are cached by their textures, but the cache belongs to the batch's
  descriptor pools and is cleared at every submit (~16 a frame from the GPU feed), so ~640-700 sets
  a frame were written: ~65,000 descriptor writes.
- **Fix:** with `descriptorBindingPartiallyBound` (Vulkan 1.2 feature, set 1's bindings flagged
  PARTIALLY_BOUND) only the draw's textures are written, from stack arrays. A texture that can't be
  loaded now gets the dummy explicitly (the shader samples it). `ITC_PARTIAL_SET1=0` writes all 96.
- **Results** (race frames, two runs against a main run between them): CP busy per frame 2.61 /
  3.35 / 2.96 ms (races 1-3) → 2.13 / 2.13 / 2.10 and 2.07 / 2.25 / 1.96; p99 4.2-5.0 → 2.9-3.5 ms.
  Frames at 240: 99 / 96 / 98% → 100% in all six races; slow frames 110 → 8 and 7 (texture
  uploads and game-side, no CP-bound ones). Driver samples on the CP -31%, libc -36%.
- **Checks:** `ITC_VK_VALIDATION=1` clean through the first attract race (the layer loaded, checked
  with `VK_LOADER_DEBUG=layer`); story menu frames 2380-3220 byte-identical to main; runtime tests.
- **Left on the CP** (~2.1 ms a race frame): the driver ~23%, `draw_with` 10%, texture lookups per
  draw ~10% (`texture`, `texture_view`, the TexKey map), PM4 decoding ~13% (`execute_buffer`,
  `execute_type3`, `set_registers`), memmove 5%, shader loads from memory ~6% (byte compare per
  IM_LOAD).

**Texture memo** (same day). A texture use already checked this frame still decoded the fetch
constant, looked up its layout, built its key, looked for a scaled surface (at 2x recomputing the
scaled layout every time), and looked up the texture, sampler and view: ~10% of the CP for ~2,860
uses a frame. `texture` now memoises the result by the six fetch words and the dimension.
- **Valid while** the frame, the CPU write-fault count (`watch::FAULTS`; scaled surfaces see CPU
  writes at once) and a texture epoch (bumped when scaled textures are dropped or a new scaled
  surface retires others) are unchanged. A resolve drops only the entries whose guest ranges it
  overlaps; other GPU writes are seen at the next frame, as before. A lookup that resolved or loaded
  something isn't stored; None results aren't either. Off with `ITC_GAPS`, `ITC_D3D_HAZARDS` and
  `ITC_TEX_MEMO=0`. The frame line counts hits and full lookups.
- **Hits:** 2,497 of 2,856 uses a race frame (87%). Stamping with every write (resolves and GPU
  memory writes) instead gave 42%.
- **Results** (race frames, memo / previous / memo): CP per frame 1.91 / 1.72 / 1.92 and 1.87 /
  2.03 / 1.92 ms against 2.10 / 2.24 / 2.23; p99 2.6-3.3 against 3.1-3.7 ms.
- **Checks:** story menu frames 2380-3180 byte-identical to the previous commit; validation clean
  through the first attract race; runtime tests (`gpu::tests::wait_reg_mem_waits_for_memory`
  failed once in a full parallel run and passed in 4 more full runs and 6 alone: a flaky test).

**Shader loads and fence marks** (same day). `load_from_memory` (IM_LOAD) was ~6% of the CP. Its
byte compare (memcmp 1.6%) wasn't the main cost: ~90% of its samples were the `Arc` reference
count of the bound shader (a locked add for the new one, a locked sub for the old), waiting for
the CP's earlier writes to write-combined memory.
- **Bound by plain reference:** every unique microcode is kept for the run anyway, so it's leaked
  and `ShaderState::vs`/`ps` are `&'static Microcode`: binding is a pointer store.
- **No byte compare while unwritten:** an IM_LOAD source's pages are closed once its bytes are
  read (`watch`, as for textures); a load with nothing written there since skips the compare.
  After three writes that left the bytes as they were, the source is compared every time instead
  (no protect calls). Write faults over a 120 s attract run: 45,942 → 48,187.
- **Fence marks at the flush:** `record_memory_write` (~600 fences a race frame, deferred to
  `flush_fences`) marked each for the page watch at once (three locked operations each); the mark
  now happens at the flush, once per run of words, when the write is actually recorded.
- **Results:** CP per 1,000 race draws 0.873-0.928 (five runs of the previous commit, mean 0.89)
  → 0.872 and 0.829 ms; ~4-5%, near the run-to-run noise (CP ms per race frame varies 0.2-0.3 ms
  between runs with the attract camera, so per-draw time is the steadier measure). The removed
  waits partly move to the next locked instruction.
- **Checks:** story menu frames 2380-3180 byte-identical to the previous commit; runtime tests.
- **Tried, slower: the upload ring in cached memory.** The ring (constants, indices, system
  constants) is host-visible coherent memory, which on the RTX 5080 is type 2, system memory
  write-combined. Type 3 (the same plus HOST_CACHED) as a test (`host_buffer(.., cached)`):
  CP per 1,000 race draws 0.986 / 0.972 ms cached against 0.835 / 0.823 write-combined
  (alternating runs, 2x 21:9, 240), ~18% worse. Kept write-combined.

**Only the float constants read** (2026-12-15). Branch stacks (`perf record -e cycles:u -b`;
LBR call graphs aren't allowed at paranoid 2, plain branch stacks are) put ~70% of the CP's
memmove in `draw_with`'s ring writes, most of it the float constant block: 8 KB (512 vec4) written
~1,290 times a race frame, ~10 MB into write-combined memory.
- **Ranges:** the translator records the `fc` range each shader reads (`ShaderInfo::
  float_constants`, [lo, hi); a relative read covers its stage's 256; kept in `shaders.bin` and the
  pack, format `ITCSHD02`). The block is still allocated whole at its offset, but only the vertex
  and pixel shaders' ranges are copied in; the rest is stale. Reusing the previous block also needs
  its written ranges to cover this draw's. `ITC_CONST_RANGES=0` copies everything;
  `ITC_CONST_POISON=1` (a test) fills the skipped constants with NaN first.
- **Widths:** vertex shaders read 28 constants on average; pixel shaders 162, because the ones
  with lights read a few low constants and a few at 501-511, so a single range spans most of the
  stage.
- **Tried, slower: per-constant masks.** A 512-bit mask per shader, copied in runs (with the fetch
  constant block masked the same way by texture slots and vertex fetch constants) left only the
  words read: CP per 1,000 race draws 1.03 against 0.83 for main. In 8-constant chunks: 0.861 /
  0.867 against 0.844 / 0.841. More, smaller copies into write-combined memory cost more than the
  bytes they skip.
- **Results** (CP per 1,000 race draws, two pairs alternating with the previous commit): 0.822 /
  0.797 / 0.809 / 0.813 ms against 0.829 / 0.829 / 0.828 / 0.828, ~2.5%; every run lower.
- **Checks:** with `ITC_CONST_POISON=1`, generic vertex fetch both off and on, all 91 dumped
  story frames (2380-4180, races included) byte-identical to earlier full-upload runs (race
  frames vary run to run, but take one of a few paths; each matched one); `ITC_VK_VALIDATION=1`
  clean through the first attract race; runtime and xenos tests.

**PM4 reads without divisions** (same day). PM4 decoding was ~20% of the CP thread
(`execute_buffer` 8%, `execute_type3` 5.4%, `set_registers` 4.9%, `write_register` 2.2%). By source
line, most of it was integer division: `Reader` wrapped its position with `% size` on every dword,
and `execute_buffer` measured each packet with two more (one line, `used = (pos + size - start) %
size`, was 41% of `execute_buffer`). Indirect buffers are `dwords + 1` long, so the divisor is no
power of two. Positions now stay below the size and wrap by a compare; the ring's read and write
positions are reduced once per segment.
- **Results** (CP per 1,000 race draws, alternating with the previous commit): 0.791 / 0.796 ms
  against 0.832 / 0.823, ~4%.
- **Checks:** all 91 dumped story frames (2380-4180) byte-identical to earlier runs; runtime tests.
- Also seen: ~1.4% of the CP is `feclearexcept` (libm), called from code without symbols (the
  NVIDIA driver, by the branch stacks).

**Where the driver time comes from** (same day). The driver is ~31-35% of the CP thread. DWARF
call graphs don't unwind out of it, and plain branch stacks (32 branches) reach our code for only
~20% of its samples; recording calls only (`perf record -j any_call,u`) reaches it for ~68%. By our
call site, of the driver's samples: `cmd_bind_descriptor_sets` 20%, `cmd_draw_indexed` 13%,
`cmd_bind_pipeline` 11%, `allocate_descriptor_sets` 6% and `update_descriptor_sets` 4.5% (the
texture sets), resolves ~8%, the rest unattributed (each sample counted at the newest call
from the `itc` binary into `libnvidia-glcore` in its stack, mapped with `addr2line`).
- **Binds:** ~1,550 a race frame (of ~2,500 draws), over 80% with both new constant offsets and a
  new texture set, so binding only the set that changed made no difference (~1%, noise; not kept).
- **Texture sets kept across batches:** the set-1 cache was cleared at every submit (8-12 a race
  frame), so 600-760 sets a frame were allocated and written again. Texture views live until a
  scale change, so the sets now come from pools of their own and stay cached across batches. A
  scale change (`drop_scaled`) or 4,096 cached sets retire them all: the pools go with the batch
  being recorded and are reset once the GPU has finished it. Race frames now write 0 sets.
  `ITC_SET1_KEEP=0` clears the cache at each submit as before.
- **Results:** CP per 1,000 race draws, four pairs alternating on and off: 0.745 / 0.764 / 0.796 /
  0.731 ms against 0.805 / 0.818 / 0.777 / 0.770, ~4% on average (one pair the other way round:
  run-to-run noise is about as large as the gain).
- **Checks:** all 91 dumped story frames (2380-4180) byte-identical to earlier runs;
  `ITC_VK_VALIDATION=1` clean through the first attract race with seven resolution switches
  (`ITC_RES_SWITCH`, 1x to 4x, during the race); runtime tests.

## Texture uploads on the GPU (2026-12-15)
Story run to the first race (frames 0-6000, 2x 21:9, warm caches; `ITC_RENDER_TIMERS=1`, and
`ITC_TEX_LOG=1` for a line per load). Texture loads cost the CP 3.6 s over the run, and up to
~19 ms in one frame at the start of the race (65-120 new textures a frame).
- **Where it went:** nearly all in `texture::convert` for same-format (`Copy`) textures: untile
  and endian swap one block at a time, ~512 MB/s; 1.26 GB of loads in frames 2000-6000. A third
  of it was a video's three 8-bit planes, re-uploaded every frame (~7 ms a frame, ~200 MB/s for
  1-byte blocks). Creating each image was ~50 us more: an allocation of its own, plus a view made
  and destroyed at once.
- **Untiled on the GPU from guest memory:** with guest memory imported (the resolve compute
  path), a texture the CPU wrote, in a format the untile shader loads, is untiled by it straight
  from guest memory when the batch runs, as the Xenos reads textures at draw time; the CP only
  hashes it. The shader now also takes 1- and 2-byte blocks (one invocation packs a word, rows
  padded to whole words). `ITC_DIRECT_UNTILE=0` and `ITC_UNTILE_SMALL=0` turn these off.
- **Texture memory from an arena:** unscaled textures live until shutdown, so their memory comes
  from 64 MiB blocks (bump allocation; over 16 MiB gets its own), without the throwaway view;
  drivers also cap the allocation count, often at 4,096. Two blocks for the whole story run.
  `ITC_TEXTURE_ARENA=0` gives every texture its own allocation.
- **Results** (same run): texture CP time 3,616 → 190 ms (hashing 152 of it); frames with over
  2 ms of texture work 939 → 5. The race-start burst (frames 3165-3195): 65-69 → 21-28 ms, worst
  frame 18-19 → 4-9 ms. 413 new images there: creation 19.8 → 1.2 ms. Attract races: slow frames
  from texture uploads 7 → 0 over two runs each, CP per 1,000 race draws 0.730 / 0.722 → 0.708 /
  0.712 ms, no GPU-bound frames.
- **Left at the race start:** its first frame (3172) still spends ~13 ms outside textures,
  creating the scene's render targets and scaled surfaces (dedicated allocations; see "Render
  targets sized by the game's surfaces").
- **Checks:** a GPU test (`gpu_untile_matches_the_cpu`: 1-16 bytes a block, tiled and linear,
  every endian mode, widths not filling words) against the CPU untile; all 91 dumped story frames
  byte-identical to earlier runs, the video frames among them; `ITC_VK_VALIDATION=1` clean through
  the story to the race with seven resolution switches; runtime and xenos tests.

**EDRAM transfers: only off the mirror route** (same day). The Left list had "EDRAM transfers cost
~3 ms of GPU time a race frame" from 2026-12-03, before the D3D mirror. With the mirror (the
default) surfaces are images of their own and `rt_sync` returns at once: the attract race has 0
EDRAM checks, copies or transfers, and the GPU is busy ~2.9 ms a race frame (the 2x colour pass
33%, resolves 23%). With `ITC_D3D_MIRROR=0` the same race costs 7.2 ms: EDRAM transfers 2.5 ms
(~9 a frame; 18,850 copied and 152,383 converted over 60 s), lazy copies 1.7 ms. Left as is: only
that fallback pays it.

## Render targets sized by the game's surfaces (2026-12-15)
The Left item "a scene's first frame creates its render targets and scaled surfaces (~13 ms of CP
at the first race's start)". Most of it was the size of the targets. A render target (a placement
in EDRAM: base, pitch, MSAA, format) was an image as tall as the EDRAM rows below its base, up
to 4,096, also with the mirror, where at least 720 rows was the only rule. At the race's 2.625x2
scale that made 1280x2048, 560x4096 and 1040x2512 targets: 823 MiB for the race, 0.4-6 ms each
to create (the driver's dedicated allocations, 13-92 MiB).

- **Sized by the game's surfaces:** `D3DDevice_CreateSurface` (822A5E28, already hooked) records
  the tallest surface the game made at each placement (pitch, MSAA, EDRAM base;
  `d3d::surface_created`). With the mirror a target is that tall, and still at least 720 rows (a
  tiled pass fits whole). Placements without a surface keep the EDRAM rows. The game makes its
  surfaces at startup and while loading a race, before drawing into them. In the story run every
  race target is now 720 rows (1040x1024 for the 1024x1024 ones): 308 MiB instead of 823.
  `ITC_SURFACE_SIZES=0` sizes them by EDRAM as before.
- **A surface made later and taller:** checked at a frame's end, beside the scale switch. Targets
  shorter than their placement's tallest surface are dropped after one GPU wait and made again at
  their next use; contents aren't kept. A pass into the new rows before then is clipped to the old
  height for at most a frame. The story run never needs it. A test build that lifted the sizes at
  frame 2000 remade 3 targets in 1.2 ms, validation clean, menu frames unchanged.
- **Results** (story run, race start): the first visible frame (3173, end of the fade-in) creates
  11 targets in 3.5 ms instead of 12.7 and 14 scaled surfaces in 1.7 ms instead of 3.0. Frames
  3167-3168 (8.0 + 1.3 ms, was 11.1 + 2.6) and the 21:9 scale switch at 3166 (14 targets dropped,
  42 → 26 ms) fall in black frames. The switch back after the race: 9.0 → 6.2 ms. All target
  creation after the load: 31.9 → 16.3 ms. The render-target and scaled-surface log lines now
  give their creation time.
- **Checks:** menu frames 2380-3180 byte-identical to earlier runs. The race frames follow an
  earlier run's camera path; where they differ (0.1-0.3% of pixels) it is the opponent's name and
  number plate, which vary run to run. `ITC_VK_VALIDATION=1` clean through the story into the race
  with five resolution switches, and with the growth test build; runtime tests.

## Textures as push descriptors (2026-12-15)
The Left list's largest CP leftover was the driver, and its largest part `cmd_bind_descriptor_sets`
(20% of the driver's samples; notes.md "Where the driver time comes from"). A draw bound set 0
(physical memory and four dynamic uniform buffers: float, bool/loop, fetch and system constants)
and set 1 (96 combined image samplers: 2D, 3D and cube for each of the 32 fetch slots).
- **What the binds cost** (a test build that skipped binds and drew wrong pictures; the CP does the
  same work; attract, CP ms per 1,000 race draws, two runs each): as before 0.722 / 0.732; set 1
  never changed (set 0 per draw) 0.671 / 0.659; set 0 never rebound 0.715 / 0.695; nothing rebound
  0.642 / 0.680. Changing texture sets was ~8% of the CP, the constant offsets ~3%. Skipping set 1
  only works with every binding written: with only the draw's written, a stale set leaves bindings
  another shader samples undefined and the GPU hangs.
- **One binding per fetch slot:** the WGSL keeps 3D textures at `TEX3D + slot` and cubes at
  `TEXCUBE + slot` (naga wants one variable per binding); the SPIR-V pass (`xenos/src/spv.rs`)
  moves every texture to binding `slot`, so set 1 has 32 bindings. A fetch constant has one
  dimension, so a draw sampling one slot with two takes the first one's view (logged once; not
  seen in the story or attract runs).
- **Push descriptors:** with VK_KHR_push_descriptor (maxPushDescriptors 32 here) set 1 is a push
  descriptor set. A draw pushes its textures when they differ from the last ones pushed in the
  command buffer (or the draw state was reset); set 0 is bound alone. No texture sets, pools or
  cache on that path. `ITC_PUSH_TEXTURES=0` binds sets as before (now of 32 bindings).
- **Results** (attract, warm caches, three interleaved runs each, CP ms per 1,000 race draws):
  sets of 96 bindings 0.727 on average (the four runs above, same day); sets of 32 bindings 0.697 /
  0.687 / 0.689; push descriptors 0.666 / 0.683 / 0.679. About 7% in all, close to the 8% of never
  changing set 1. Frames at the 240 limit 99.8-100% in both.
- **Checks:** story menu frames 2380-3160 byte-identical with push descriptors and with sets (race
  frames follow the timing, checked by eye); `ITC_VK_VALIDATION=1` clean through the story into the
  race with seven resolution switches (push) and with sets; xenos and runtime tests
  (`combined_image_samplers_in_spirv` now checks both textures land on their slot).
  `gpu::tests::wait_reg_mem_waits_for_memory` fails now and then when the tests run in parallel
  (1 run in 3 here; unrelated to this change).

## CP profile after push descriptors (2026-12-15)
`perf record -t` on the CP thread, attract mode at 2x 21:9 with warm caches: 6 s of cycles in the
first race, 6 s of call branches (`-j any_call,u`) in the second. The CP is ~1.5 ms a race frame
(0.676 ms per 1,000 draws), and the attract races hold 240 in 99.8-100% of race frames.

| part | share of the CP |
|---|---|
| NVIDIA driver (with its `feclearexcept` calls in libm) | 25% |
| draw setup (`draw_with` 18%, `try_draw` 5%) | 23% |
| PM4 decoding (`execute_buffer`, `set_registers`, type-3 packets, `write_register`) | 16% |
| texture lookups (`texture`, `texture_lookup`, the per-frame memo's map) | 7.5% |
| shader lookups when the shaders change (translations, modules, memo drops) | ~6% |
| memmove (mostly the ring's constant blocks) | 4% |
| write watch (`mark_written`, `protect`) | 3.5% |
| render target lookups | 2.6% |

- **The driver by our call** (newest call from `itc` into `libnvidia-glcore` in each branch
  stack): pipeline binds 14% of its samples, draws 14%, texture pushes 8%, constant binds 7%,
  resolves ~8%, not attributable 39%. That is ~4%, 4%, 2.5% and 2% of the CP.
- **`draw_with`** has no hot line: the largest is ~2% of the CP.
- **Atomics** (`PackBuild::take`'s swap 0.8%, `Arc` counts in the shader memo) are the
  write-combined wait from "Where the driver time comes from": a locked instruction waits for the
  CP's earlier writes to the ring, so removing one moves the wait to the next.
- Nothing left is a large single cost; trims of 1-3% each are within run-to-run noise (~3%).

## No `discard` without alpha test or kill: not worth it (2026-12-15)
Every pixel shader writing colour 0 ends with the alpha test (set per draw in the system
constants) and `if (killed) { discard; }`, so the driver may test depth late. An upper bound: a test
build left the alpha test and the `discard` out of every shader without kill instructions
(alpha-tested draws then draw wrong). Attract at 4x 21:9, where the GPU is the limit, no shader
cache, three interleaved runs each, GPU ms per race frame: first race 6.96 / 6.92 / 6.96 with it
against 6.76 / 6.58 / 6.82 without; second race 6.45 / 6.22 / 6.66 against 6.56 / 6.45 / 6.62. About
-3% and +1.5%, inside the run-to-run spread (the camera paths differ). Done properly it would need
a shader variant per alpha-test state (twice the pack's fragment parts, first-use stalls for the
new variants) for ~1% at most: not done.

## Resolves: one pixel per texel for the 1x copy (2026-12-15)
Looking at the offscreen passes for the Left item "lower resolution for offscreen passes at
3x/4x", the per-pass table (`ITC_GPU_PASSES`, now with resolves by source target and size) showed
resolves at 42% of the GPU at 4x 21:9 (2.77 of 6.6 ms a race frame, 26 resolves). Every resolve at
a scale dispatches twice: the 1x copy into the shadow (guest memory's image of the resolve) and the
scaled resolve into the scaled surface or texture. The 1x copy averaged every scaled pixel under a
texel: 5.25 x 4 pixels times 2 samples, 42 reads a texel for the 2x MSAA scene, and the four scene
resolves' 1x copies alone took 0.70 ms, more than their scaled resolves (0.47 ms).
- **The copy only feeds CPU reads and 1x fallbacks** (textures the scaled surfaces don't cover):
  with a scaled surface written by the same resolve, textures sample the scaled one. So the 1x
  copy now reads the pixel at each texel's centre (`ResolveParams::point`; MSAA samples are still
  averaged as the resolve asks), as a 1x render would give. Without a scaled surface (8/16 bpp, no
  write watch) it averages as before. `ITC_RESOLVE_AVERAGE=1` always averages.
- **Results**, attract at 4x 21:9, three interleaved runs each, GPU ms per race frame: first race
  6.82 / 6.61 / 7.02 averaged against 5.84 / 5.78 / 5.76; second race 6.47 / 6.54 / 6.71 against
  5.70 / 5.45 / 5.07. About 1 ms (15%) less; frames 6.7-7.3 → 5.3-6.1 ms. In the per-pass table the
  scene's 1x copies went 0.70 → 0.11 ms. At 2x (GPU not the limit) 2.76-2.80 against 2.63-2.96 ms,
  within noise.
- **Checks:** all 91 dumped story frames (2380-4180, menus and race) byte-identical to earlier runs:
  nothing seen there reads the 1x copies at 2x. `ITC_VK_VALIDATION=1` clean through the story into
  the race with seven resolution switches; runtime tests.
- **Offscreen passes at 4x** (same table, after this change): the square targets, 1024x1024
  shadow map depth (pass 0.13 ms, resolves ~0.3-0.6 ms) and colour (0.10 + ~0.2 ms) and 512x512
  (0.12 + ~0.16 ms), ~1.1 ms of ~5.9. Left on the Left list as a setting to decide on.

## Shadows and Reflections settings (2026-12-15)
The Left item "lower resolution for offscreen passes at 3x/4x", as two PC-style settings in the F1
panel (DISPLAY), each **Low / Medium / High** (default High): Low draws the effect's render targets
at 1x, Medium at most 2x, High at the resolution. The 21:9 widening stays on every target (Low at
4x 21:9 is 1.3125x1). Saved as `shadows` / `reflections` = `"low" | "medium" | "high"`;
`ITC_SHADOWS` / `ITC_REFLECTIONS` override. Applied live at a frame boundary: targets whose scale
no longer matches are dropped (one GPU wait, ~5-10 ms) and made again at their next use; the game
draws them every frame.
- **A scale per target**: `RenderTarget.scale` comes from `Renderer::target_scale(key)`. A pass
  draws at its first attachment's scale (a larger depth target is fine, its top left is used; a
  smaller one is logged once). Resolves take the source target's scale, and scaled surfaces keep
  the scale they were resolved at, so the textures made from them sample at that scale.
  `ITC_TARGET_RES=pitch:msaa:base:format=res,...` (hex but res) caps any target, for experiments.
- **Which targets** (by EDRAM placement, from `ITC_DUMP_RESOLVES` of an attract race frame and by
  dropping each group to 1x and diffing frames):
  - Shadows: the 1024x1024 shadow map, depth (pitch 0x410 at base 0 and 0x340) and colour
    (pitch 0x410 base 0, 8888), and the 512x512 pair drawn with it (pitch 0x230: colour at base 0,
    depth at 0xE0, a blur ping-pong). At 1x the differences are soft shadow edges under the car
    and in the distance, ~0.3-2% of pixels.
  - Reflections: the cars' 256x256 4X reflection map (pitch 0x118 base 0, 16-bit float). Its depth
    (0x118 at 0xE0) is also the minimap's, whose colour target (0x118 base 0, 8888) is the same
    placement in another format, so the depth keeps the frame's scale. Differences: the car body,
    ~0.1-2.6% of pixels.
  - Not touched: the scene, the 512x288 motion vectors (pitch 0x230 format 4), the bloom chain,
    the minimap.
- **GPU ms per race frame**, attract at 4x 21:9, MSAA Game, two interleaved runs each (first race;
  second race):

  | Shadows / Reflections | run 1 | run 2 |
  |---|---|---|
  | High / High | 5.91; 5.58 | 5.99; 5.35 |
  | Low / High | 4.98; 4.83 | 5.23; 5.20 |
  | High / Low | 5.90; 5.42 | 6.15; 5.95 |
  | Low / Low | 4.94; 4.93 | 5.13; 5.14 |
  | Medium / Medium | 5.20; 4.92 | 5.36; 5.11 |

  Shadows Low saves ~0.7 ms (12%), Medium ~0.5 ms; Reflections changes nothing measurable (a
  256x256 target). At 2x Medium is High; at 1x all three are the same.
- **Checks:** with no setting changed, the 1x story run's menu frames 2380-3180 are byte-identical
  to the reference (race frames differ run to run since 2026-12-14). `ITC_DETAIL_SWITCH=frame:SR,...`
  (S and R each l/m/h; a test hook that sets both at presented frames) switched five times in an
  attract race at 4x: the expected 5-6 targets dropped each time, no mixed-scale passes, and no
  validation errors from the switch (`ITC_VK_VALIDATION=1`). That run's only errors were the frame
  dump's host copy at 4x 21:9: see the Left list. Overlay and settings tests cover the new rows.

## Flipbook textures above 30: the blinking intro signs (2026-12-16)
- **The report:** in the story's first race intro (the EMPEROR shot), the red no-entry signs flashed
  far too fast at 240 and looked right at 30.
- **What it is:** the sign texture is a 16-frame flipbook (64x64, fmt 19, 0C990000 + 0xC000·i), one
  frame per 30 fps frame. It is driven by the track's flipbook table (scene+0x424, 33 entries on this
  track), and sub_82146AC0 steps each entry once per game frame: a tick +1, the next frame at its
  start, a reset past the length. All in frames, so at 240 every flipbook on the track ran 8x fast.
- **How it was found** (tools in docs/framerate.md):
  - `ITC_TEX_TRACE` showed the sign draw's texture moving on one step every frame at 30 and at 240.
  - `ITC_FETCH_TRACE` gave the D3D texture objects: an array of 0x34-byte objects. The only pointers
    to them were in the per-frame draw-record ring.
  - The ring watch (`ITC_FETCH_TRACE_RING`) caught the store in sub_82146BD0, which gets the texture
    from a virtual call after a lookup in scene+0x1B4 (sub_82146B80): the flipbook entry's current frame.
  - Matching every changing word against the known frame sequence (`ITC_PERIOD_SCAN` period 0) was
    a dead end: the game frame counter and world clock fit too, by coincidence.
- **The fix:** two `[[insn]]` sites:
  - the length load (rule `flipbook`, (x+1)·k−1);
  - the next start load (`mul`).
  The first try scaled only the length and crashed at race start at 240. Entries start unstarted
  (frame 255, tick 255), and the first step resets them only if 255 > length; a long entry (length
  ≥ 32 at k = 8) then stayed at frame 255, and the draw setup's lookup returned null. The `flipbook`
  rule makes that first tick 255·k as well.
- **Checks:** the sign's frames hold for exactly 8 game frames at 240 (186 of them in the run) and 2 at
  60. The 1-frame runs left (86 at both rates) are the intro's black cuts, which the limiter caps at
  30. No crash at 240 or 60; nothing is patched at 30. The flipbook rule has a unit test.

## One native graphics route (2026-12-16)
PM4, the Xenos register file and the EDRAM overlap code are gone: D3D's draws, clears, resolves, fences and
swaps go to the renderer as records (docs/plans/d3d-mirror.md "Draws without PM4"). Entries above that
mention `execute_buffer`, type-3 packets, `edram.rs`, `d3d/state.rs`, `ITC_D3D_MIRROR`,
`ITC_D3D_NATIVE_DRAW`, `ITC_SURFACE_SIZES`, `ITC_NO_EDRAM_*` or `ITC_TRACE_PREDICATION` describe the code
before this.
- **Comparing runs:** the first run of a newly built program presents its first frame at ~0.7 s, later ones
  at ~0.3 s. That shifts the menus by a frame, so compare second runs.
- **A picture that only shifted in time:** hold the loading thread in a throwaway build until the load takes
  as many frames as in the reference run. The race then matches byte for byte, or the change is real.

## Portable Linux build (2026-12-17)
The `nix-shell` build runs on NixOS only: its loader path is in `/nix/store` and it needs glibc 2.44.
`scripts/steamrt/build.sh` compiles in the SDK container of the Steam Linux Runtime 3.0 ("sniper", Debian 11,
glibc 2.31), pinned by digest. Runtime 4.0 would work too, but is Debian 13, so older distros would be out.
- **Result:** `build/steamrt/dist/itc` needs glibc 2.30 and nothing but the C library and libgcc. Same
  toolchain version and flags as the normal build; lld is the one Rust ships (the SDK has none).
- **SDL3 is compiled in** (cargo feature `bundled-sdl`, off by default). The SDK's own `libSDL3.so` is
  linked to 15 desktop libraries (X11, Wayland, libdecor, PulseAudio...), so shipping it would stop the game
  from starting wherever one is missing. Built from source, SDL opens those it finds.
  `SDL3_DYNAMIC_API=path` still swaps in another SDL3.
- **`Cargo.lock` is part of the shader version** (`crates/xenos/build.rs`), so adding the feature makes the saved
  translations in `user/cache` stale once; the game makes them again. `shaders.pack` stays valid.
- **Checked:** menu frames 2380-3180 (every 20th) byte-identical to the `nix-shell` build on the RTX 5080, both in
  Valve's runtime (`SteamLinuxRuntime_sniper/run`) and in a plain FHS environment (`steam-run`). In containers
  with software Vulkan it opens a window and draws the title on Ubuntu 22.04 and 24.04, Fedora 45, Arch and openSUSE
  Tumbleweed (X11), and on Ubuntu 24.04 with Wayland and PulseAudio. On Debian 11 only a start without a window.
- **Not checked:** AMD and Intel drivers, gamepads, and a start from the Steam client itself.
- `steam-run` has its own `/tmp`: keep files for it elsewhere.
