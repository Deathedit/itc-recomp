//! Vertex fetch layout as data.
//!
//! The game's D3D patches a vertex shader's vertex fetches the first time
//! it's drawn with a vertex declaration (`PatchVertexShaderToMatchVertexDeclaration`):
//! the format, signs, exponent, stride, offset, fetch constant, destination
//! register and swizzle of each fetch come from the declaration, and the
//! rest of the shader stays as in the game's data. A shader translated
//! with `crate::translate_generic_fetch` reads those fields from push
//! constants (`GenericFetch`: a fetch's three dwords per entry, in address
//! order) when it runs, so one translation of the data's shader draws
//! every patched copy of it while the copy's own translation compiles.
//! `fetch_layout` gives a shader's key (equal for every patched copy of
//! one shader) and its fetches' dwords.

use crate::ucode::{self, FetchOp, Instr};

/// Most vertex fetches a generic shader takes (one `vec4<u32>` each: 256
/// bytes of push constants).
pub const MAX_FETCHES: usize = 16;
/// Push constant bytes a generic shader reads (vertex stage, offset 0).
pub const PUSH_BYTES: u32 = (MAX_FETCHES * 16) as u32;

/// The bits of a vertex fetch's dwords the patch may change: destination
/// register, fetch constant and prefetch count; destination swizzle,
/// signs, format, exponent and mini; stride and offset.
pub const PATCHED: [u32; 3] = [0x3FF3_F000, 0x7FFF_7FFF, 0x7FFF_FFFF];

/// A shader's vertex fetch layout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FetchLayout {
    /// FNV-1a 64 over the dwords with `PATCHED` cleared in each fetch.
    pub key: u64,
    /// Each vertex fetch's dwords, in address order.
    pub fetches: Vec<[u32; 3]>,
}

impl FetchLayout {
    /// The push constants for these fetches (`PUSH_BYTES`).
    pub fn push_constants(&self) -> [[u32; 4]; MAX_FETCHES] {
        let mut p = [[0u32; 4]; MAX_FETCHES];
        for (d, f) in p.iter_mut().zip(&self.fetches) {
            d[..3].copy_from_slice(f);
        }
        p
    }
}

