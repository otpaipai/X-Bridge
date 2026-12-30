#!/usr/bin/env bash
# Production glibc 2.28 Linux builder (Ubuntu 20.04+/Debian 10+/RHEL 8+/Rocky/Alma/SLES 15)
# and dedicated RHEL 7.9 glibc 2.17 builder (`--el7`).
# Builds the patched Xvfb plus xb-server, xb-client, xb-pam-auth and xb-replay
# into build/compat/bin (or build/compat-el7/bin with --el7). Unprivileged; nothing is installed.
set -euo pipefail
umask 077
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"
cd "$(dirname "$0")/.."
el7=0
if [[ $# -gt 1 ]]; then
    echo "usage: $0 [--el7]" >&2
    exit 2
elif [[ $# -eq 1 ]]; then
    if [[ $1 == --el7 ]]; then
        el7=1
    else
        echo "usage: $0 [--el7]" >&2
        exit 2
    fi
fi
if [[ $el7 -eq 1 ]]; then
    glibc_max=2.17
    xorg_variant=probe-el7
    root="$PWD/build/compat-el7"
else
    glibc_max=2.28
    xorg_variant=probe-compat
    root="$PWD/build/compat"
fi
expected=78fdcf9b240ad5d6f52d6ed780885e494f7381a26e13975c394de5f58239433e
deb=
for candidate in "${LIBMD_DEB:-}" \
    "$PWD/build/el8/md/libmd-dev_1.1.0-2build4_amd64.deb"; do
    if [[ -n $candidate && -f $candidate &&
          $(sha256sum "$candidate" | cut -d' ' -f1) == "$expected" ]]; then
        deb=$candidate
        break
    fi
done
if [[ -z $deb ]]; then
    echo "Provide the pinned libmd-dev 1.1.0-2build4 amd64 deb in LIBMD_DEB ($expected)" >&2
    exit 1
fi
[[ $(zig version) == 0.13.0 ]] || { echo "Use Zig 0.13.0 for the compat build" >&2; exit 1; }
# cargo-zigbuild has no --version of its own; check it through cargo.
cargo zigbuild --help >/dev/null 2>&1 || { echo "cargo-zigbuild is required" >&2; exit 1; }
mkdir -p "$root"/{bin,notices}
export XB_COMPAT_SYSROOT="$root/sysroot" XB_SRC_ROOT="$PWD" XB_GLIBC_TARGET="$glibc_max"
rm -rf "$XB_COMPAT_SYSROOT"
dpkg-deb --extract "$deb" "$XB_COMPAT_SYSROOT"
cp "$XB_COMPAT_SYSROOT/usr/share/doc/libmd-dev/copyright" "$root/notices/libmd.txt"
export ZIG_GLOBAL_CACHE_DIR="$root/cache-global" ZIG_LOCAL_CACHE_DIR="$root/cache-xorg"
export XDG_CACHE_HOME="$root/cache-xdg" CARGO_ZIGBUILD_CACHE_DIR="$root/cache-cargo-zigbuild"
export CARGO_TARGET_DIR="$root/cargo" CARGO_BUILD_JOBS=${JOBS:-2}
export CARGO_PROFILE_RELEASE_STRIP=symbols
export RUSTFLAGS="--remap-path-prefix=$PWD=/src/xbridge --remap-path-prefix=$HOME=/builder"
CC="$PWD/packaging/cc-compat.sh" JOBS="$CARGO_BUILD_JOBS" xserver/build.sh "$xorg_variant"
cp "build/xserver/$xorg_variant/src/COPYING" "$root/notices/Xorg.txt"
install -m 755 "build/xserver/$xorg_variant/Xvfb" "$root/bin/Xvfb"
strip --strip-unneeded "$root/bin/Xvfb"
export ZIG_LOCAL_CACHE_DIR="$root/cache-tools"
# Use the offline registry when it is complete; otherwise let Cargo fetch.
offline=()
if CARGO_NET_OFFLINE=true cargo metadata --locked --offline --format-version 1 \
        --filter-platform x86_64-unknown-linux-gnu >/dev/null 2>&1; then
    offline=(--offline)
    export CARGO_NET_OFFLINE=true
fi
cargo zigbuild --release --locked "${offline[@]}" \
    -p xb-server -p xb-client -p xb-pam-auth -p xb-replay \
    --target "x86_64-unknown-linux-gnu.${glibc_max}"
install -m 755 "$CARGO_TARGET_DIR"/x86_64-unknown-linux-gnu/release/xb-{server,client,pam-auth,replay} "$root/bin/"
cd "$root/bin"
programs=(Xvfb xb-server xb-client xb-pam-auth xb-replay)
for file in "${programs[@]}"; do
    newest=$(readelf --version-info "$file" | sed -n 's/.*Name: GLIBC_\([0-9.]*\) .*/\1/p' | sort -V | tail -1)
    [[ -n "$newest" && $(printf '%s\n%s\n' "$newest" "$glibc_max" | sort -V | tail -1) == "$glibc_max" ]] || {
        echo "Unexpected GLIBC version (${newest:-none}) in $file (limit $glibc_max)" >&2; exit 1;
    }
    echo "$file GLIBC_$newest"
done
if [[ $el7 -eq 1 ]]; then
    allowed='^(libc\.so\.6|libm\.so\.6|libpthread\.so\.0|libdl\.so\.2|ld-linux-x86-64\.so\.2|libpixman-1\.so\.0|libxkbfile\.so\.1|libXfont2\.so\.2|libxshmfence\.so\.1|libXau\.so\.6|libXdmcp\.so\.6|libdrm\.so\.2|libGL\.so\.1)$'
    for file in "${programs[@]}"; do
        bad=$(readelf -d "$file" | sed -n 's/.*(NEEDED).*Shared library: \[\([^]]*\)\].*/\1/p' | grep -Ev "$allowed" || true)
        if [[ -n "$bad" ]]; then
            echo "Unexpected RHEL 7.9 NEEDED library in $file: $bad" >&2
            exit 1
        fi
    done
fi
if readelf -d Xvfb | grep -E 'NEEDED.*lib(md|crypto)\.'; then
    echo "Unexpected dependency on a builder runtime" >&2
    exit 1
fi
for file in "${programs[@]}"; do
    if grep -qF -- "$HOME" "$file"; then
        echo "Builder home path leaked into $file" >&2
        exit 1
    fi
done
./xb-server --version
sha256sum "${programs[@]}" | tee ../SHA256SUMS
