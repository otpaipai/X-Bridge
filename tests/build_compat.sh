#!/usr/bin/env bash
# Offline, unprivileged lab build. These executables are separate from
# the Ubuntu preview and from builds used by long-running tests.
set -euo pipefail
umask 077
cd "$(dirname "$0")/.."
root="$PWD/build/compat"
deb=${LIBMD_DEB:-$PWD/build/el8/md/libmd-dev_1.1.0-2build4_amd64.deb}
expected=78fdcf9b240ad5d6f52d6ed780885e494f7381a26e13975c394de5f58239433e
if [[ ! -f "$deb" || $(sha256sum "$deb" | cut -d' ' -f1) != "$expected" ]]; then
    echo "Provide the pinned libmd-dev 1.1.0-2build4 amd64 deb in LIBMD_DEB ($expected)" >&2
    exit 1
fi
[[ $(zig version) == 0.13.0 ]] || { echo "Use Zig 0.13.0 for this probe" >&2; exit 1; }
cargo-zigbuild --version
mkdir -p "$root"/{bin,notices}
export XB_COMPAT_SYSROOT="$root/sysroot"
dpkg-deb --extract "$deb" "$XB_COMPAT_SYSROOT"
cp "$XB_COMPAT_SYSROOT/usr/share/doc/libmd-dev/copyright" "$root/notices/libmd.txt"
export ZIG_GLOBAL_CACHE_DIR="$root/cache-global" ZIG_LOCAL_CACHE_DIR="$root/cache-xorg"
export XDG_CACHE_HOME="$root/cache-xdg" CARGO_ZIGBUILD_CACHE_DIR="$root/cache-cargo-zigbuild"
export CARGO_TARGET_DIR="$root/cargo" CARGO_BUILD_JOBS=${JOBS:-2} CARGO_NET_OFFLINE=true
export CARGO_PROFILE_RELEASE_STRIP=symbols
export RUSTFLAGS="--remap-path-prefix=$PWD=/src/xbridge --remap-path-prefix=$HOME=/builder"
CC="$PWD/tests/virtuoso/cc-compat.sh" JOBS="$CARGO_BUILD_JOBS" xserver/build.sh probe-compat
cp build/xserver/probe-compat/src/COPYING "$root/notices/Xorg.txt"
install -m 700 build/xserver/probe-compat/Xvfb "$root/bin/Xvfb"
strip --strip-unneeded "$root/bin/Xvfb"
export ZIG_LOCAL_CACHE_DIR="$root/cache-tools"
cc=(zig cc -target x86_64-linux-gnu.2.28 -std=c11 -O2 -Wall -Wextra -Werror -pthread
    -idirafter /usr/include -idirafter /usr/include/x86_64-linux-gnu -L/usr/lib/x86_64-linux-gnu)
"${cc[@]}" tests/eda_probe.c -lXtst -lXi -lX11 -o "$root/bin/eda_probe"
"${cc[@]}" tests/inspect_x11.c -lXfixes -lX11 -o "$root/bin/inspect_x11"
cargo zigbuild --release --locked --offline -p xb-server -p xb-client --target x86_64-unknown-linux-gnu.2.28
install -m 700 "$CARGO_TARGET_DIR"/x86_64-unknown-linux-gnu/release/xb-{server,client} "$root/bin/"
cd "$root/bin"
for file in Xvfb eda_probe inspect_x11 xb-server xb-client; do
    newest=$(readelf --version-info "$file" | sed -n 's/.*Name: GLIBC_\([0-9.]*\) .*/\1/p' | sort -V | tail -1)
    [[ -n "$newest" ]] && dpkg --compare-versions "$newest" le 2.28 || {
        echo "Unexpected GLIBC version ($newest) in $file" >&2; exit 1;
    }
    echo "$file GLIBC_$newest"
done
if readelf -d Xvfb | grep -E 'NEEDED.*lib(md|crypto)\.'; then
    echo "Unexpected dependency on a builder runtime" >&2
    exit 1
fi
./xb-server --version
sha256sum Xvfb eda_probe inspect_x11 xb-server xb-client | tee ../SHA256SUMS
