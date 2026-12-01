//! Host-side shaders in WGSL, compiled to SPIR-V with naga at startup: the
//! resolve compute shader and the `ITC_TEST_SHADERS=1` stand-ins for
//! translated Xenos shaders.

use anyhow::{Result, anyhow};

/// Resolve: one invocation per destination texel; reads the render target,
/// applies the exponent bias and red/blue swap, packs the destination
/// format, tiles and endian-swaps, and writes guest physical memory (the
/// imported buffer). 8, 16, 32 and 64 bpp formats (`resolve_cs_log_bpp`);
/// the rest go through the CPU.
const RESOLVE_CS: &str = r#"
struct Params {
    src: vec2<i32>,
    dst: vec2<u32>,
    size: vec2<u32>,
    dest_word: u32,
    pitch: u32,
    tiled: u32,
    endian: u32,
    format: u32,
    swap: u32,
    scale: f32,
    log_bpp: u32,
    _pad: vec2<u32>,
}
@group(0) @binding(0) var<storage, read_write> mem: array<u32>;
@group(0) @binding(1) var src_image: texture_2d<f32>;
@group(0) @binding(2) var<uniform> p: Params;

fn swap_endian(v: u32, e: u32) -> u32 {
    switch e {
        case 1u: { return ((v & 0x00FF00FFu) << 8u) | ((v >> 8u) & 0x00FF00FFu); }
        case 2u: { return ((v & 0xFFu) << 24u) | ((v & 0xFF00u) << 8u) | ((v >> 8u) & 0xFF00u) | (v >> 24u); }
        case 3u: { return (v << 16u) | (v >> 16u); }
        default: { return v; }
    }
}

// XGAddress2DTiledOffset, in blocks.
fn tiled_offset(x: i32, y: i32, width: i32, log_bpb: u32) -> i32 {
    let aligned = (width + 31) & ~31;
    let macro_ = ((x >> 5u) + (y >> 5u) * (aligned >> 5u)) << (log_bpb + 7u);
    let micro = ((x & 7) + ((y & 0xE) << 2u)) << log_bpb;
    let offset = macro_ + ((micro & ~0xF) << 1u) + (micro & 0xF) + ((y & 1) << 4u);
    let bytes = ((offset & ~0x1FF) << 3u) + ((y & 16) << 7u) + ((offset & 0x1C0) << 2u)
        + (((((y & 8) >> 2u) + (x >> 3u)) & 3) << 6u) + (offset & 0x3F);
    return bytes >> log_bpb;
}

fn to_unorm(v: f32, bits: u32) -> u32 {
    let m = f32((1u << bits) - 1u);
    return u32(clamp(v, 0.0, 1.0) * m + 0.5);
}

// The 10-bit 7e3 float of k_2_10_10_10_FLOAT (as resolve.rs packs it).
fn to_7e3(v: f32) -> u32 {
    let f = select(clamp(v, 0.0, 31.875), 0.0, !(v > 0.0));
    if (f < 0.25) { return u32(f * 512.0 + 0.5); }
    let b = bitcast<u32>(f);
    let e = ((b >> 23u) & 0xFFu) - 124u;
    return min((e << 7u) + (((b & 0x7FFFFFu) + 0x8000u) >> 16u), 0x3FFu);
}

