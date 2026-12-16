#!/usr/bin/env bash
# The portable Linux build: compiled in Valve's Steam Linux Runtime 3.0
# (sniper) SDK, so it runs on any distro with glibc 2.31 or newer, with or
# without Steam. From the repository, with generated/ in place:
#
#   nix-shell -p podman --run scripts/steamrt/build.sh     # NixOS
#   scripts/steamrt/build.sh                               # podman installed
#
# Writes build/steamrt/dist: itc, itc-shaderpack and, if game/ is there, the
# shader pack (user/shaders.pack). The SDK image (3.9 GB) goes
# to podman's own storage; Rust and cargo's downloads to build/steamrt/home.
set -euo pipefail

# The sniper SDK of 2026-11 (update: the digest of sniper/sdk:latest).
image=registry.gitlab.steamos.cloud/steamrt/sniper/sdk@sha256:ee829e4437aa6470b1c094ce52b99f4723ac4b32ccd0c8e13e8750a9949d728c

if [[ ${1:-} != --inside ]]; then
    root=$(cd "$(dirname "$0")/../.." && pwd)
    out=$root/build/steamrt
    [[ -f $root/generated/guest-index/Cargo.toml ]] || { echo "generated/ is missing: run itc-recomp first (docs/notes.md)" >&2; exit 1; }
    mkdir -p "$out/home" "$out/target" "$out/dist"
    if ! podman image exists "$image"; then
        # podman wants a trust policy, which a system without podman installed
        # (nix-shell -p podman) doesn't have. The digest above is the check.
        printf '{"default":[{"type":"insecureAcceptAnything"}]}' >"$out/policy.json"
        podman pull --signature-policy "$out/policy.json" "$image"
    fi
    podman run --rm \
        -v "$root:/src:ro" -v "$out/home:/build-home" -v "$out/target:/target" -v "$out/dist:/dist" \
        "$image" bash /src/scripts/steamrt/build.sh --inside
    echo "the game: $out/dist/itc"
    exit
fi

# In the container. /src is the repository, so no path of this machine ends
# up in the binary.
export RUSTUP_HOME=/build-home/rustup CARGO_HOME=/build-home/cargo CARGO_TARGET_DIR=/target
export PATH=$CARGO_HOME/bin:$PATH
if ! command -v rustup >/dev/null; then
    curl -fsSL https://static.rust-lang.org/rustup/dist/x86_64-unknown-linux-gnu/rustup-init -o /tmp/rustup-init
    chmod +x /tmp/rustup-init
    /tmp/rustup-init -y --no-modify-path --profile minimal --default-toolchain none
fi
cd /src
# The SDK has no lld; Rust brings one (the version of rust-toolchain.toml).
PATH=$(rustc --print sysroot)/lib/rustlib/x86_64-unknown-linux-gnu/bin/gcc-ld:$PATH
# SDL3 compiled in: the SDK's libSDL3.so needs 15 desktop libraries to start
# at all, one built from source opens those it finds.
cargo build --release --locked -p itc-runtime --features bundled-sdl --bin itc
cargo build --release --locked -p itc-tools --bin itc-shaderpack
install /target/release/itc /target/release/itc-shaderpack /dist/

# Nothing but the C library, and no symbol newer than the runtime's 2.31.
needed=$(readelf -d /dist/itc | sed -n 's/.*NEEDED.*\[\(.*\)\]/\1/p' | grep -vE '^(libc|libm|libdl|libpthread|librt|libgcc_s|ld-linux-x86-64)\.so' || true)
[[ -z $needed ]] || { echo "unexpected libraries: $needed" >&2; exit 1; }
echo "built, needs $(readelf -V /dist/itc | grep -oE 'GLIBC_[0-9.]+' | sort -Vu | tail -1)"

# The shader pack, where the game looks for it when started from dist/. The
# tool works in generated/ of the current folder, and /src is read-only.
if [[ -d /src/game/DATA/SHADERS ]]; then
    cd /tmp
    /dist/itc-shaderpack /src/game /dist/user
else
    echo "no game/ in the repository: no shader pack made (later: itc-shaderpack <game dir>)"
fi
