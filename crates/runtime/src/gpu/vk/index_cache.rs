//! Index lists kept on the GPU. A draw's indices go through the same steps
//! every frame (read from guest memory, endian swap, VGT_INDX_OFFSET, restart
//! index, strips and rectangles expanded, point sprites), and most index
//! buffers never change. The final list is kept in a GPU buffer, keyed by
//! everything those steps read, and used again until the game writes a page
//! of the guest range (`watch`). Lists that keep changing, D3D's own ring and
//! indices inside the packet go through the upload ring as before.
//! `ITC_INDEX_CACHE=0` turns it off.

use super::*;

/// The cache buffer. When it fills up, everything is dropped (after the GPU
/// is done with it) and the cache starts again.
const SIZE: u64 = 64 << 20;
/// D3D's own 1 MB ring (allocated at 0x1A000 by CreateDevice): what it holds
/// changes every frame.
const RING_END: u32 = 0x11_A000;
/// A list whose guest range was written is left uncached for this many frames.
const COOL_DOWN: u64 = 300;

pub(super) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !std::env::var("ITC_INDEX_CACHE").is_ok_and(|v| v == "0"))
}

/// Everything the final list depends on.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct IndexKey {
    /// Physical address of the guest list; 0 for auto indices.
    base: u32,
    /// Indices read (the DMA count, capped by num_indices) and num_indices.
    count: u32,
    num: u32,
    endian: u32,
    is32: bool,
    offset: u32,
    reset: Option<u32>,
    prim: u32,
    sprites: bool,
}

impl IndexKey {
    /// None: not cacheable (indices in the packet, D3D's ring).
    pub(super) fn new(regs: &[u32], packet: &draw::DrawPacket, sprites: bool) -> Option<IndexKey> {
        let i = &packet.initiator;
        let (base, count, endian) = match packet.indices {
            draw::IndexSource::Auto => (0, i.num_indices, 0),
            draw::IndexSource::Dma { base, count, endian } => {
                let base = base & 0x1FFF_FFFF;
                if base < RING_END || !watch::enabled() {
                    return None;
                }
                (base, count.min(i.num_indices), endian)
            }
            draw::IndexSource::Immediate(_) => return None,
        };
        Some(IndexKey {
            base,
            count,
            num: i.num_indices,
            endian,
            is32: i.index_32bit,
            offset: regs[regs::VGT_INDX_OFFSET as usize],
            reset: draw::reset_index(regs),
            prim: i.prim_type,
            sprites,
        })
    }

    /// The guest bytes read (physical), if any.
    fn range(&self) -> Option<(u32, u32)> {
        if self.base == 0 {
            return None;
        }
        let words = if self.is32 { self.count } else { self.count.div_ceil(2) };
        Some((self.base, self.base + words * 4))
    }
}

struct Entry {
    /// First index in the cache buffer.
    first: u32,
    count: u32,
    topology: Topology,
    /// Write generation the guest bytes were read at.
    generation: u32,
}

pub(super) struct IndexCache {
    pub buffer: vk::Buffer,
    memory: vk::DeviceMemory,
    ptr: *mut u8,
    head: u64,
    map: HashMap<IndexKey, Entry>,
    /// Lists whose range was written, and the frame they may be cached again.
    cooling: HashMap<IndexKey, u64>,
    pub hits: u64,
    pub misses: u64,
    pub uncached: u64,
    pub flushes: u64,
    /// Draws (and indices) not looked up: D3D's ring, packet indices.
    pub skipped: u64,
    pub skipped_indices: u64,
    pub hit_indices: u64,
}

impl IndexCache {
    pub(super) fn new(gpu: &Gpu) -> Result<IndexCache> {
        let (buffer, memory, ptr) = gpu.host_buffer_prefer(SIZE, vk::BufferUsageFlags::INDEX_BUFFER, vk::MemoryPropertyFlags::DEVICE_LOCAL)?;
        Ok(IndexCache {
            buffer,
            memory,
            ptr,
            head: 0,
            map: HashMap::default(),
            cooling: HashMap::default(),
            hits: 0,
            misses: 0,
            uncached: 0,
            flushes: 0,
            skipped: 0,
            skipped_indices: 0,
            hit_indices: 0,
        })
    }

