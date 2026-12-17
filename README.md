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

## Windows build
Needs Windows 10 1803 or newer, a CPU with AVX2 and a Vulkan 1.3 driver. Install:
- Visual Studio Build Tools 2022 with "Desktop development with C++", including the Windows SDK and "C++ CMake
  tools for Windows" (they build SDL3);
- [rustup](https://rustup.rs). It picks up the version in `rust-toolchain.toml` by itself.

Clone with `git clone -c core.autocrlf=false <url>` and put your game files in `game\`. Then, in "Developer
PowerShell for VS 2022" in the repository:
```
# Once: an empty crate, so cargo can load the workspace before the guest code exists.
New-Item -ItemType Directory -Force generated\guest-index\src
"[package]`nname = `"guest-index`"`nversion = `"0.1.0`"`nedition = `"2024`"`n" | Set-Content -Encoding ascii generated\guest-index\Cargo.toml
New-Item generated\guest-index\src\lib.rs
cargo build --release -p itc-recomp
target\release\itc-recomp config\itc.toml

cargo build --release --features itc-runtime/bundled-sdl
target\release\itc-shaderpack game
target\release\itc game
```
SDL3 is built in, so `itc.exe` needs no DLL beside it. It has the game's icon, taken from `game\default.xex` when
it's built, and no console window: started from a terminal it prints there (PowerShell gives the prompt back at once;
the log is in `itc.log`), and errors at startup show in a message box. Started without a game folder, as from
Explorer, it runs from the nearest folder above it that has `game\default.xex`, so `target\release\itc.exe` finds
the repository. The first cargo run warns that the `guest-NN` profiles match
no packages; that goes away. Don't set `RUSTFLAGS`: it replaces the flags in `.cargo/config.toml`, and the game
breaks without them. See `docs/plans/windows.md`.