// The destination texel (its low 32 bits).
fn pack_lo(c: vec4<f32>) -> u32 {
    switch p.format {
        case 2u: { return to_unorm(c.x, 8u); }
        case 10u: { return to_unorm(c.x, 8u) | (to_unorm(c.y, 8u) << 8u); }
        case 4u: { return to_unorm(c.x, 5u) | (to_unorm(c.y, 6u) << 5u) | (to_unorm(c.z, 5u) << 11u); }
        case 3u: { return to_unorm(c.x, 5u) | (to_unorm(c.y, 5u) << 5u) | (to_unorm(c.z, 5u) << 10u) | (to_unorm(c.w, 1u) << 15u); }
        case 15u: { return to_unorm(c.x, 4u) | (to_unorm(c.y, 4u) << 4u) | (to_unorm(c.z, 4u) << 8u) | (to_unorm(c.w, 4u) << 12u); }
        case 24u: { return to_unorm(c.x, 16u); }
        case 30u: { return pack2x16float(vec2<f32>(c.x, 0.0)) & 0xFFFFu; }
        case 7u, 54u: { return to_unorm(c.x, 10u) | (to_unorm(c.y, 10u) << 10u) | (to_unorm(c.z, 10u) << 20u) | (to_unorm(c.w, 2u) << 30u); }
        case 63u: { return to_7e3(c.x) | (to_7e3(c.y) << 10u) | (to_7e3(c.z) << 20u) | (to_unorm(c.w, 2u) << 30u); }
        case 16u, 55u: { return to_unorm(c.x, 11u) | (to_unorm(c.y, 11u) << 11u) | (to_unorm(c.z, 10u) << 22u); }
        case 17u, 56u: { return to_unorm(c.x, 10u) | (to_unorm(c.y, 11u) << 10u) | (to_unorm(c.z, 11u) << 21u); }
        case 25u, 26u: { return pack2x16unorm(c.xy); }
        case 31u, 32u: { return pack2x16float(c.xy); }
        case 36u, 37u: { return bitcast<u32>(c.x); }
        default: { return to_unorm(c.x, 8u) | (to_unorm(c.y, 8u) << 8u) | (to_unorm(c.z, 8u) << 16u) | (to_unorm(c.w, 8u) << 24u); }
    }
}

// The high 32 bits of a 64 bpp texel.
fn pack_hi(c: vec4<f32>) -> u32 {
    switch p.format {
        case 26u: { return pack2x16unorm(c.zw); }
        case 32u: { return pack2x16float(c.zw); }
        case 37u: { return bitcast<u32>(c.y); }
        default: { return 0u; }
    }
}

fn texel(at: vec2<i32>) -> vec4<f32> {
    var c = textureLoad(src_image, at, 0) * p.scale;
    if (p.swap != 0u) { c = c.zyxw; }
    return c;
}

fn element(x: u32, y: u32) -> u32 {
    if (p.tiled != 0u) { return u32(tiled_offset(i32(x), i32(y), i32(p.pitch), p.log_bpp)); }
    return y * p.pitch + x;
}

@compute @workgroup_size(8, 8, 1)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.y >= p.size.y) { return; }
    let y = p.dst.y + id.y;
    if (p.log_bpp >= 2u) {
        // One texel (one or two words) per invocation.
        if (id.x >= p.size.x) { return; }
        let c = texel(p.src + vec2<i32>(id.xy));
        let word = p.dest_word + (element(p.dst.x + id.x, y) << (p.log_bpp - 2u));
        mem[word] = swap_endian(pack_lo(c), p.endian);
        if (p.log_bpp == 3u) {
            mem[word + 1u] = swap_endian(pack_hi(c), p.endian);
        }
        return;
    }
    // 8/16 bpp: one invocation per word (an aligned group of 4 or 2 texels in
    // a row, which share a word tiled or linear with an aligned pitch);
    // texels outside the rectangle keep their bits.
    let per_word = 4u >> p.log_bpp;
    let x0 = (p.dst.x & ~(per_word - 1u)) + id.x * per_word;
    let x_end = p.dst.x + p.size.x;
    if (x0 >= x_end) { return; }
    let word = p.dest_word + ((element(x0, y) << p.log_bpp) >> 2u);
    var w = swap_endian(mem[word], p.endian);
    let bits = 8u << p.log_bpp;
    let mask = (1u << bits) - 1u;
    for (var k = 0u; k < per_word; k = k + 1u) {
        let x = x0 + k;
        if (x < p.dst.x || x >= x_end) { continue; }
        let c = texel(p.src + vec2<i32>(i32(x - p.dst.x), i32(id.y)));
        let shift = ((element(x, y) << p.log_bpp) & 3u) * 8u;
        w = (w & ~(mask << shift)) | ((pack_lo(c) & mask) << shift);
    }
    mem[word] = swap_endian(w, p.endian);
}
"#;

