//! The game's Direct3D 9 (statically linked, XDK 2.0.3215) mirrored onto the
//! host: the recompiler routes the calls in `config/hooks.toml` here
//! (`hooks`), `guest` reads D3D's objects out of guest memory. Design and
//! progress: docs/plans/d3d-mirror.md.

pub mod guest;
mod hooks;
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

/// Whether D3DDevice_BlockUntilIdle returns without waiting for the GPU
/// (experiment, `ITC_D3D_NO_IDLE=1`).
pub fn skip_idle() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| mirror() && std::env::var("ITC_D3D_NO_IDLE").is_ok_and(|v| v != "0"))
}
