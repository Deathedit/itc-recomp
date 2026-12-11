//! Guest Direct3D objects: field offsets and decoded views. All offsets are
//! checked against the game's code (XDK 2.0.3215).

use crate::memory::{ld32, readable};

/// D3DDevice: the current colour targets (GetRenderTarget, 822A3998) and the
/// depth/stencil surface (GetDepthStencilSurface, 822A39E0).
pub const DEVICE_RENDER_TARGETS: u32 = 0x2F98;
pub const DEVICE_DEPTH_STENCIL: u32 = 0x2FA8;

/// D3DRESOURCE common fields.
pub const RESOURCE_COMMON: u32 = 0x00;
/// D3DSurface (an EDRAM surface): GPU_SURFACEINFO, GPU_COLORINFO or
/// GPU_DEPTHINFO, the size word, the D3DFORMAT.
pub const SURFACE_INFO: u32 = 0x18;
pub const SURFACE_COLOR_DEPTH_INFO: u32 = 0x1C;
pub const SURFACE_SIZE: u32 = 0x24;
pub const SURFACE_FORMAT: u32 = 0x28;
/// D3DBaseTexture: the six-word fetch constant.
pub const TEXTURE_FETCH: u32 = 0x1C;

pub fn word(addr: u32) -> Option<u32> {
    readable(addr).then(|| unsafe { ld32(addr) })
}

/// An EDRAM surface (a render target or depth buffer).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Surface {
    pub addr: u32,
    /// RB_SURFACE_INFO (pitch, MSAA).
    pub info: u32,
    /// RB_COLOR_INFO or RB_DEPTH_INFO (EDRAM base, format).
    pub target: u32,
    pub size: u32,
    pub format: u32,
}

impl Surface {
    pub fn read(addr: u32) -> Option<Surface> {
        if addr == 0 {
            return None;
        }
        Some(Surface {
            addr,
            info: word(addr + SURFACE_INFO)?,
            target: word(addr + SURFACE_COLOR_DEPTH_INFO)?,
            size: word(addr + SURFACE_SIZE)?,
            format: word(addr + SURFACE_FORMAT)?,
        })
    }

    pub fn pitch(&self) -> u32 {
        self.info & 0x3FFF
    }

    /// 0 = 1x, 1 = 2x, 2 = 4x.
    pub fn msaa(&self) -> u32 {
        self.info >> 16 & 3
    }

    /// The first EDRAM tile.
    pub fn edram_base(&self) -> u32 {
        self.target & 0xFFF
    }
}

impl std::fmt::Display for Surface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "surface {:08X} (edram {:#05x}, pitch {}, {}x, target {:08X}, size {:08X}, format {:08X})",
            self.addr,
            self.edram_base(),
            self.pitch(),
            1 << self.msaa(),
            self.target,
            self.size,
            self.format
        )
    }
}

/// The four colour targets and the depth/stencil surface bound on a device.
pub fn bound_targets(device: u32) -> ([Option<Surface>; 4], Option<Surface>) {
    let at = |off: u32| word(device + off).and_then(Surface::read);
    (std::array::from_fn(|i| at(DEVICE_RENDER_TARGETS + 4 * i as u32)), at(DEVICE_DEPTH_STENCIL))
}

/// A texture's fetch constant.
pub fn texture_fetch(texture: u32) -> Option<[u32; 6]> {
    if texture == 0 || !readable(texture + TEXTURE_FETCH) || !readable(texture + TEXTURE_FETCH + 20) {
        return None;
    }
    Some(std::array::from_fn(|i| unsafe { ld32(texture + TEXTURE_FETCH + 4 * i as u32) }))
}
