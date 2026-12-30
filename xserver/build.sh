#!/usr/bin/env bash
# Build two isolated variants of exactly the same distro source. Never install.
set -euo pipefail
cd "$(dirname "$0")/.."
archive=${XORG_ARCHIVE:-/usr/src/xorg-server.tar.xz}
expected=a0602215e7127fa327fc58507df73e4e3ebc3b4747f19028db6b842c1b78e770
actual=$(sha256sum "$archive" | cut -d' ' -f1)
if [[ $actual != "$expected" ]]; then
    echo "Expected Ubuntu xorg-server-source 2:21.1.22-1ubuntu1.3 ($expected), found $actual" >&2
    exit 1
fi
export CC=${CC:-/usr/bin/gcc} CCACHE_DISABLE=1
opts=(--wrap-mode=nodownload --buildtype=release
    -Dxorg=false -Dxnest=false -Dxvfb=true -Dglx=true -Dglamor=false
    -Dudev=false -Dudev_kms=false -Dsecure-rpc=false -Dxdmcp=false
    -Ddrm=true -Ddri1=true -Ddri2=true -Ddri3=true
    -Ddocs=false -Ddevel-docs=false -Ddocs-pdf=false
    -Dsystemd_logind=false -Dxselinux=false -Dxcsecurity=true -Dmitshm=true)
variant=${1:-both}
case "$variant" in
    stock|probe) variants=("$variant");;
    both) variants=(stock probe);;
    probe-compat|probe-el7)
        : "${XB_COMPAT_SYSROOT:?use packaging/build_compat.sh for the compatibility probe}"
        opts+=(-Dsha1=libmd)
        variants=("$variant");;
    *) echo "usage: $0 [stock|probe|both|probe-compat|probe-el7]" >&2; exit 2;;
esac
for v in "${variants[@]}"; do
    root=build/xserver/$v
    mkdir -p "$root"
    src=$root/src
    out=$root/out
    if [[ ! -d "$src" ]]; then
        tmp=$(mktemp -d "$root"/source.XXXXXXXX)
        tar -xf "$archive" --strip-components=1 -C "$tmp"
        mv -T "$tmp" "$src"
    fi
    if [[ "$v" == probe || "$v" == probe-compat || "$v" == probe-el7 ]]; then
        if ! cmp -s xserver/hooks.patch "$root/patch.applied"; then
            # Regenerate only the locally patched sources from the pinned archive.
            tar -xf "$archive" --strip-components=1 -C "$src"
            patch --batch -d "$src" -p1 --fuzz=0 < xserver/hooks.patch
            cp xserver/hooks.patch "$root/patch.applied"
        fi
        for f in xserver/xb_abi_limits.h xserver/xb_capture.{c,h}; do
            dest="$src/include/${f##*/}"
            cmp -s "$f" "$dest" || cp "$f" "$dest"
        done
    fi
    if [[ ! -f "$out/build.ninja" ]]; then
        meson setup "$out" "$src" "${opts[@]}" > "$root/setup.log" || {
            tail -50 "$root/setup.log" >&2; exit 1;
        }
    fi
    ninja -j "${JOBS:-4}" -C "$out" hw/vfb/Xvfb > "$root/build.log" || {
        tail -50 "$root/build.log" >&2; exit 1;
    }
    ln -sfn out/hw/vfb/Xvfb "$root/Xvfb"
    sha256sum "$root/Xvfb"
done
