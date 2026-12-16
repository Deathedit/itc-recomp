# itc-recomp

A static recompilation of Import Tuner Challenge (Xbox 360) written entirely in Rust:
XEX loader, PowerPC→Rust recompiler and a native runtime (kernel/XAM, threads, GPU via Vulkan/ash).
No game data is included; put your own copy's files in `game/`.

```
nix-shell
cargo run --release -p itc-tools --bin itc-dump -- game/default.xex
```
See `docs/plans/abi.md`, `docs/notes.md`, `docs/roadmap.md`.

## Portable Linux build
`nix-shell -p podman --run scripts/steamrt/build.sh` (or just the script where podman is installed) builds in
Valve's Steam Linux Runtime 3.0 SDK and writes `build/steamrt/dist/itc`: one file for any x86-64 distro with
glibc 2.31 or newer, with or without Steam. With `game/` in the repository it also makes the shader pack,
`user/shaders.pack` beside it. It needs a CPU with AVX2 and a Vulkan driver. Run it from the folder that holds
`game/`; saves and settings go to `user/` there. See `docs/notes.md`, "Portable Linux build".