/// Depth resolve: the EDRAM depth/stencil word (24-bit depth, unorm or 20e4
/// float as the target's format says, over the 8-bit stencil), tiled and
/// endian-swapped like a 32 bpp colour resolve. `format` is the depth
/// format (0 D24S8, 1 D24FS8).
const RESOLVE_DEPTH_CS: &str = r#"
struct Params {
    src: vec2<i32>,
    dst: vec2<u32>,
    size: vec2<u32>,
    dest_word: u32,
    pitch: u32,
    tiled: u32,
    endian: u32,
    format: u32,
    swap: u32,
    scale: f32,
    log_bpp: u32,
    _pad: vec2<u32>,
}
@group(0) @binding(0) var<storage, read_write> mem: array<u32>;
@group(0) @binding(1) var depth_image: texture_depth_2d;
@group(0) @binding(2) var<uniform> p: Params;
@group(0) @binding(3) var stencil_image: texture_2d<u32>;

fn swap_endian(v: u32, e: u32) -> u32 {
    switch e {
        case 1u: { return ((v & 0x00FF00FFu) << 8u) | ((v >> 8u) & 0x00FF00FFu); }
        case 2u: { return ((v & 0xFFu) << 24u) | ((v & 0xFF00u) << 8u) | ((v >> 8u) & 0xFF00u) | (v >> 24u); }
        case 3u: { return (v << 16u) | (v >> 16u); }
        default: { return v; }
    }
}

fn tiled_offset(x: i32, y: i32, width: i32, log_bpb: u32) -> i32 {
    let aligned = (width + 31) & ~31;
    let macro_ = ((x >> 5u) + (y >> 5u) * (aligned >> 5u)) << (log_bpb + 7u);
    let micro = ((x & 7) + ((y & 0xE) << 2u)) << log_bpb;
    let offset = macro_ + ((micro & ~0xF) << 1u) + (micro & 0xF) + ((y & 1) << 4u);
    let bytes = ((offset & ~0x1FF) << 3u) + ((y & 16) << 7u) + ((offset & 0x1C0) << 2u)
        + (((((y & 8) >> 2u) + (x >> 3u)) & 3) << 6u) + (offset & 0x3F);
    return bytes >> log_bpb;
}

fn to_float24(f: f32) -> u32 {
    let c = clamp(f, 0.0, 1.9999999);
    if (c < 6.1035156e-5) { return u32(c / 6.1035156e-5 * 1048576.0); }
    let bits = bitcast<u32>(c);
    let e = ((bits >> 23u) & 0xFFu) - 112u;
    return (e << 20u) | ((bits >> 3u) & 0xFFFFFu);
}

@compute @workgroup_size(8, 8, 1)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= p.size.x || id.y >= p.size.y) { return; }
    let at = p.src + vec2<i32>(id.xy);
    let d = textureLoad(depth_image, at, 0);
    let s = textureLoad(stencil_image, at, 0).x & 0xFFu;
    var v: u32;
    if (p.format != 0u) { v = to_float24(d); } else { v = u32(clamp(d, 0.0, 1.0) * 16777215.0 + 0.5); }
    let word_value = (v << 8u) | s;
    let x = i32(p.dst.x + id.x);
    let y = i32(p.dst.y + id.y);
    var block: u32;
    if (p.tiled != 0u) {
        block = u32(tiled_offset(x, y, i32(p.pitch), 2u));
    } else {
        block = u32(y) * p.pitch + u32(x);
    }
    mem[p.dest_word + block] = swap_endian(word_value, p.endian);
}
"#;

pub fn resolve_depth_cs() -> Result<Vec<u32>> {
    compile(RESOLVE_DEPTH_CS)
}

