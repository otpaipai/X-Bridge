#!/usr/bin/env bash
set -eu
cd "$(dirname "$0")/.."
missing=0
all=0
case "${1:-}" in
    --all) all=1 ;;
    '') ;;
    *) echo 'usage: tests/preflight.sh [--all]' >&2; exit 2 ;;
esac
for cmd in cc make meson ninja pkg-config tar patch sha256sum python3 xauth xdpyinfo rustc cargo; do
    if ! command -v "$cmd"; then
        echo "missing $cmd" >&2
        missing=1
    fi
done
for pkg in x11 xext xcb xrender xfixes xtst xi xdamage xproto xtrans pixman-1 xfont2 xkbfile xkbcomp fontutil xshmfence libdrm dri gl xau openssl freetype2; do
    if ! pkg-config --exists "$pkg"; then
        echo "missing pkg-config package $pkg" >&2
        missing=1
    else
        printf '%s %s\n' "$pkg" "$(pkg-config --modversion "$pkg")"
    fi
done
archive=${XORG_ARCHIVE:-/usr/src/xorg-server.tar.xz}
if [[ ! -r "$archive" ]]; then
    echo "missing xorg-server-source $archive" >&2
    missing=1
else
    echo "a0602215e7127fa327fc58507df73e4e3ebc3b4747f19028db6b842c1b78e770  $archive" | sha256sum -c - || missing=1
fi
python3 -c 'import ctypes, hashlib, os; ctypes.CDLL("libatomic.so.1"); assert os.memfd_create and hashlib.file_digest'
head -n 1 /etc/os-release
uname -m
cc --version | head -n 1
meson --version
ninja --version
rustc --version
cargo --version
for opt in ssh sshd ssh-keygen openssl dbus-run-session xfce4-session xfce4-session-logout xfwm4 \
    xfsettingsd xfce4-panel xfdesktop xterm thunar mousepad xwininfo xprop xclip xrandr \
    fcitx5 fcitx5-remote x86_64-w64-mingw32-gcc wine64 cargo-clippy rustfmt; do
    if ! command -v "$opt"; then
        echo "integration: missing $opt" >&2
        if [[ $all == 1 ]]; then missing=1; fi
    fi
done
for path in /usr/share/fcitx5/inputmethod/pinyin.conf \
            /usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc \
            /usr/share/fonts/X11/misc/6x13.pcf.gz \
            /usr/lib/x86_64-linux-gnu/wine/wineserver; do
    if [[ ! -r $path ]]; then
        echo "integration: missing $path" >&2
        if [[ $all == 1 ]]; then missing=1; fi
    fi
done
if ! compgen -G "$(rustc --print target-libdir --target x86_64-pc-windows-gnu)/libstd-*.rlib" >/dev/null; then
    echo "integration: missing Windows Rust target" >&2
    if [[ $all == 1 ]]; then missing=1; fi
fi
command -v virtuoso || echo "business validation only: virtuoso not on PATH"
if command -v rustup >/dev/null; then rustup target list --installed; fi
exit "$missing"
