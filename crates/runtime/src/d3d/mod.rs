//! The game's Direct3D 9 (statically linked, XDK 2.0.3215) and the host: the
//! recompiler routes the calls in `config/hooks.toml` here (`hooks`), which
//! hand what they draw to the renderer as records (`direct`). `guest` reads
//! D3D's objects out of guest memory. Design: docs/plans/d3d-mirror.md.

mod clear;
pub mod submit;
pub mod direct;
pub mod guest;
mod hooks;
pub mod tiling;
pub mod trace;

/// Whether D3DDevice_BlockUntilIdle only waits until its commands have been
/// read, not until the GPU has drawn them (`ITC_D3D_FULL_IDLE=1`: as D3D does).
pub fn short_idle() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| !std::env::var("ITC_D3D_FULL_IDLE").is_ok_and(|v| v != "0"))
}

/// The game's front buffer height: no render target is shorter (a tiled pass then fits in one image).
pub const SCREEN_ROWS: u32 = 720;

/// The tallest surface the game created for each EDRAM placement (pitch,
/// MSAA, base): a render target is sized by it, not by the EDRAM rows below
/// its base (up to 4096).
static SURFACE_ROWS: std::sync::Mutex<Option<std::collections::HashMap<(u32, u32, u32), u32>>> = std::sync::Mutex::new(None);
/// Bumped when a placement's tallest surface grows.
pub static SURFACE_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// A surface of `rows` rows at this placement was created.
pub fn surface_created(pitch: u32, msaa: u32, base: u32, rows: u32) {
    let mut t = SURFACE_ROWS.lock().unwrap();
    let e = t.get_or_insert_with(Default::default).entry((pitch, msaa, base)).or_insert(0);
    if rows > *e {
        *e = rows;
        SURFACE_GEN.fetch_add(1, std::sync::atomic::Ordering::Release);
    }
}

/// The tallest surface created at this placement, if any.
pub fn surface_rows(pitch: u32, msaa: u32, base: u32) -> Option<u32> {
    SURFACE_ROWS.lock().unwrap().as_ref()?.get(&(pitch, msaa, base)).copied()
}