/// Texture untile: one invocation per block of a level slice; reads the
/// device-local copy of guest memory (where resolves leave their output),
/// swaps and untiles, and writes tight rows for vkCmdCopyBufferToImage.
/// Same-format textures with 4, 8 or 16 bytes per block, and 24-bit depth
/// to float (`convert` 1 unorm, 2 20e4).
const UNTILE_CS: &str = r#"
struct Params {
    src_word: u32,
    pitch: u32,
    width: u32,
    height: u32,
    off_x: u32,
    off_y: u32,
    tiled: u32,
    endian: u32,
    log_bpb: u32,
    dst_word: u32,
    row_blocks: u32,
    convert: u32,
}
@group(0) @binding(0) var<storage, read> src: array<u32>;
@group(0) @binding(1) var<storage, read_write> dst: array<u32>;
@group(0) @binding(2) var<uniform> p: Params;

fn swap_endian(v: u32, e: u32) -> u32 {
    switch e {
        case 1u: { return ((v & 0x00FF00FFu) << 8u) | ((v >> 8u) & 0x00FF00FFu); }
        case 2u: { return ((v & 0xFFu) << 24u) | ((v & 0xFF00u) << 8u) | ((v >> 8u) & 0xFF00u) | (v >> 24u); }
        case 3u: { return (v << 16u) | (v >> 16u); }
        default: { return v; }
    }
}

fn tiled_offset(x: i32, y: i32, width: i32, log_bpb: u32) -> i32 {
    let aligned = (width + 31) & ~31;
    let macro_ = ((x >> 5u) + (y >> 5u) * (aligned >> 5u)) << (log_bpb + 7u);
    let micro = ((x & 7) + ((y & 0xE) << 2u)) << log_bpb;
    let offset = macro_ + ((micro & ~0xF) << 1u) + (micro & 0xF) + ((y & 1) << 4u);
    let bytes = ((offset & ~0x1FF) << 3u) + ((y & 16) << 7u) + ((offset & 0x1C0) << 2u)
        + (((((y & 8) >> 2u) + (x >> 3u)) & 3) << 6u) + (offset & 0x3F);
    return bytes >> log_bpb;
}

@compute @workgroup_size(8, 8, 1)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= p.width || id.y >= p.height) { return; }
    let gx = id.x + p.off_x;
    let gy = id.y + p.off_y;
    var block: u32;
    if (p.tiled != 0u) {
        block = u32(tiled_offset(i32(gx), i32(gy), i32(p.pitch), p.log_bpb));
    } else {
        block = gy * p.pitch + gx;
    }
    let words = 1u << (p.log_bpb - 2u);
    let s = p.src_word + block * words;
    let d = p.dst_word + (id.y * p.row_blocks + id.x) * words;
    if (p.convert != 0u) {
        // 24-bit depth over stencil to a float.
        let v = swap_endian(src[s], p.endian) >> 8u;
        var f: f32;
        if (p.convert == 1u) {
            f = f32(v) / 16777215.0;
        } else {
            let e = (v >> 20u) & 0xFu;
            let m = v & 0xFFFFFu;
            if (e == 0u) { f = f32(m) / 1048576.0 * 6.1035156e-5; } else { f = bitcast<f32>(((e + 112u) << 23u) | (m << 3u)); }
        }
        dst[d] = bitcast<u32>(f);
        return;
    }
    for (var k = 0u; k < words; k++) {
        dst[d + k] = swap_endian(src[s + k], p.endian);
    }
}
"#;

pub fn untile_cs() -> Result<Vec<u32>> {
    compile(UNTILE_CS)
}

/// Destination formats the resolve compute shader packs, with log2 bytes.
pub fn resolve_cs_log_bpp(format: u32) -> Option<u32> {
    match format {
        2 => Some(0),
        3 | 4 | 10 | 15 | 24 | 30 => Some(1),
        6 | 14 | 50 | 62 | 7 | 54 | 63 | 16 | 55 | 17 | 56 | 25 | 31 | 36 => Some(2),
        26 | 32 | 37 => Some(3),
        _ => None,
    }
}

pub fn resolve_cs() -> Result<Vec<u32>> {
    compile(RESOLVE_CS)
}

