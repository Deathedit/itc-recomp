//! Draw packets: where the indices come from, reading them, and turning the
//! Xenos primitive types into what Vulkan draws (CPU index expansion; the
//! rectangle list goes through a geometry shader).

use super::regs::{self, DrawInitiator, prim, source};
use crate::memory::{physical, physical_to_guest};

/// The indices of a DRAW_INDX / DRAW_INDX_2 packet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexSource {
    /// An index buffer in guest physical memory.
    Dma { base: u32, count: u32, endian: u32 },
    Auto,
    /// Indices in the packet (raw dwords, 16-bit indices packed low half first).
    Immediate(Vec<u32>),
}

#[derive(Clone, Debug)]
pub struct DrawPacket {
    pub initiator: DrawInitiator,
    pub indices: IndexSource,
}

/// What the host draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Topology {
    PointList,
    LineList,
    LineStrip,
    TriangleList,
    TriangleStrip,
    /// Triangle list input, three vertices per rectangle; a geometry shader
    /// makes the fourth corner.
    RectList,
}

/// Restart index in expanded strips.
pub const RESTART: u32 = 0xFFFF_FFFF;

/// The guest index values (before VGT_INDX_OFFSET).
pub fn read_indices(packet: &DrawPacket) -> Vec<u32> {
    let n = packet.initiator.num_indices;
    match &packet.indices {
        IndexSource::Auto => (0..n).collect(),
        IndexSource::Dma { base, count, endian } => {
            let count = (*count).min(n) as usize;
            let g = physical_to_guest(physical(*base));
            // Whole dwords as the GPU reads them (the endian swap per dword).
            let words = if packet.initiator.index_32bit { count } else { count.div_ceil(2) };
            let src = unsafe { std::slice::from_raw_parts(crate::memory::host(g) as *const u8, words * 4) };
            let mut out = Vec::with_capacity(words * 2);
            if packet.initiator.index_32bit {
                for_dwords(src, *endian, |w| out.push(w));
            } else {
                for_dwords(src, *endian, |w| {
                    out.push(w & 0xFFFF);
                    out.push(w >> 16);
                });
                out.truncate(count);
            }
            out
        }
        IndexSource::Immediate(words) => {
            if packet.initiator.index_32bit {
                words.iter().copied().take(n as usize).collect()
            } else {
                (0..n.min(words.len() as u32 * 2)).map(|i| (words[(i / 2) as usize] >> (16 * (i & 1))) & 0xFFFF).collect()
            }
        }
    }
}

/// Calls `f` with each little-endian dword of `src` after the GPU's endian
/// swap (one loop per mode, so each vectorises).
#[inline]
fn for_dwords(src: &[u8], endian: u32, mut f: impl FnMut(u32)) {
    let words = src.chunks_exact(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]]));
    match endian & 3 {
        0 => words.for_each(&mut f),
        1 => words.for_each(|v| f(((v & 0x00FF_00FF) << 8) | ((v >> 8) & 0x00FF_00FF))),
        2 => words.for_each(|v| f(v.swap_bytes())),
        _ => words.for_each(|v| f(v.rotate_left(16))),
    }
}

/// Indices ready for the host: offset applied, restarts mapped to RESTART.
pub fn prepare_indices(raw: &[u32], offset: u32, reset: Option<u32>) -> Vec<u32> {
    let mut v = raw.to_vec();
    prepare_in_place(&mut v, offset, reset);
    v
}

/// `prepare_indices` in place; whether any restart was found.
pub fn prepare_in_place(v: &mut [u32], offset: u32, reset: Option<u32>) -> bool {
    match reset {
        None => {
            for i in v.iter_mut() {
                *i = i.wrapping_add(offset) & 0x00FF_FFFF;
            }
            false
        }
        Some(r) => {
            let mut any = false;
            for i in v.iter_mut() {
                let hit = *i == r;
                any |= hit;
                *i = if hit { RESTART } else { i.wrapping_add(offset) & 0x00FF_FFFF };
            }
            any
        }
    }
}

/// `expand` taking the indices by value: lists and strips without restarts
/// keep their vector (the common case: no copy).
pub fn expand_owned(prim_type: u32, mut indices: Vec<u32>, restarts: bool) -> Option<(Topology, Vec<u32>)> {
    if !restarts {
        let t = match prim_type {
            prim::POINT_LIST => Some((Topology::PointList, indices.len())),
            prim::LINE_LIST => Some((Topology::LineList, indices.len() & !1)),
            prim::LINE_STRIP => Some((Topology::LineStrip, indices.len())),
            prim::TRIANGLE_LIST | prim::TRIANGLE_WITH_W_FLAGS => Some((Topology::TriangleList, indices.len() / 3 * 3)),
            prim::TRIANGLE_STRIP => Some((Topology::TriangleStrip, indices.len())),
            prim::RECTANGLE_LIST => Some((Topology::RectList, indices.len() / 3 * 3)),
            _ => None,
        };
        if let Some((t, n)) = t {
            indices.truncate(n);
            return Some((t, indices));
        }
    }
    expand(prim_type, &indices)
}

