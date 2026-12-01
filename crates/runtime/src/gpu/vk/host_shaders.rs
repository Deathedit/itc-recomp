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
    let opts = naga::back::spv::Options {
        lang_version: (1, 3),
        flags: naga::back::spv::WriterFlags::empty(),
        ..Default::default()
    };
    naga::back::spv::write_vec(&module, &info, &opts, None).map_err(|e| anyhow!("SPIR-V: {e}"))
}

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

pub fn test_vs() -> Result<Vec<u32>> {
    compile(&format!("{COMMON}{TEST_VS}"))
}

pub fn test_ps() -> Result<Vec<u32>> {
    compile(&format!("{COMMON}{TEST_PS}"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn test_shaders_compile() {
        let vs = super::test_vs().unwrap();
        let ps = super::test_ps().unwrap();
        assert_eq!(vs[0], 0x0723_0203);
        assert_eq!(ps[0], 0x0723_0203);
    }
}