/// WGSL → SPIR-V (no coordinate-space adjustment: the renderer's
/// `ndc_scale/ndc_offset` already produce Vulkan clip space).
pub fn compile(src: &str) -> Result<Vec<u32>> {
    let module = naga::front::wgsl::parse_str(src).map_err(|e| anyhow!("WGSL: {}", e.emit_to_string(src)))?;
    let info = naga::valid::Validator::new(naga::valid::ValidationFlags::all(), naga::valid::Capabilities::all())
        .validate(&module)
        .map_err(|e| anyhow!("WGSL validation: {}", e.emit_to_string(src)))?;
    let mut opts = naga::back::spv::Options {
        lang_version: (1, 3),
        flags: naga::back::spv::WriterFlags::empty(),
        ..Default::default()
    };
    // naga rejects a texture and a sampler sharing a binding, which is how a
    // combined image sampler descriptor is reached from separate variables:
    // samplers are declared at TEX_SET binding SAMPLER_BINDING_OFFSET + b and
    // remapped to b here.
    for (_, g) in module.global_variables.iter() {
        if let Some(rb) = g.binding
            && rb.group == xenos::binding::TEX_SET
            && rb.binding >= SAMPLER_BINDING_OFFSET
        {
            opts.binding_map.insert(
                rb,
                naga::back::spv::BindingInfo { descriptor_set: rb.group, binding: rb.binding - SAMPLER_BINDING_OFFSET, binding_array_size: None },
            );
        }
    }
    naga::back::spv::write_vec(&module, &info, &opts, None).map_err(|e| anyhow!("SPIR-V: {e}"))
}

/// WGSL binding of the sampler half of combined image sampler b.
pub const SAMPLER_BINDING_OFFSET: u32 = 128;

const COMMON: &str = r#"
struct System {
    ndc_scale: vec4<f32>,
    ndc_offset: vec4<f32>,
    flags: u32,
    alpha_func: u32,
    alpha_ref: f32,
    point_size: f32,
    target_size: vec2<f32>,
    // Test shaders only: x = vertex stride in dwords, y = 1 to output PS c0.
    test: vec2<f32>,
}
@group(0) @binding(0) var<storage, read> mem: array<u32>;
@group(0) @binding(1) var<uniform> consts: array<vec4<f32>, 512>;
@group(0) @binding(3) var<uniform> fetch: array<vec4<u32>, 48>;
@group(0) @binding(4) var<uniform> sys: System;
"#;

/// Reads float positions (2 or 3 floats) and, with a stride of 7 dwords or
/// more, a float4 colour after them, from vertex fetch constant 0.
const TEST_VS: &str = r#"
fn swap(v: u32, e: u32) -> u32 {
    switch e {
        case 1u: { return ((v & 0x00FF00FFu) << 8u) | ((v >> 8u) & 0x00FF00FFu); }
        case 2u: { return ((v & 0xFFu) << 24u) | ((v & 0xFF00u) << 8u) | ((v >> 8u) & 0xFF00u) | (v >> 24u); }
        case 3u: { return (v << 16u) | (v >> 16u); }
        default: { return v; }
    }
}
fn ld(a: u32, e: u32) -> f32 { return bitcast<f32>(swap(mem[a], e)); }

struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) o0: vec4<f32>, @location(1) o1: vec4<f32>, @location(2) o2: vec4<f32>, @location(3) o3: vec4<f32>,
    @location(4) o4: vec4<f32>, @location(5) o5: vec4<f32>, @location(6) o6: vec4<f32>, @location(7) o7: vec4<f32>,
    @location(8) o8: vec4<f32>, @location(9) o9: vec4<f32>, @location(10) o10: vec4<f32>, @location(11) o11: vec4<f32>,
    @location(12) o12: vec4<f32>, @location(13) o13: vec4<f32>, @location(14) o14: vec4<f32>, @location(15) o15: vec4<f32>,
}

@vertex
fn main(@builtin(vertex_index) vi: u32) -> VOut {
    let d0 = fetch[0].x;
    let e = fetch[0].y & 3u;
    let stride = max(u32(sys.test.x), 2u);
    let a = (d0 >> 2u) + vi * stride;
    var p = vec4<f32>(ld(a, e), ld(a + 1u, e), 0.0, 1.0);
    if (stride >= 3u) { p.z = ld(a + 2u, e); }
    var c = vec4<f32>(1.0, 0.0, 1.0, 1.0);
    if (stride >= 7u) { c = vec4<f32>(ld(a + 3u, e), ld(a + 4u, e), ld(a + 5u, e), ld(a + 6u, e)); }
    var o: VOut;
    o.pos = vec4<f32>(p.xyz * sys.ndc_scale.xyz + sys.ndc_offset.xyz * p.w, p.w);
    o.o0 = c;
    return o;
}
"#;

