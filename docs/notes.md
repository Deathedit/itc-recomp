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
  needs the draw path (Xenos shaders → SPIR-V), the next milestone. `ITC_DUMP_FRAMES=dir[:every]` writes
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
  from SQ_INTERPOLATOR_CNTL) and no point-sprite coordinates in param_gen z/w; instruction-forced point
  filtering emulated by snapping to level-0 texel centres; getCompTexLOD from derivatives (0 in VS,
  cube); getWeights 0 for cube; getBCF 0; render-target format clamps (fixed16 ±32, 7e3) not applied;
  call stack 4 deep; texture sign modes 2/3 in the shader only with `FLAG_TEXTURE_SIGNS`.

- Round 3 (renderer stream owns xenos this round): `SystemConstants` gains `color_exp_scale` (2^RB_COLOR_INFO
  exp bias) and `color_clamp` per colour target, applied to oC i before export (7e3 [0, 31.875] with alpha
  0..1, 16-bit fixed ±32); its `Default` is "no transform", not zeros. `Options::ps_dropped_outputs` builds a
  PS variant that doesn't export colours without an attachment (alpha test still runs). vfetch constant
  select 3 (invalid) clamps to constant 95 (the fuzz test found an out-of-bounds `fk[48]`).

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
- Debug: `ITC_DUMP_RESOLVES=dir[:frame]` (default 1800) logs the frame's draws (targets with exp bias, MSAA,
  blend; textures with format, signs, exp adjust, swizzle; PS constants, bools and rectangle vertices of
  full-screen passes) and resolves, and writes each resolve's source as PFM (floats) + PPM; the CP's frame
  debug line counts predicated packets skipped; `ITC_TRACE_PREDICATION=frame`.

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

### XMA (`crates/xma`, `crates/runtime/src/apu/xma.rs`)
- `crates/xma` is a Rust port of FFmpeg's wmaprodec.c XMA paths (Xenia's fork), LGPL-2.1-or-later,
  see its NOTICE; kept as a separate crate. It matches stock FFmpeg 9's xma2 decoder to within
  1 LSB. All 19 XMA banks in DATA/AUDIO decode with 0 errors, and decoded length equals the XWB
  duration for every entry (tests in `crates/xma/tests/bgm.rs`). `cargo run -p xma --bin
  xma-wav` writes an entry as a WAV.
- The game drives the XMA hardware through its own HAL (no XMA* imports besides
  XMACreateContext/XMAReleaseContext): it writes one bit per context to the kick (0x650+),
  lock (0x690+) and clear (0x6A0+) registers and polls 0x606 (the context being decoded). The
  register page (0x7FEA1000) is kept PROT_NONE; each access faults, the SIGSEGV handler opens the
  page and sets the trap flag, the instruction runs once, and the SIGTRAP handler turns the
  written values into commands and closes the page again. Linux x86-64 only; elsewhere, or with
  `ITC_XMA_POLL=1`, a thread polls the page instead (slower, can miss back-to-back writes).
- A decoder thread runs each kicked context (input buffers 0/1, read offset, loops with subframe
  start/end/skip, the output ring of 256-byte blocks of big-endian s16), ported from MX vs ATV's
  xma.cpp. Every 10 s: `[xma] 10 s: contexts, kicks, locks, clears, register faults; frames
  (errors), buffers used, loops, ...`.
- Measured (`ITC_DUMP_AUDIO`, 90 s, `--autopress`): Ubisoft movie peak 0.91 rms 0.14 (0-8 s),
  title music and menu sounds from 15 s on, rms 0.02-0.04, peaks 0.25-0.52, no samples over 1.0,
  0 XMA errors, 0 audio underruns. Race (story race): rms 0.059.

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
- Not seen yet: an in-game save. Nothing saved while buying a car or during the first story race.
  After that race (a loss, ~360 s with the scripted autopress) the screen stays black at
  30 frames/s with 8 draws per frame and no file activity, so the quest hub, where it presumably
  saves, was not reached. With a hand-made package (`content/00000001/ITCSAVE/` holding junk),
  System > Load Game Data scans it (open + close, no file read) and says "Unable to find Import
  Tuner Challenge game data": something in the package metadata decides that before
  `TXR_DATA_1` is opened (display name, file name or the scan flags at +0x54; to trace through
  the virtual load call 820A0510).
- XamUserReadProfileSettings answers source 0 (default) for all 26 settings the game asks for;
  the game goes on with its own defaults (nothing stored per profile yet).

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
