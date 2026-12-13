# Draw path: contract between the shader translator and the renderer

Goal: the game's draws rendered on the host GPU so menus and movies show. Reference for shader
semantics: hedge-dev/XenosRecomp (`~/Desktop/mxvsatvalive/tools/XenosRecomp`, MIT): `shader_code.h`
(microcode bitfields), `shader_recompiler.cpp` (fetch/ALU/control flow semantics), `shader_common.h`.
We port the logic to Rust; we don't link or run it.

## Streams
- **Shaders** (`crates/xenos`): `xenos::translate(ucode, stage, opts) -> Translated { spirv, info, wgsl }`.
  Raw microcode (from IM_LOAD), not D3D containers. Emits WGSL (`diagnostic(off, derivative_uniformity);`)
  and compiles it with naga (wgsl-in → validate → spv-out). Test corpus: the 78 D3DX shader containers in
  `game/DATA/SHADERS/*.xpu|*.xvu` (container format: XenosRecomp `shader.h`; parse only to extract
  microcode) plus microcode dumped by the runtime (`ITC_DUMP_SHADERS=dir`).
- **Renderer** (`crates/runtime/src/gpu/`): register state, shader capture + translation cache, draws,
  EDRAM render targets as Vulkan images, resolves, clears, textures, present.

## Binding layout (both stages; see `crates/xenos/src/lib.rs` `binding`)
| set.binding | what |
|---|---|
| 0.0 | storage buffer `array<u32>`: guest physical memory (512 MiB), raw bytes (GPU-endian) |
| 0.1 | uniform `array<vec4<f32>,512>` float constants: VS 0..255, PS 256..511 |
| 0.2 | uniform bool (8 u32) + loop (32 u32) constants |
| 0.3 | uniform `array<vec4<u32>,48>`: 192 fetch-constant dwords (0x4800..) |
| 0.4 | uniform `SystemConstants` (ndc scale/offset, alpha test, point size, target size) |
| 1.s | combined image sampler for texture fetch slot s (1D/2D); 1.(32+s) 3D; 1.(64+s) cube |

- **Vertex fetch is done in the shader**: vfetch reads the fetch constant (address in dword0 bits 2..31 <<2,
  endian dword1 bits 0..1, size) from 0.3, loads words from 0.0, swaps per endian, decodes the
  instruction's format (k_32_32_32_32_FLOAT, k_32_32_32_FLOAT, k_32_32_FLOAT, k_32_FLOAT, k_8_8_8_8,
  k_2_10_10_10, k_10_11_11, k_11_11_10, k_16_16, k_16_16_16_16, k_16_16_FLOAT, k_16_16_16_16_FLOAT,
  k_32, k_32_32, ...) with signed/normalized/exp_adjust. So pipelines don't depend on vertex layout;
  the renderer binds no vertex buffers and draws with `vertex_index` = the guest index value
  (index buffer converted/uploaded by the renderer, or auto-index).
- **Textures** are real Vulkan images from the renderer's texture cache (untile/convert on the CPU),
  so the GPU filters. tfetch → `textureSample*` on binding (TEX_SET, slot / 32+slot / 64+slot).
- **Interfaces:** VS exports interpolator registers o0..o15 as `@location(i)` (all 16, zero-filled if
  unwritten), position via `@builtin(position)` using the SystemConstants formula, point size via
  the system constant. PS reads interpolators r0..r(n-1) from `@location(i)`; outputs oC0..oC3 at
  `@location(0..3)`, oDepth as frag_depth; alpha test + kill → discard.
- **Physical memory on the GPU**: preferred = import the guest physical mapping
  (0xA0000000 window, 512 MiB, memfd MAP_SHARED) with VK_EXT_external_memory_host as one buffer (zero
  copy, GPU writes from resolves visible to the CPU). Fallback = a device-local mirror the renderer
  updates for the ranges a draw reads (vertex fetch constants listed in `ShaderInfo`, index buffer).

## Additions from the shader stream (2026-12-01)
- `ShaderInfo::notes` (per-shader approximations), `translate_wgsl()` (WGSL without compiling).
- `SystemConstants.flags |= FLAG_TEXTURE_SIGNS (2)`: the shader applies fetch-constant sign modes 2/3
  itself after the constant's swizzle; the renderer must then apply the swizzle in the image view. Opt-in.
