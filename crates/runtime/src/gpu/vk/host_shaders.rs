//! Host-side shaders in WGSL, compiled to SPIR-V with naga at startup: the
//! `ITC_TEST_SHADERS=1` stand-ins for translated Xenos shaders.

use anyhow::{Result, anyhow};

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
        for s in [super::test_vs(), super::test_ps(), super::textured_vs(), super::textured_ps()] {
            assert_eq!(s.unwrap()[0], 0x0723_0203);
        }
    }
}
