//! The Xenos tiled surface layout (XGAddress2DTiledOffset), the GPU's
//! memory endian swaps, and the CPU-side untile / tiled fill.

/// The block index of (x, y) in a tiled 2D surface `width` blocks wide
/// (padded to 32), with 2^`log_bpb` bytes per block.
pub fn tiled_offset_2d(x: u32, y: u32, width: u32, log_bpb: u32) -> u32 {
    let (x, y) = (x as i64, y as i64);
    let aligned = ((width + 31) & !31) as i64;
    let macro_ = ((x >> 5) + (y >> 5) * (aligned >> 5)) << (log_bpb + 7);
    let micro = ((x & 7) + ((y & 0xE) << 2)) << log_bpb;
    let offset = macro_ + ((micro & !0xF) << 1) + (micro & 0xF) + ((y & 1) << 4);
    let bytes = ((offset & !0x1FF) << 3)
        + ((y & 16) << 7)
        + ((offset & 0x1C0) << 2)
        + (((((y & 8) >> 2) + (x >> 3)) & 3) << 6)
        + (offset & 0x3F);
    (bytes >> log_bpb) as u32
}

/// The swap the GPU applies to a dword for an endian mode (0 none, 1 8-in-16,
/// 2 8-in-32, 3 16-in-32). Its own inverse.
pub fn gpu_swap(v: u32, endian: u32) -> u32 {
    match endian & 3 {
        1 => ((v & 0x00FF_00FF) << 8) | ((v >> 8) & 0x00FF_00FF),
        2 => v.swap_bytes(),
        3 => v.rotate_left(16),
        _ => v,
    }
}

/// A dword of guest memory as the GPU reads it: raw (little-endian host
/// order of the bytes), then the endian swap.
pub fn gpu_load(guest: u32, endian: u32) -> u32 {
    let raw = unsafe { std::ptr::read_unaligned(crate::memory::host(guest) as *const u32) };
    gpu_swap(raw, endian)
}

pub fn gpu_store(guest: u32, endian: u32, v: u32) {
    unsafe { std::ptr::write_unaligned(crate::memory::host(guest) as *mut u32, gpu_swap(v, endian)) }
}

/// A 32 bpp surface at `base` (guest address) as linear ARGB words.
pub fn untile_32bpp(base: u32, width: u32, height: u32, pitch: u32, tiled: bool, endian: u32) -> Vec<u32> {
    let mut out = vec![0u32; (width * height) as usize];
    for y in 0..height {
        for x in 0..width {
            let block = if tiled { tiled_offset_2d(x, y, pitch, 2) } else { y * pitch + x };
            out[(y * width + x) as usize] = gpu_load(base.wrapping_add(block * 4), endian);
        }
    }
    out
}

/// Fills a 32 bpp surface (tiled or linear) with one value.
pub fn fill_32bpp(base: u32, width: u32, height: u32, pitch: u32, tiled: bool, endian: u32, value: u32) {
    for y in 0..height {
        for x in 0..width {
            let block = if tiled { tiled_offset_2d(x, y, pitch, 2) } else { y * pitch + x };
            gpu_store(base.wrapping_add(block * 4), endian, value);
        }
    }
}

/// ARGB (D3DCOLOR) -> RGBA bytes in memory order (for the swapchain upload).
pub fn argb_to_rgba(v: u32) -> [u8; 4] {
    [(v >> 16) as u8, (v >> 8) as u8, v as u8, (v >> 24) as u8]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiled_offsets() {
        // At 4 bytes per block, texels go in 4x2 groups: x 0-3 of row 0,
        // then x 0-3 of row 1.
        assert_eq!(tiled_offset_2d(0, 0, 64, 2), 0);
        assert_eq!(tiled_offset_2d(1, 0, 64, 2), 1);
        assert_eq!(tiled_offset_2d(3, 0, 64, 2), 3);
        assert_eq!(tiled_offset_2d(4, 0, 64, 2), 8); // 4x2 groups at 32 bpp
        assert_eq!(tiled_offset_2d(7, 0, 64, 2), 11);
        assert_eq!(tiled_offset_2d(0, 1, 64, 2), 4);
        // Every texel of a 128x64 surface maps to a distinct block within it.
        let mut seen = std::collections::HashSet::new();
        for y in 0..64 {
            for x in 0..128 {
                let o = tiled_offset_2d(x, y, 128, 2);
                assert!(o < 128 * 64, "{x},{y} -> {o}");
                assert!(seen.insert(o), "{x},{y} collides");
            }
        }
    }

    #[test]
    fn swaps() {
        assert_eq!(gpu_swap(0x11223344, 0), 0x11223344);
        assert_eq!(gpu_swap(0x11223344, 1), 0x22114433);
        assert_eq!(gpu_swap(0x11223344, 2), 0x44332211);
        assert_eq!(gpu_swap(0x11223344, 3), 0x33441122);
        for e in 0..4 {
            assert_eq!(gpu_swap(gpu_swap(0xDEADBEEF, e), e), 0xDEADBEEF);
        }
    }

    #[test]
    fn fill_then_untile() {
        crate::memory::init().unwrap();
        let p = crate::heap::physical().alloc(64 * 32 * 4, 0x1000);
        fill_32bpp(p, 40, 32, 64, true, 2, 0xFF336699);
        let img = untile_32bpp(p, 40, 32, 64, true, 2);
        assert!(img.iter().all(|&v| v == 0xFF336699));
        // 8-in-32: the CPU sees the value big-endian.
        assert_eq!(unsafe { crate::memory::ld32(p) }, 0xFF336699);
        crate::heap::physical().free(p);
    }
}