- WGSL samplers are emitted in set 2 and merged into set 1 combined image samplers by a SPIR-V
  post-pass; VS location 16 becomes PointSize. The SPIR-V delivered matches the table above.
- Container microcode has unpatched vfetch fields (format 0); real formats come from IM_LOAD captures.

## Additions from the renderer stream (2026-12-01)
- `SystemConstants._pad` is free for host shaders (the renderer's test path stores vertex stride/mode there);
  translated shaders never read it.
- Host-written WGSL (resolve compute, test shaders) puts samplers at binding 128+s and remaps them with
  naga's `spv::Options::binding_map`; translated shaders use xenos's post-pass instead.
- `interpolator_count` = SQ_PROGRAM_CNTL vs_export_count + 1 (xenos writes all 16 anyway).
- Fetch-constant swizzle is applied through the image view component mapping; `FLAG_TEXTURE_SIGNS` unused so far.
- `xenos::Options` must stay `Hash + Eq` (translation cache key).
- (2026-12-13) `xenos::VERSION`: a build-time hash of the crate's sources and `Cargo.lock`; the
  runtime's on-disk translation cache (`user/cache/shaders.bin`) is keyed by it. Translation must
  be deterministic (same microcode and options, same SPIR-V): the cache and frame comparisons rely
  on it, so no hash-order iteration in anything that hands out ids or emits code.

## Additions from the renderer stream, round 3 (2026-12-01)
- `SystemConstants` grows (std140, 144 bytes): after `_pad`, `color_exp_scale: [f32; 4]` (oC i ×
  2^RB_COLOR_INFO exp bias) and `color_clamp: [[f32; 4]; 4]` (per target: rgb min, rgb max, alpha min,
  alpha max of the EDRAM format; ±f32::MAX = none). `SystemConstants::default()` is "no transform"
  (scale 1, no clamp), no longer all zeros.
- `Options::ps_dropped_outputs: u8`: oC i with bit i set is not exported (no attachment bound); the
  alpha test on oC0 still runs; `ShaderInfo::color_targets` still reports what the shader writes.
- The renderer now sets `FLAG_TEXTURE_SIGNS` when a bound texture uses sign mode 2 or 3.
- vfetch constant numbers clamp to 95 (select 3 is invalid).

## Additions from the renderer stream, round 4 (2026-12-02)
- `SystemConstants` grows to 160 bytes: after `color_clamp`, `point_size_xy: [f32; 2]` (sprite width and
  height in pixels, PA_SU_POINT_SIZE) and `point_minmax: [f32; 2]` (diameter clamp for the VS oPts.x,
  PA_SU_POINT_MINMAX). The default is 1x1 pixels, no clamp.
- `Options::vs_point_sprite`: VS variant for point lists drawn as triangle lists over vertex indices
  `guest index << 2 | corner`: r0.x = the guest index, the position moves to the corner of the sprite
  square, and the corner (0/1 per axis, top-left 0) is a `vec2` output at `POINT_COORD_LOCATION` (17).
- `Options::ps_point_coord`: the PS reads location 17 into param_gen z/w (only with a sprite VS; z/w are
  0 otherwise, as before).

## Additions from the renderer stream: resolution scale (2026-12-12)
- `SystemConstants` grows to 192 bytes: after `point_minmax`, `res_scale: [f32; 2]` (the renderer's
  scale per axis, x also times the 21:9 widening; 1.0 by default), `scaled_textures: u32` (bit i:
  texture fetch slot i is bound at `res_scale` times its size), `ui_centre: f32` and
  `ui_squeeze: [f32; 4]` (2D UI narrowed to 16:9 in 21:9 frames, with `FLAG_UI_EDGES` = 4 and
  `FLAG_UI_FILL` = 8; see `crates/xenos/src/lib.rs`).
- The translator divides `textureDimensions` by `tex_scale(slot)` (`res_scale` for scaled slots, else
  1) where it means game texels: unnormalised coordinates, texel offsets and getWeights (`tdl`). The
  point-filter snap and getCompTexLOD keep the image's size. vPos (param_gen x/y) is divided by
  `res_scale`. At 1x every division is by 1.0, so the output is unchanged.
