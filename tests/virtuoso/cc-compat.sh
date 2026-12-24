#!/usr/bin/env bash
# Host headers for X11, Zig's target headers for libc. Never link the
# builder's libcrypto, whose required glibc can be newer than the target.
set -euo pipefail
md=${XB_COMPAT_SYSROOT:?}/usr
exec zig cc -target x86_64-linux-gnu.2.28 -fno-sanitize=all -Qunused-arguments \
    -I"$md/include" -idirafter /usr/include -idirafter /usr/include/x86_64-linux-gnu \
    -L"$md/lib/x86_64-linux-gnu" -L/usr/lib/x86_64-linux-gnu "$@"