const TEST_PS: &str = r#"
struct FIn { @location(0) c: vec4<f32> }
@fragment
fn main(i: FIn) -> @location(0) vec4<f32> {
    if (sys.test.y > 0.5) { return consts[256]; }
    return i.c;
}
"#;

/// Textured test draws: a quad over (0..1)^2 from the vertex index alone
/// (6-vertex list or 4-vertex strip, `sys.test.x` = 1 for the strip), mapped
/// to the screen by ndc_scale/offset; uv in location 0.
const TEXTURED_VS: &str = r#"
struct VOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) o0: vec4<f32>, @location(1) o1: vec4<f32>, @location(2) o2: vec4<f32>, @location(3) o3: vec4<f32>,
    @location(4) o4: vec4<f32>, @location(5) o5: vec4<f32>, @location(6) o6: vec4<f32>, @location(7) o7: vec4<f32>,
    @location(8) o8: vec4<f32>, @location(9) o9: vec4<f32>, @location(10) o10: vec4<f32>, @location(11) o11: vec4<f32>,
    @location(12) o12: vec4<f32>, @location(13) o13: vec4<f32>, @location(14) o14: vec4<f32>, @location(15) o15: vec4<f32>,
}
@vertex
fn main(@builtin(vertex_index) vi: u32) -> VOut {
    var list = array<vec2<f32>, 6>(vec2(0.0, 0.0), vec2(1.0, 0.0), vec2(0.0, 1.0), vec2(1.0, 0.0), vec2(1.0, 1.0), vec2(0.0, 1.0));
    var strip = array<vec2<f32>, 4>(vec2(0.0, 0.0), vec2(1.0, 0.0), vec2(0.0, 1.0), vec2(1.0, 1.0));
    var p = list[vi % 6u];
    if (sys.test.x > 0.5) { p = strip[vi % 4u]; }
    var o: VOut;
    o.pos = vec4<f32>(p * sys.ndc_scale.xy + sys.ndc_offset.xy, 0.0, 1.0);
    o.o0 = vec4<f32>(p, 0.0, 1.0);
    return o;
}
"#;

/// Samples texture slot 0 (a combined image sampler at set 1 binding 0,
/// reached through a texture and a sampler sharing the binding).
/// `sys.test.y` = 1: single-channel texture, shown grey.
const TEXTURED_PS: &str = r#"
@group(1) @binding(0) var t0: texture_2d<f32>;
@group(1) @binding(128) var s0: sampler;
struct FIn { @location(0) uv: vec4<f32> }
@fragment
fn main(i: FIn) -> @location(0) vec4<f32> {
    let c = textureSample(t0, s0, i.uv.xy);
    if (sys.test.y > 0.5) { return vec4<f32>(c.rrr, 1.0); }
    return vec4<f32>(c.rgb, 1.0);
}
"#;

pub fn test_vs() -> Result<Vec<u32>> {
    compile(&format!("{COMMON}{TEST_VS}"))
}

pub fn test_ps() -> Result<Vec<u32>> {
    compile(&format!("{COMMON}{TEST_PS}"))
}

pub fn textured_vs() -> Result<Vec<u32>> {
    compile(&format!("{COMMON}{TEXTURED_VS}"))
}

pub fn textured_ps() -> Result<Vec<u32>> {
    compile(&format!("{COMMON}{TEXTURED_PS}"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_shaders_compile() {
        for s in [super::resolve_cs(), super::resolve_depth_cs(), super::untile_cs(), super::test_vs(), super::test_ps(), super::textured_vs(), super::textured_ps()] {
            assert_eq!(s.unwrap()[0], 0x0723_0203);
        }
    }
}
