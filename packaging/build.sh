#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="$PWD/build/package-target"
export CARGO_PROFILE_RELEASE_STRIP=symbols
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-4}
# Keep machine-local toolchain and Cargo registry paths out of diagnostics.
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$PWD=/src/xbridge --remap-path-prefix=$HOME=/builder"
cargo build --locked --release --workspace
# MinGW's default PE time can outlive a changed epoch in Cargo's cache.
RUSTFLAGS="$RUSTFLAGS -C link-arg=-Wl,--no-insert-timestamp" \
cargo build --locked --release --target x86_64-pc-windows-gnu -p xb-client -p xb-replay
python3 packaging/bundle.py
