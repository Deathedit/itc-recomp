# Development shell for the native Linux build on NixOS, modelled on
# mxvsatvalive's shell.nix.
#
#   nix-shell
#   cargo run --release -p itc-tools --bin itc-dump -- game/default.xex
#   cargo run --release -p itc-recomp -- config/itc.toml    # writes generated/
#   cargo run --release -p itc-runtime -- game              # the game
#
# Rust comes from rustup (rust-toolchain.toml pins the version, ~/.rustup holds
# it). Clang is the linker driver with lld (.cargo/config.toml). SDL3 and ash
# open the window, audio, input and Vulkan libraries at run time by name,
# which NixOS only finds on LD_LIBRARY_PATH: the shell sets it, with
# /run/opengl-driver/lib for the GPU driver (hardware.graphics.enable).
{ pkgs ? import <nixpkgs> { } }:

let
  llvm = pkgs.llvmPackages_latest;

  # The X11 libraries by their new top-level names (libx11, ...), or by the
  # deprecated xorg set's on an older nixpkgs.
  x11 = name: old: pkgs.${name} or pkgs.xorg.${old};

  # Opened with dlopen at run time.
  runtimeLibraries = with pkgs; [
    (x11 "libx11" "libX11")
    (x11 "libxext" "libXext")
    (x11 "libxcursor" "libXcursor")
    (x11 "libxi" "libXi")
    (x11 "libxrandr" "libXrandr")
    (x11 "libxfixes" "libXfixes")
    (x11 "libxscrnsaver" "libXScrnSaver")
    (x11 "libxtst" "libXtst")
    (x11 "libxcb" "libxcb")
    wayland
    libxkbcommon
    libdecor
    vulkan-loader
    libpulseaudio
    pipewire
    alsa-lib
    systemd # libudev: pad hotplug
    dbus
    sdl3
  ];
in
(pkgs.mkShell.override { stdenv = llvm.stdenv; }) {
  name = "itc-recomp";

  nativeBuildInputs = with pkgs; [
    rustup
    llvm.lld
    llvm.bintools
    git
    python3
    pkg-config
    spirv-tools # spirv-val/spirv-dis for crates/xenos tests and debugging
  ];

  buildInputs = runtimeLibraries ++ (with pkgs; [
    vulkan-headers
    vulkan-validation-layers
  ]);

  # The generated code is ~1.4M guest instructions; no hardening in it.
  hardeningDisable = [ "all" ];

  shellHook = ''
    export LD_LIBRARY_PATH="${pkgs.lib.makeLibraryPath runtimeLibraries}:/run/opengl-driver/lib''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
    export VK_LAYER_PATH="${pkgs.vulkan-validation-layers}/share/vulkan/explicit_layer.d"
    unset SOURCE_DATE_EPOCH
    echo "itc-recomp: $(rustc --version 2>/dev/null), $(clang --version | head -1)"
  '';
}
