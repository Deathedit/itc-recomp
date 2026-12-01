# itc-recomp

A static recompilation of Import Tuner Challenge (Xbox 360) written entirely in Rust:
XEX loader, PowerPC→Rust recompiler and a native runtime (kernel/XAM, threads, GPU via Vulkan/ash).
No game data is included; put your own copy's files in `game/`.

```
nix-shell
cargo run --release -p itc-tools --bin itc-dump -- game/default.xex
```
See `docs/plans/abi.md`, `docs/notes.md`, `docs/roadmap.md`.