/// Addresses of the vertex fetches in `ucode`, sorted.
pub(crate) fn fetch_addresses(ucode: &[u32]) -> Vec<u32> {
    let mut out = Vec::new();
    for cf in ucode::decode_cf(ucode) {
        if !cf.op().is_exec() {
            continue;
        }
        for (addr, ins, _) in ucode::clause(ucode, &cf) {
            if let Instr::Fetch(f) = ins
                && f.op() == FetchOp::VertexFetch
            {
                out.push(addr);
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// The layout of a vertex shader's fetches, if a generic translation can
/// stand in for it: 1 to `MAX_FETCHES` vertex fetches, none writing a
/// register relative to the loop counter.
pub fn fetch_layout(ucode: &[u32]) -> Option<FetchLayout> {
    let addrs = fetch_addresses(ucode);
    if addrs.is_empty() || addrs.len() > MAX_FETCHES {
        return None;
    }
    let mut words = ucode.to_vec();
    let mut fetches = Vec::with_capacity(addrs.len());
    for &a in &addrs {
        let at = a as usize * 3;
        let f: [u32; 3] = ucode.get(at..at + 3)?.try_into().ok()?;
        if ucode::Fetch(f).dst_relative() {
            return None;
        }
        for i in 0..3 {
            words[at + i] &= !PATCHED[i];
        }
        fetches.push(f);
    }
    let mut key = 0xcbf2_9ce4_8422_2325u64;
    for w in &words {
        for b in w.to_le_bytes() {
            key ^= b as u64;
            key = key.wrapping_mul(0x100_0000_01b3);
        }
    }
    Some(FetchLayout { key, fetches })
}

/// A vertex format's components: (dword, kind, bits, lowest bit) each,
/// kind 1 fixed point, 2 half float, 3 float (as `Gen::vfetch_format`).
type Component = (u32, u32, u32, u32);

const FORMATS: &[(u32, &[Component])] = &[
    (2, &[(0, 1, 8, 0)]),
    (6, &[(0, 1, 8, 0), (0, 1, 8, 8), (0, 1, 8, 16), (0, 1, 8, 24)]),
    (7, &[(0, 1, 10, 0), (0, 1, 10, 10), (0, 1, 10, 20), (0, 1, 2, 30)]),
    (16, &[(0, 1, 11, 0), (0, 1, 11, 11), (0, 1, 10, 22)]),
    (17, &[(0, 1, 10, 0), (0, 1, 11, 10), (0, 1, 11, 21)]),
    (24, &[(0, 1, 16, 0)]),
    (25, &[(0, 1, 16, 0), (0, 1, 16, 16)]),
    (26, &[(0, 1, 16, 0), (0, 1, 16, 16), (1, 1, 16, 0), (1, 1, 16, 16)]),
    (30, &[(0, 2, 16, 0)]),
    (31, &[(0, 2, 16, 0), (0, 2, 16, 16)]),
    (32, &[(0, 2, 16, 0), (0, 2, 16, 16), (1, 2, 16, 0), (1, 2, 16, 16)]),
    (33, &[(0, 1, 32, 0)]),
    (34, &[(0, 1, 32, 0), (1, 1, 32, 0)]),
    (35, &[(0, 1, 32, 0), (1, 1, 32, 0), (2, 1, 32, 0), (3, 1, 32, 0)]),
    (36, &[(0, 3, 32, 0)]),
    (37, &[(0, 3, 32, 0), (1, 3, 32, 0)]),
    (38, &[(0, 3, 32, 0), (1, 3, 32, 0), (2, 3, 32, 0), (3, 3, 32, 0)]),
    (57, &[(0, 3, 32, 0), (1, 3, 32, 0), (2, 3, 32, 0)]),
];

/// WGSL for a generic shader: the push constants and the fetch helpers
/// (the arithmetic of `Gen::vfetch_format`, with the fields read when the
/// shader runs; one loop over a format's components keeps the code that
/// each fetch inlines small).
pub(crate) fn wgsl() -> String {
    let mut cases = String::new();
    for (fmt, comps) in FORMATS {
        let c: Vec<String> = (0..4)
            .map(|i| match comps.get(i) {
                Some(&(w, kind, n, lo)) => format!("{}u", w << 12 | kind << 10 | (n - 1) << 5 | lo),
                None => "0u".into(),
            })
            .collect();
        cases += &format!("        case {fmt}u: {{ return vec4<u32>({}); }}\n", c.join(", "));
    }
    GENERIC_WGSL.replace("        // formats\n", &cases)
}

const GENERIC_WGSL: &str = r#"
struct GenericFetch {
    f: array<vec4<u32>, 16>,
}
var<immediate> gf: GenericFetch;

// A fixed-point field (`n` bits at `lo`) as a fetch's signs and exponent say.
fn gfix(w: u32, lo: u32, n: u32, w1: u32) -> f32 {
    var v: f32;
    if (((w1 >> 12u) & 1u) != 0u) {
        let s = f32(extractBits(bitcast<i32>(w), lo, n));
        if (((w1 >> 13u) & 1u) != 0u) {
            v = s;
        } else if (((w1 >> 14u) & 1u) != 0u) {
            v = (s * 2.0 + 1.0) / (exp2(f32(n)) - 1.0);
        } else {
            v = max(s / (exp2(f32(n - 1u)) - 1.0), -1.0);
        }
    } else if (((w1 >> 13u) & 1u) != 0u) {
        v = f32(extractBits(w, lo, n));
    } else {
        v = f32(extractBits(w, lo, n)) / (exp2(f32(n)) - 1.0);
    }
    let e = bitcast<i32>(w1 << 2u) >> 26u;
    if (e != 0) {
        v = v * exp2(f32(e));
    }
    return v;
}

// A vertex format's components: dword << 12 | kind << 10 | (bits - 1) << 5
// | lowest bit; kind 0 none, 1 fixed point, 2 half float, 3 float.
fn gformat(fmt: u32) -> vec4<u32> {
    switch (fmt) {
        // formats
        default: { return vec4<u32>(0u); }
    }
}

// One vertex fetch: vertex `vi`, fetch constant `cn`, `stride` dwords, the
// fetch's second and third dwords (format, signs, offset).
fn gfetch(vi: i32, cn: u32, stride: u32, w1: u32, w2: u32) -> vec4<f32> {
    let vc = fk[cn / 2u];
    let odd = (cn & 1u) != 0u;
    let base = select(vc.x, vc.z, odd);
    let ve = select(vc.y, vc.w, odd) & 3u;
    let offset = bitcast<i32>(w2 << 1u) >> 9u;
    let vb = ((base & 0x1FFFFFFCu) >> 2u) + u32(vi * i32(stride) + offset);
    let d = gformat((w1 >> 16u) & 63u);
    var v = vec4<f32>(0.0, 0.0, 0.0, 1.0);
    for (var i = 0u; i < 4u; i++) {
        let c = d[i];
        let kind = (c >> 10u) & 3u;
        if (kind == 0u) {
            continue;
        }
        let w = gswap(mem[vb + (c >> 12u)], ve);
        let lo = c & 31u;
        if (kind == 1u) {
            v[i] = gfix(w, lo, ((c >> 5u) & 31u) + 1u, w1);
        } else if (kind == 2u) {
            v[i] = unpack2x16float(w >> lo).x;
        } else {
            v[i] = bitcast<f32>(w);
        }
    }
    return v;
}

// A fetch's destination swizzle applied to `old` (the register): 0-3 a
// component of `v`, 4 zero, 5 one, else kept.
fn gswz(old: vec4<f32>, v: vec4<f32>, w1: u32) -> vec4<f32> {
    var o = old;
    for (var i = 0u; i < 4u; i++) {
        let c = (w1 >> (3u * i)) & 7u;
        if (c < 4u) {
            o[i] = v[c];
        } else if (c == 4u) {
            o[i] = 0.0;
        } else if (c == 5u) {
            o[i] = 1.0;
        }
    }
    return o;
}
"#;