/// Splits on RESTART.
fn runs(indices: &[u32]) -> impl Iterator<Item = &[u32]> {
    indices.split(|&i| i == RESTART).filter(|r| !r.is_empty())
}

/// Expands a primitive type's indices to a host topology. None for types
/// the renderer doesn't draw.
pub fn expand(prim_type: u32, indices: &[u32]) -> Option<(Topology, Vec<u32>)> {
    let mut out = Vec::with_capacity(indices.len() * 2);
    let t = match prim_type {
        prim::POINT_LIST => {
            out.extend(indices.iter().filter(|&&i| i != RESTART));
            Topology::PointList
        }
        prim::LINE_LIST => {
            for r in runs(indices) {
                out.extend_from_slice(&r[..r.len() & !1]);
            }
            Topology::LineList
        }
        prim::LINE_STRIP => {
            out.extend_from_slice(indices);
            Topology::LineStrip
        }
        prim::LINE_LOOP => {
            for r in runs(indices) {
                if r.len() >= 2 {
                    for w in r.windows(2) {
                        out.extend_from_slice(w);
                    }
                    out.extend_from_slice(&[r[r.len() - 1], r[0]]);
                }
            }
            Topology::LineList
        }
        prim::TRIANGLE_LIST | prim::TRIANGLE_WITH_W_FLAGS => {
            for r in runs(indices) {
                out.extend_from_slice(&r[..r.len() / 3 * 3]);
            }
            Topology::TriangleList
        }
        prim::TRIANGLE_STRIP => {
            out.extend_from_slice(indices);
            Topology::TriangleStrip
        }
        prim::TRIANGLE_FAN | prim::POLYGON => {
            for r in runs(indices) {
                for i in 1..r.len().saturating_sub(1) {
                    out.extend_from_slice(&[r[0], r[i], r[i + 1]]);
                }
            }
            Topology::TriangleList
        }
        prim::QUAD_LIST => {
            for r in runs(indices) {
                for q in r.chunks_exact(4) {
                    out.extend_from_slice(&[q[0], q[1], q[2], q[0], q[2], q[3]]);
                }
            }
            Topology::TriangleList
        }
        prim::QUAD_STRIP => {
            for r in runs(indices) {
                let mut i = 0;
                while i + 3 < r.len() {
                    let (a, b, c, d) = (r[i], r[i + 1], r[i + 2], r[i + 3]);
                    out.extend_from_slice(&[a, b, c, b, d, c]);
                    i += 2;
                }
            }
            Topology::TriangleList
        }
        prim::RECTANGLE_LIST => {
            for r in runs(indices) {
                out.extend_from_slice(&r[..r.len() / 3 * 3]);
            }
            Topology::RectList
        }
        _ => return None,
    };
    Some((t, out))
}

/// Decodes the index part of a draw packet from its dwords after the
/// initiator (DMA: base, size; immediate: the indices).
pub fn decode_packet(initiator: u32, rest: &[u32]) -> DrawPacket {
    let initiator = DrawInitiator::decode(initiator);
    let indices = match initiator.source_select {
        source::DMA if rest.len() >= 2 => {
            IndexSource::Dma { base: rest[0], count: rest[1] & 0x00FF_FFFF, endian: rest[1] >> 30 }
        }
        source::IMMEDIATE => IndexSource::Immediate(rest.to_vec()),
        _ => IndexSource::Auto,
    };
    DrawPacket { initiator, indices }
}

/// The multi-primitive reset index if enabled.
/// Point sprites without a geometry shader: each point index `i` becomes two
/// triangles over the vertex indices `i << 2 | corner` (corner bit 0 = x,
/// bit 1 = y), which the `xenos::Options::vs_point_sprite` VS decodes.
pub fn point_sprite_indices(points: &[u32]) -> Vec<u32> {
    points.iter().flat_map(|&i| [0, 1, 2, 2, 1, 3].map(|c| i << 2 | c)).collect()
}

/// PA_SU_POINT_SIZE and PA_SU_POINT_MINMAX: the sprite (width, height) and
/// the (min, max) diameter for a VS point size, in pixels (the registers hold
/// radii in 12.4 fixed point).
pub fn point_sizes(regs: &[u32]) -> ([f32; 2], [f32; 2]) {
    let size = regs[regs::PA_SU_POINT_SIZE as usize];
    let minmax = regs[regs::PA_SU_POINT_MINMAX as usize];
    let px = |v: u32| (v & 0xFFFF) as f32 / 8.0;
    ([px(size >> 16), px(size)], [px(minmax), px(minmax >> 16)])
}

