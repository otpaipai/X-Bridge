#!/usr/bin/env bash
# Clean-environment one-command release builder for all six X-Bridge deliverables:
#   1. X-Bridge-<ver>-preview-linux-glibc2.28-x64.tar.gz
#   2. X-Bridge-<ver>-preview-linux-rhel7.9-x64.tar.gz
#   3. X-Bridge-<ver>-preview-windows-x64.zip
#   4. xbridge_<ver>.preview-1_amd64.deb       (control Version: <ver>~preview-1)
#   5. xbridge-<ver>.preview-1.el8.x86_64.rpm  (RPM EVR: <ver>~preview-1.el8)
#   6. xbridge-<ver>.preview-1.el7_9.x86_64.rpm (RPM EVR: <ver>~preview-1.el7_9)
# Plus a unified 6-entry SHA256SUMS matching the exact GitHub Release filenames.
#
# Always builds fresh binaries, stages into a brand-new empty directory on the
# output filesystem, validates every archive, .deb, .rpm, and checksum, and then
# replaces only this version's seven files (SHA256SUMS last) via os.replace().
# Previous versions and unrelated files in OUT_DIR are preserved untouched.
set -euo pipefail
umask 022
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"
cd "$(dirname "$0")/.."

OUT_DIR="$PWD/dist"
FULL="${FULL:-0}"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --out-dir)
            OUT_DIR="$2"
            shift 2
            ;;
        --full)
            FULL=1
            shift
            ;;
        -h|--help)
            sed -n '2,12p' "$0"
            exit 0
            ;;
        *)
            echo "unknown option: $1" >&2
            exit 2
            ;;
    esac
done

# Freeze one timestamp before compiling either target, including archive-only
# builds with no Git metadata. Both BUILD.txt files record it for reproduction.
metadata="$(cd packaging && python3 -B -c 'import deb; print(deb.VERSION, deb.source_date_epoch())')"
read -r VERSION SOURCE_DATE_EPOCH <<< "$metadata"
export SOURCE_DATE_EPOCH
echo "X-Bridge $VERSION SOURCE_DATE_EPOCH=$SOURCE_DATE_EPOCH"

COMPAT_BIN="$PWD/build/compat/bin"
EL7_COMPAT_BIN="$PWD/build/compat-el7/bin"
WIN_TARGET_DIR="$PWD/build/package-target"
WIN_BIN="$WIN_TARGET_DIR/x86_64-pc-windows-gnu/release"

# Wine uses a separate stock X server for its local display. Build the
# test fixtures here as well so direct invocation also works in a fresh tree.
xserver/build.sh stock
if [[ "$FULL" -eq 1 ]]; then
    make package-tools-full
else
    make package-tools
fi

# 1. Fresh universal glibc 2.28 Linux binaries + dedicated RHEL 7.9 glibc 2.17 binaries.
bash packaging/build_compat.sh
bash packaging/build_compat.sh --el7

# 2. Keep the build epoch in BUILD.txt. Cargo can reuse a Windows binary
# after the epoch changes, so MinGW must not embed the previous timestamp.
CARGO_TARGET_DIR="$WIN_TARGET_DIR" \
CARGO_PROFILE_RELEASE_STRIP=symbols \
CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}" \
RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$PWD=/src/xbridge --remap-path-prefix=$HOME=/builder -C link-arg=-Wl,--no-insert-timestamp" \
cargo build --locked --release --target x86_64-pc-windows-gnu -p xb-client -p xb-replay

for bin in Xvfb xb-server xb-client xb-pam-auth xb-replay; do
    [[ -f "$COMPAT_BIN/$bin" ]] || { echo "missing compat binary: $COMPAT_BIN/$bin" >&2; exit 1; }
    [[ -f "$EL7_COMPAT_BIN/$bin" ]] || { echo "missing EL7 compat binary: $EL7_COMPAT_BIN/$bin" >&2; exit 1; }
