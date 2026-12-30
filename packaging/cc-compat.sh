#!/usr/bin/env bash
# Host headers for X11, Zig's target headers for libc. Never link the
# builder's libcrypto, whose required glibc can be newer than the target.
# Build and home paths are remapped so no builder path reaches the binary.
set -euo pipefail
md=${XB_COMPAT_SYSROOT:?}/usr
src=${XB_SRC_ROOT:-$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)}
glibc=${XB_GLIBC_TARGET:-2.28}
exec zig cc -target "x86_64-linux-gnu.${glibc}" -fno-sanitize=all -Qunused-arguments \
    "-ffile-prefix-map=$src=/src/xbridge" "-ffile-prefix-map=$HOME=/builder" \
    -I"$md/include" -idirafter /usr/include -idirafter /usr/include/x86_64-linux-gnu \
    -L"$md/lib/x86_64-linux-gnu" -L/usr/lib/x86_64-linux-gnu "$@"
