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
    // Multisampled sources: the host samples to average (bit i = sample i).
    samples: u32,
    // Source pixels per destination texel: rows (the resolution scale; 0
    // or 1: one) and columns (also times the 21:9 widening; may be fractional).
    res: u32,
    res_x: f32,
    // Writing a texture image too (`resolve_image_cs`): 24-bit depth to
    // float as the store shader converts it (1 unorm, 2 20e4), or 0.
    convert: u32,
    // A scaled target's 1x copy when a scaled surface gets the resolve too:
    // the pixel at each 1x texel's centre, not the block's average.
    point: u32,
    pad: u32,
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

fn load1(at: vec2<i32>) -> vec4<f32> {
    return textureLoad(src_image, at, 0);
}

// The block of a scaled target under 1x texel `at`, averaged: res rows,
// columns [floor(x * res_x), floor((x + 1) * res_x)) (at least one).
fn load_src(at: vec2<i32>) -> vec4<f32> {
    let r = i32(max(p.res, 1u));
    let rx = max(p.res_x, 1.0);
    if (r == 1 && rx == 1.0) { return load1(at); }
    if (p.point != 0u) { return load1(vec2<i32>(i32((f32(at.x) + 0.5) * rx), at.y * r + r / 2)); }
    let x0 = i32(f32(at.x) * rx);
    let x1 = max(i32(f32(at.x + 1) * rx), x0 + 1);
    var sum = vec4<f32>(0.0);
    for (var dy = 0; dy < r; dy++) {
        for (var x = x0; x < x1; x++) {
            sum += load1(vec2<i32>(x, at.y * r + dy));
        }
    }
    return sum / f32(r * (x1 - x0));
}

fn texel(at: vec2<i32>) -> vec4<f32> {
    var c = load_src(at) * p.scale;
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
    // Multisampled sources: the host samples to average (bit i = sample i).
    samples: u32,
    // Source pixels per destination texel: rows (the resolution scale; 0
    // or 1: one) and columns (also times the 21:9 widening; may be fractional).
    res: u32,
    res_x: f32,
    // Writing a texture image too (`resolve_image_cs`): 24-bit depth to
    // float as the store shader converts it (1 unorm, 2 20e4), or 0.
    convert: u32,
    // A scaled target's 1x copy when a scaled surface gets the resolve too:
    // the pixel at each 1x texel's centre, not the block's average.
    point: u32,
    pad: u32,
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
UNORM24
@compute @workgroup_size(8, 8, 1)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= p.size.x || id.y >= p.size.y) { return; }
    // A scaled target: the block's first pixel (depth isn't averaged).
    let a1 = p.src + vec2<i32>(id.xy);
    let at = vec2<i32>(i32(f32(a1.x) * max(p.res_x, 1.0)), a1.y * i32(max(p.res, 1u)));
    let d = textureLoad(depth_image, at, 0);
    let s = textureLoad(stencil_image, at, 0).x & 0xFFu;

    var v: u32;
    if (p.format != 0u) { v = to_float24(d); } else { v = to_unorm24(d); }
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

/// 24-bit unorm depth: round(d x (2^24 - 1)) computed exactly (d x 2^24 is
/// exact; `d * 16777215.0 + 0.5` is off by one for a quarter of the values),
/// and its inverse (the nearest float to v / (2^24 - 1), which a D24 target
/// stores back as v). Checked for every value by the tests.
const UNORM24: &str = r#"
fn to_unorm24(d: f32) -> u32 {
    let c = clamp(d, 0.0, 1.0);
    let s = c * 16777216.0;
    let i = floor(s);
    let t = (s - i) - c;
    var v = u32(i);
    if (t >= 0.5) { v = v + 1u; } else if (t < -0.5) { v = v - 1u; }
    return min(v, 0xFFFFFFu);
}
fn from_unorm24(v: u32) -> f32 {
    let a = f32(v) * 5.9604644775390625e-8;
    return a + a * 5.9604644775390625e-8;
}
"#;

pub fn resolve_depth_cs() -> Result<Vec<u32>> {
    compile(&RESOLVE_DEPTH_CS.replace("UNORM24", UNORM24))
}

/// The colour resolve reading a multisampled render target: the average of
/// the samples in `p.samples` (Xenos copy_sample_select: one sample, a pair
/// or all four).
pub fn resolve_ms_cs() -> Result<Vec<u32>> {
    compile(&resolve_ms_src())
}

fn resolve_ms_src() -> String {
    let src = RESOLVE_CS.replace("var src_image: texture_2d<f32>;", "var src_image: texture_multisampled_2d<f32>;").replace(
        "    return textureLoad(src_image, at, 0);\n",
        r#"    var sum = vec4<f32>(0.0);
    var n = 0u;
    for (var i = 0u; i < 4u; i++) {
        if ((p.samples & (1u << i)) != 0u) {
            sum += textureLoad(src_image, at, i32(i));
            n++;
        }
    }
    return sum / f32(max(n, 1u));
"#,
    );
    debug_assert!(src.contains("texture_multisampled_2d") && src.contains("sum / f32"));
    src
}

