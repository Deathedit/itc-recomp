//! The recompiler library: instruction semantics (`emit`, `vmx`), functions
//! (`func`), and the output crates (`output`). `itc-recomp` drives it; the
//! semantic tests use `emit` directly.

pub mod emit;
pub mod func;
pub mod locals;
pub mod output;
pub mod vmx;

/// Write `bytes` to `path` only if they differ (so cargo rebuilds only the
/// shards that changed). Returns true if written.
pub fn write_if_changed(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<bool> {
    if std::fs::read(path).is_ok_and(|old| old == bytes) {
        return Ok(false);
    }
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    std::fs::write(path, bytes)?;
    Ok(true)
}

/// The header of every generated shard file.
pub const PRELUDE: &str = "#![allow(warnings)]
#![allow(clippy::all)]
use abi::PpcContext;
use abi::call_indirect;
use abi::cr::*;
use abi::fpu::*;
use abi::int::*;
use abi::mem::*;
use abi::vmx::*;
";