    pub(super) unsafe fn destroy(&self, d: &ash::Device) {
        unsafe {
            d.destroy_buffer(self.buffer, None);
            d.free_memory(self.memory, None);
        }
    }
}

/// Where a draw's indices are.
pub(super) enum Indices {
    /// In the upload ring (written by the caller).
    Ring(Vec<u32>),
    /// In the cache buffer from index `first`.
    Cached { first: u32, count: u32 },
}

impl Indices {
    pub(super) fn count(&self) -> u32 {
        match self {
            Indices::Ring(v) => v.len() as u32,
            Indices::Cached { count, .. } => *count,
        }
    }
}

/// The steps from guest indices to the host list; None: the primitive type
/// isn't drawn. Also the largest raw index (ITC_TEST_SHADERS).
pub(super) fn build(regs: &[u32], packet: &draw::DrawPacket, sprites: bool, want_max: bool) -> Option<(Topology, Vec<u32>, u32)> {
    let mut indices = draw::read_indices(packet);
    let raw_max = if want_max { indices.iter().copied().max().unwrap_or(0) } else { 0 };
    let restarts = draw::prepare_in_place(&mut indices, regs[regs::VGT_INDX_OFFSET as usize], draw::reset_index(regs));
    let (mut topology, mut indices) = draw::expand_owned(packet.initiator.prim_type, indices, restarts)?;
    if sprites {
        indices = draw::point_sprite_indices(&indices);
        topology = Topology::TriangleList;
    }
    Some((topology, indices, raw_max))
}

impl Renderer {
    /// A draw's indices: from the cache, built into it, or built for the
    /// ring. None: the primitive type isn't drawn.
    pub(super) fn draw_indices(&mut self, regs: &[u32], packet: &draw::DrawPacket, sprites: bool) -> Result<Option<(Topology, Indices, u32)>> {
        let key = if self.index_cache.is_some() && self.test_modules.is_none() { IndexKey::new(regs, packet, sprites) } else { None };
        let Some(key) = key else {
            if let Some(c) = self.index_cache.as_mut() {
                c.skipped += 1;
                c.skipped_indices += packet.initiator.num_indices as u64;
            }
            return Ok(build(regs, packet, sprites, self.test_modules.is_some()).map(|(t, v, m)| (t, Indices::Ring(v), m)));
        };
        let frame = self.frame;
        let c = self.index_cache.as_mut().unwrap();
        if let Some(e) = c.map.get(&key) {
            if key.range().is_none_or(|(a, b)| !watch::written_since(a, b, e.generation)) {
                c.hits += 1;
                c.hit_indices += e.count as u64;
                return Ok(Some((e.topology, Indices::Cached { first: e.first, count: e.count }, 0)));
            }
            c.map.remove(&key);
            c.cooling.insert(key, frame + COOL_DOWN);
        }
        if c.cooling.get(&key).is_some_and(|&until| frame < until) {
            c.uncached += 1;
            return Ok(build(regs, packet, sprites, false).map(|(t, v, m)| (t, Indices::Ring(v), m)));
        }
        c.cooling.remove(&key);
        // Snapshot and protect before reading (watch.rs).
        let generation = watch::snapshot();
        if let Some((a, b)) = key.range() {
            watch::protect(a, b);
        }
        let Some((topology, list, _)) = build(regs, packet, sprites, false) else { return Ok(None) };
        let bytes = list.len() as u64 * 4;
        if bytes == 0 || bytes > SIZE / 4 {
            c.uncached += 1;
            return Ok(Some((topology, Indices::Ring(list), 0)));
        }
        if c.head + bytes > SIZE {
            // Full: drop everything once the GPU is done with it.
            self.submit(true)?;
            let c = self.index_cache.as_mut().unwrap();
            c.map.clear();
            c.head = 0;
            c.flushes += 1;
        }
        let c = self.index_cache.as_mut().unwrap();
        let first = (c.head / 4) as u32;
        unsafe { std::ptr::copy_nonoverlapping(list.as_ptr() as *const u8, c.ptr.add(c.head as usize), bytes as usize) };
        c.head += bytes;
        c.misses += 1;
        let count = list.len() as u32;
        c.map.insert(key, Entry { first, count, topology, generation });
        Ok(Some((topology, Indices::Cached { first, count }, 0)))
    }
}