/// The depth resolve reading a multisampled depth target: one sample (the
/// lowest in `p.samples`; depth isn't averaged).
pub fn resolve_depth_ms_cs() -> Result<Vec<u32>> {
    compile(&resolve_depth_ms_src())
}

fn resolve_depth_ms_src() -> String {
    let src = RESOLVE_DEPTH_CS
        .replace("UNORM24", UNORM24)
        .replace("var depth_image: texture_depth_2d;", "var depth_image: texture_depth_multisampled_2d;")
        .replace("var stencil_image: texture_2d<u32>;", "var stencil_image: texture_multisampled_2d<u32>;")
        .replace("textureLoad(depth_image, at, 0)", "textureLoad(depth_image, at, i32(firstTrailingBit(p.samples | 0x10u)))")
        .replace("textureLoad(stencil_image, at, 0)", "textureLoad(stencil_image, at, i32(firstTrailingBit(p.samples | 0x10u)))");
    debug_assert!(src.contains("texture_depth_multisampled_2d") && src.contains("firstTrailingBit"));
    src
}

/// A scaled resolve (linear, host order) written straight into the texture
/// that samples its surface, through the texture's unsigned-integer storage
/// view (binding 4) with the words the store shader would have copied
/// there (`scaled.rs`). Colour: only the image (`words` 1 or 2: r32uint,
/// rg32uint); the surface buffer is brought up to date from the image when
/// something else reads it. `ms`: a multisampled source.
pub fn resolve_image_cs(ms: bool, words: u32) -> Result<Vec<u32>> {
    let format = match words {
        1 => "r32uint",
        2 => "rg32uint",
        _ => return Err(anyhow!("resolve to image: {words} words a texel")),
    };
    let src = if ms { resolve_ms_src() } else { RESOLVE_CS.to_string() };
    // The resolve shader's own code with its 32/64 bpp stores redirected, so
    // the arithmetic compiles as in the buffer resolve (a separate entry
    // point rounded differently: frames 1-4 levels off in places).
    let old = r#"        mem[word] = swap_endian(pack_lo(c), p.endian);
        if (p.log_bpp == 3u) {
            mem[word + 1u] = swap_endian(pack_hi(c), p.endian);
        }
"#;
    let new = r#"        textureStore(out_img, vec2<i32>(i32(p.dst.x + id.x), i32(y)), vec4<u32>(swap_endian(pack_lo(c), p.endian), swap_endian(pack_hi(c), p.endian), 0u, 0u));
"#;
    if !src.contains(old) {
        return Err(anyhow!("resolve shader: store not found"));
    }
    let src = src.replace(old, new).replace(
        "@group(0) @binding(2) var<uniform> p: Params;",
        &format!("@group(0) @binding(2) var<uniform> p: Params;\n@group(0) @binding(4) var out_img: texture_storage_2d<{format}, write>;"),
    );
    compile(&src)
}

/// The depth resolve writing the surface buffer and the texture image
/// (r32uint view), converted to float as the store shader does when
/// `p.convert` says so: the conversion can't be undone, so the buffer keeps
/// the depth/stencil words.
pub fn resolve_depth_image_cs(ms: bool) -> Result<Vec<u32>> {
    let src = if ms { resolve_depth_ms_src() } else { RESOLVE_DEPTH_CS.replace("UNORM24", UNORM24) };
    let old = "    mem[p.dest_word + block] = swap_endian(word_value, p.endian);
";
    if !src.contains(old) {
        return Err(anyhow!("depth resolve shader: store not found"));
    }
    let new = r#"    mem[p.dest_word + block] = swap_endian(word_value, p.endian);
    var o = word_value;
    if (p.convert != 0u) {
        var f: f32;
        if (p.convert == 1u) {
            f = f32(v) / 16777215.0;
        } else {
            let e = (v >> 20u) & 0xFu;
            let m = v & 0xFFFFFu;
            if (e == 0u) { f = f32(m) / 1048576.0 * 6.1035156e-5; } else { f = bitcast<f32>(((e + 112u) << 23u) | (m << 3u)); }
        }
        o = bitcast<u32>(f);
    }
    textureStore(out_img, vec2<i32>(x, y), vec4<u32>(o, 0u, 0u, 0u));
"#;
    let src = src.replace(old, new).replace(
        "@group(0) @binding(3) var stencil_image",
        "@group(0) @binding(4) var out_img: texture_storage_2d<r32uint, write>;
@group(0) @binding(3) var stencil_image",
    );
    compile(&src)
}

/// Texture untile: one invocation per block of a level slice; reads the
/// device-local copy of guest memory (where resolves leave their output),
/// swaps and untiles, and writes tight rows for vkCmdCopyBufferToImage.
/// Same-format textures with 1, 2, 4, 8 or 16 bytes per block (1 and 2:
/// an invocation packs one output word, rows padded to whole words), and
/// 24-bit depth to float (`convert` 1 unorm, 2 20e4).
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