pub fn reset_index(regs: &[u32]) -> Option<u32> {
    regs::ScModeCntl::decode(regs[regs::PA_SU_SC_MODE_CNTL as usize])
        .multi_prim_ib
        .then_some(regs[regs::VGT_MULTI_PRIM_IB_RESET_INDX as usize])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initiator_fields() {
        // tri list, DMA, 32-bit, 300 indices
        let d = DrawInitiator::decode(300 << 16 | 1 << 11 | 0 << 6 | 4);
        assert_eq!((d.prim_type, d.source_select, d.index_32bit, d.num_indices), (4, 0, true, 300));
        let p = decode_packet(3 << 16 | 2 << 6 | 8, &[]);
        assert_eq!(p.indices, IndexSource::Auto);
        assert_eq!(p.initiator.prim_type, prim::RECTANGLE_LIST);
        let p = decode_packet(4 << 16 | 4, &[0x1234_0000, 0x4000_0004]);
        assert_eq!(p.indices, IndexSource::Dma { base: 0x1234_0000, count: 4, endian: 1 });
    }

    #[test]
    fn expansions() {
        assert_eq!(expand(prim::QUAD_LIST, &[0, 1, 2, 3, 4, 5, 6, 7]).unwrap().1, vec![0, 1, 2, 0, 2, 3, 4, 5, 6, 4, 6, 7]);
        assert_eq!(expand(prim::TRIANGLE_FAN, &[0, 1, 2, 3]).unwrap(), (Topology::TriangleList, vec![0, 1, 2, 0, 2, 3]));
        assert_eq!(expand(prim::LINE_LOOP, &[5, 6, 7]).unwrap(), (Topology::LineList, vec![5, 6, 6, 7, 7, 5]));
        assert_eq!(expand(prim::RECTANGLE_LIST, &[0, 1, 2, 3]).unwrap(), (Topology::RectList, vec![0, 1, 2]));
        assert_eq!(expand(prim::QUAD_STRIP, &[0, 1, 2, 3, 4, 5]).unwrap().1, vec![0, 1, 2, 1, 3, 2, 2, 3, 4, 3, 5, 4]);
        // A fan with a restart is two fans.
        assert_eq!(expand(prim::TRIANGLE_FAN, &[0, 1, 2, RESTART, 3, 4, 5]).unwrap().1, vec![0, 1, 2, 3, 4, 5]);
        assert!(expand(0x3F, &[0]).is_none());
        assert_eq!(prepare_indices(&[1, 0xFFFF, 2], 10, Some(0xFFFF)), vec![11, RESTART, 12]);
    }

    #[test]
    fn point_sprites() {
        assert_eq!(point_sprite_indices(&[0, 5]), vec![0, 1, 2, 2, 1, 3, 20, 21, 22, 22, 21, 23]);
        // Corners of each sprite: x = bit 0, y = bit 1, both triangles cover all four.
        for t in point_sprite_indices(&[7]).chunks(3) {
            assert!(t.iter().all(|v| v >> 2 == 7));
        }
        let mut regs = vec![0u32; 0x10000];
        // Radius 1.0 (16 in 12.4) wide = 2 px, 1 px high; diameters 0.5..8.
        regs[regs::PA_SU_POINT_SIZE as usize] = 16 << 16 | 8;
        regs[regs::PA_SU_POINT_MINMAX as usize] = 64 << 16 | 4;
        assert_eq!(point_sizes(&regs), ([2.0, 1.0], [0.5, 8.0]));
    }

    #[test]
    fn index_buffer_endian() {
        crate::memory::init().unwrap();
        let buf = crate::heap::physical().alloc(64, 64);
        // Big-endian u16 indices 0x0102, 0x0304, 0x0506 as the CPU writes them.
        for (i, v) in [0x0102u16, 0x0304, 0x0506].iter().enumerate() {
            unsafe { crate::memory::st16(buf + i as u32 * 2, *v) };
        }
        let p = DrawPacket {
            initiator: DrawInitiator::decode(3 << 16 | 4),
            indices: IndexSource::Dma { base: physical(buf), count: 3, endian: 1 },
        };
        assert_eq!(read_indices(&p), vec![0x0102, 0x0304, 0x0506]);
        for (i, v) in [7u32, 0x10000, 9].iter().enumerate() {
            unsafe { crate::memory::st32(buf + i as u32 * 4, *v) };
        }
        let p = DrawPacket {
            initiator: DrawInitiator::decode(3 << 16 | 1 << 11 | 4),
            indices: IndexSource::Dma { base: physical(buf), count: 3, endian: 2 },
        };
        assert_eq!(read_indices(&p), vec![7, 0x10000, 9]);
        let p = DrawPacket { initiator: DrawInitiator::decode(3 << 16 | 1 << 6 | 4), indices: IndexSource::Immediate(vec![0x0002_0001, 3]) };
        assert_eq!(read_indices(&p), vec![1, 2, 3]);
        crate::heap::physical().free(buf);
    }
}