done
for exe in xb-client.exe xb-replay.exe xb-viewer.exe; do
    [[ -f "$WIN_BIN/$exe" ]] || { echo "missing Windows binary: $WIN_BIN/$exe" >&2; exit 1; }
done

mkdir -p "$OUT_DIR"
STAGE="$(mktemp -d "$OUT_DIR/.xbridge-release.XXXXXXXX")"
trap 'rm -rf "$STAGE"' EXIT

# 3. Build all six deliverables into the empty staging directory.
python3 packaging/bundle.py \
    --compat \
    --bin-dir "$COMPAT_BIN" \
    --win-dir "$WIN_BIN" \
    --out-dir "$STAGE"
python3 packaging/bundle.py \
    --el7 \
    --linux-only \
    --bin-dir "$EL7_COMPAT_BIN" \
    --out-dir "$STAGE"

TAR_NAME="X-Bridge-${VERSION}-preview-linux-glibc2.28-x64.tar.gz"
EL7_TAR_NAME="X-Bridge-${VERSION}-preview-linux-rhel7.9-x64.tar.gz"
WIN_NAME="X-Bridge-${VERSION}-preview-windows-x64.zip"
DEB_NAME="xbridge_${VERSION}.preview-1_amd64.deb"
RPM_NAME="$(cd packaging && python3 -B -c 'import rpm; print(rpm.RPM_NAME)')"
EL7_RPM_NAME="$(cd packaging && python3 -B -c 'import rpm; print(rpm.RPM_NAME_EL7)')"

python3 packaging/deb.py --compat --linux-tar "$STAGE/$TAR_NAME" --out-dir "$STAGE"
python3 packaging/rpm.py --compat --linux-tar "$STAGE/$TAR_NAME" --out-dir "$STAGE"
python3 packaging/rpm.py --el7 --linux-tar "$STAGE/$EL7_TAR_NAME" --out-dir "$STAGE"
[[ -f "$STAGE/$DEB_NAME" ]] || { echo "expected $STAGE/$DEB_NAME" >&2; exit 1; }
[[ -f "$STAGE/$RPM_NAME" ]] || { echo "expected $STAGE/$RPM_NAME" >&2; exit 1; }
[[ -f "$STAGE/$EL7_RPM_NAME" ]] || { echo "expected $STAGE/$EL7_RPM_NAME" >&2; exit 1; }

# 4. Write and verify unified 6-entry SHA256SUMS matching exact asset filenames.
(
    cd "$STAGE"
    sha256sum "$TAR_NAME" "$EL7_TAR_NAME" "$WIN_NAME" "$DEB_NAME" "$RPM_NAME" "$EL7_RPM_NAME" > SHA256SUMS
    sha256sum -c SHA256SUMS
)

# 5. Validate RPM structures and run packaged smoke/integration checks against staging dir.
python3 packaging/rpm.py --verify "$STAGE/$RPM_NAME"
python3 packaging/rpm.py --verify "$STAGE/$EL7_RPM_NAME"
PACKAGED_ARGS=(--dist "$STAGE")
if [[ "$FULL" -eq 1 ]]; then
    PACKAGED_ARGS+=(--full)
fi
python3 tests/packaged.py "${PACKAGED_ARGS[@]}"

# 6. Replace only this version's seven files in OUT_DIR (SHA256SUMS last).
python3 - "$STAGE" "$OUT_DIR" "$TAR_NAME" "$EL7_TAR_NAME" "$WIN_NAME" "$DEB_NAME" "$RPM_NAME" "$EL7_RPM_NAME" <<'PY'
import os
from pathlib import Path
import sys

stage = Path(sys.argv[1])
out_dir = Path(sys.argv[2])
for name in (*sys.argv[3:], 'SHA256SUMS'):
    os.replace(stage / name, out_dir / name)
PY
(cd "$OUT_DIR" && sha256sum -c SHA256SUMS)
echo "Released clean 6-package set (${VERSION}-preview) into $OUT_DIR"