fn block_at(x: u32, y: u32) -> u32 {
    if (p.tiled != 0u) {
        return u32(tiled_offset(i32(x), i32(y), i32(p.pitch), p.log_bpb));
    }
    return y * p.pitch + x;
}

@compute @workgroup_size(8, 8, 1)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if (p.log_bpb < 2u) {
        // 1 or 2 bytes a block: `per` blocks to one output word.
        let per = 4u >> p.log_bpb;
        let bits = 8u << p.log_bpb;
        let x0 = id.x * per;
        if (x0 >= p.width || id.y >= p.height) { return; }
        var word = 0u;
        for (var j = 0u; j < per; j++) {
            if (x0 + j < p.width) {
                let byte = block_at(x0 + j + p.off_x, id.y + p.off_y) << p.log_bpb;
                let w = swap_endian(src[p.src_word + (byte >> 2u)], p.endian);
                word |= ((w >> ((byte & 3u) * 8u)) & ((1u << bits) - 1u)) << (j * bits);
            }
        }
        dst[p.dst_word + (id.y * p.row_blocks + x0) / per] = word;
        return;
    }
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

/// A scaled surface's texels straight into a texture image, through an
/// unsigned-integer view of it (`MUTABLE_FORMAT`): the rows are linear and
/// host-order already, so each invocation moves one texel (or converts
/// 24-bit depth to a float, as the untile shader does). `FORMAT` and `WORDS`
/// are filled in per texel size.
const STORE_CS: &str = r#"
struct Params {
    pitch: u32,
    width: u32,
    height: u32,
    convert: u32,
}
@group(0) @binding(0) var<storage, read> src: array<u32>;
@group(0) @binding(1) var dst: texture_storage_2d<FORMAT, write>;
@group(0) @binding(2) var<uniform> p: Params;

@compute @workgroup_size(8, 8, 1)
fn main(@builtin(global_invocation_id) id: vec3<u32>) {
    if (id.x >= p.width || id.y >= p.height) { return; }
    let s = (id.y * p.pitch + id.x) * WORDSu;
    let at = vec2<i32>(id.xy);
    STORE
}
"#;

/// The store shader for 1, 2 or 4 words a texel.
pub fn store_cs(words: u32) -> Result<Vec<u32>> {
    let (format, store) = match words {
        1 => (
            "r32uint",
            r#"var v = src[s];
    if (p.convert != 0u) {
        let d = v >> 8u;
        var f: f32;
        if (p.convert == 1u) {
            f = f32(d) / 16777215.0;
        } else {
            let e = (d >> 20u) & 0xFu;
            let m = d & 0xFFFFFu;
            if (e == 0u) { f = f32(m) / 1048576.0 * 6.1035156e-5; } else { f = bitcast<f32>(((e + 112u) << 23u) | (m << 3u)); }
        }
        v = bitcast<u32>(f);
    }
    textureStore(dst, at, vec4<u32>(v, 0u, 0u, 0u));"#,
        ),
        2 => ("rg32uint", "textureStore(dst, at, vec4<u32>(src[s], src[s + 1u], 0u, 0u));"),
        4 => ("rgba32uint", "textureStore(dst, at, vec4<u32>(src[s], src[s + 1u], src[s + 2u], src[s + 3u]));"),
        _ => return Err(anyhow!("store shader: {words} words a texel")),
    };
    compile(&STORE_CS.replace("FORMAT", format).replace("WORDS", &words.to_string()).replace("STORE", store))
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
    /// The shaders' 24-bit unorm depth conversions (`UNORM24`,
    /// mirrored in f32: GPU adds and multiplies round correctly) are exact
    /// inverses for every value, and an ideal D24 store of the decoded depth
    /// (round(d x (2^24 - 1))) gives the value back.
    #[test]
    fn unorm24_round_trips() {
        let to = |d: f32| {
            let c = d.clamp(0.0, 1.0);
            let s = c * 16777216.0;
            let i = s.floor();
            let t = (s - i) - c;
            let v = i as u32;
            (if t >= 0.5 {
                v + 1
            } else if t < -0.5 {
                v - 1
            } else {
                v
            })
            .min(0xFF_FFFF)
        };
        let from = |v: u32| {
            let a = v as f32 * 5.960_464_5e-8;
            a + a * 5.960_464_5e-8
        };
        for v in 0..1u32 << 24 {
            let d = from(v);
            assert_eq!(to(d), v);
            assert_eq!((d as f64 * 16_777_215.0).round() as u32, v);
        }
    }

    #[test]
    fn test_shaders_compile() {
        for s in [super::resolve_cs(), super::resolve_depth_cs(), super::resolve_ms_cs(), super::resolve_depth_ms_cs(), super::untile_cs(), super::test_vs(), super::test_ps(), super::textured_vs(), super::textured_ps()] {
            assert_eq!(s.unwrap()[0], 0x0723_0203);
        }
        for ms in [false, true] {
            for s in [super::resolve_image_cs(ms, 1), super::resolve_image_cs(ms, 2), super::resolve_depth_image_cs(ms)] {
                assert_eq!(s.unwrap()[0], 0x0723_0203);
            }
        }
    }
}
