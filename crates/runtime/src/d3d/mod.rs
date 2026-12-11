//! The game's Direct3D 9 (statically linked, XDK 2.0.3215) mirrored onto the
//! host: the recompiler routes the calls in `config/hooks.toml` here
//! (`hooks`), `guest` reads D3D's objects out of guest memory. Design and
//! progress: docs/plans/d3d-mirror.md.

pub mod guest;
mod hooks;
pub mod trace;
