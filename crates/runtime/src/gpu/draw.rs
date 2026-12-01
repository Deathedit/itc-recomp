//! Draw packets: where the indices come from, reading them, and turning the
//! Xenos primitive types into what Vulkan draws (CPU index expansion; the
//! rectangle list goes through a geometry shader).

use super::regs::{self, DrawInitiator, prim, source};
use super::tiling;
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
            let count = (*count).min(n);
            let g = physical_to_guest(physical(*base));
            if packet.initiator.index_32bit {
                (0..count).map(|i| tiling::gpu_load(g + i * 4, *endian)).collect()
            } else {
                (0..count)
                    .map(|i| {
                        let w = tiling::gpu_load(g + (i & !1) * 2, *endian);
                        if i & 1 == 0 { w & 0xFFFF } else { w >> 16 }
                    })
                    .collect()
            }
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

/// Indices ready for the host: offset applied, restarts mapped to RESTART.
pub fn prepare_indices(raw: &[u32], offset: u32, reset: Option<u32>) -> Vec<u32> {
    raw.iter()
        .map(|&i| if Some(i) == reset { RESTART } else { i.wrapping_add(offset) & 0x00FF_FFFF })
        .collect()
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
