//! The game's Direct3D 9 (statically linked, XDK 2.0.3215) mirrored onto the
//! host: the recompiler routes the calls in `config/hooks.toml` here
//! (`hooks`), `guest` reads D3D's objects out of guest memory. Design and
//! progress: docs/plans/d3d-mirror.md.

pub mod guest;
mod hooks;
pub mod state;
pub mod tiling;
pub mod trace;

/// Whether the renderer relies on what the game's D3D means instead of what
/// the GPU would do (`ITC_D3D_MIRROR=0` turns it off).
pub fn mirror() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        // The unit tests drive the renderer with raw register state.
        let on = !cfg!(test) && std::env::var("ITC_D3D_MIRROR").map_or(true, |v| v != "0");
        tracing::info!("[d3d] mirror {}", if on { "on" } else { "off" });
        on
    })
}

/// Whether D3DDevice_BlockUntilIdle only waits until its commands have been
/// read, not until the GPU has drawn them (`ITC_D3D_FULL_IDLE=1`: as D3D does).
pub fn short_idle() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| mirror() && !std::env::var("ITC_D3D_FULL_IDLE").is_ok_and(|v| v != "0"))
}

/// The game's front buffer height: with the mirror, no render target is
/// shorter (a tiled pass then fits in one image).
pub const SCREEN_ROWS: u32 = 720;
