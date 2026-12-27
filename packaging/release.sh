#!/usr/bin/env bash
# Clean-environment one-command release builder for all four X-Bridge deliverables:
#   1. X-Bridge-<ver>-preview-linux-glibc2.28-x64.tar.gz
#   2. X-Bridge-<ver>-preview-windows-x64.zip
#   3. xbridge_<ver>.preview-1_amd64.deb     (control Version: <ver>~preview-1)
#   4. xbridge-<ver>.preview-1.el8.x86_64.rpm (RPM EVR: <ver>~preview-1.el8)
# Plus a unified 4-entry SHA256SUMS matching the exact GitHub Release filenames.
#
# Always stages into a brand-new empty directory so stale artifacts in dist/
# are never reused. Validates every archive, .deb, .rpm, and checksum before
# replacing dist/.
set -euo pipefail
umask 022
export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"
cd "$(dirname "$0")/.."

OUT_DIR="$PWD/dist"
FULL="${FULL:-0}"
SKIP_BUILD=0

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
        --skip-build)
            SKIP_BUILD=1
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

VERSION="$(python3 -c 'import tomllib; print(tomllib.load(open("Cargo.toml","rb"))["workspace"]["package"]["version"])')"
if [[ -z "$VERSION" ]]; then
    echo "could not resolve version from Cargo.toml" >&2
    exit 1
fi

COMPAT_BIN="$PWD/build/compat/bin"
WIN_TARGET_DIR="$PWD/build/package-target"
WIN_BIN="$WIN_TARGET_DIR/x86_64-pc-windows-gnu/release"

if [[ "$SKIP_BUILD" -eq 0 ]]; then
    # 1. Fresh universal glibc 2.28 Linux binaries (Xvfb + xb-server/client/pam-auth/replay).
    bash packaging/build_compat.sh

    # 2. Fresh stripped Windows x64 binaries with remapped build paths.
    CARGO_TARGET_DIR="$WIN_TARGET_DIR" \
    CARGO_PROFILE_RELEASE_STRIP=symbols \
    CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-4}" \
    RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$PWD=/src/xbridge --remap-path-prefix=$HOME=/builder" \
    cargo build --locked --release --target x86_64-pc-windows-gnu -p xb-client -p xb-replay
fi

for bin in Xvfb xb-server xb-client xb-pam-auth xb-replay; do
    [[ -f "$COMPAT_BIN/$bin" ]] || { echo "missing compat binary: $COMPAT_BIN/$bin" >&2; exit 1; }
done
for exe in xb-client.exe xb-replay.exe xb-viewer.exe; do
    [[ -f "$WIN_BIN/$exe" ]] || { echo "missing Windows binary: $WIN_BIN/$exe" >&2; exit 1; }
done

STAGE="$(mktemp -d "${TMPDIR:-/tmp}/xbridge-release.XXXXXXXX")"
trap 'rm -rf "$STAGE"' EXIT

# 3. Build all four deliverables into the empty staging directory.
python3 packaging/bundle.py \
    --compat \
    --bin-dir "$COMPAT_BIN" \
    --win-dir "$WIN_BIN" \
    --out-dir "$STAGE"

TAR_NAME="X-Bridge-${VERSION}-preview-linux-glibc2.28-x64.tar.gz"
WIN_NAME="X-Bridge-${VERSION}-preview-windows-x64.zip"
DEB_NAME="xbridge_${VERSION}.preview-1_amd64.deb"
RPM_NAME="xbridge-${VERSION}.preview-1.el8.x86_64.rpm"

python3 packaging/deb.py --compat --linux-tar "$STAGE/$TAR_NAME" --out-dir "$STAGE"
python3 packaging/rpm.py --compat --linux-tar "$STAGE/$TAR_NAME" --out-dir "$STAGE"
[[ -f "$STAGE/$DEB_NAME" ]] || { echo "expected $STAGE/$DEB_NAME" >&2; exit 1; }
[[ -f "$STAGE/$RPM_NAME" ]] || { echo "expected $STAGE/$RPM_NAME" >&2; exit 1; }

# 4. Write and verify unified 4-entry SHA256SUMS matching exact asset filenames.
(
    cd "$STAGE"
    sha256sum "$TAR_NAME" "$WIN_NAME" "$DEB_NAME" "$RPM_NAME" > SHA256SUMS
    sha256sum -c SHA256SUMS
)

# 5. Validate RPM structure and run packaged smoke/integration checks against staging dir.
python3 packaging/rpm.py --verify "$STAGE/$RPM_NAME"
PACKAGED_ARGS=(--dist "$STAGE")
if [[ "$FULL" -eq 1 ]]; then
    PACKAGED_ARGS+=(--full)
fi
python3 tests/packaged.py "${PACKAGED_ARGS[@]}"

# 6. Publish atomically into OUT_DIR without leaving stale previous preview packages.
mkdir -p "$OUT_DIR"
rm -f \
    "$OUT_DIR"/X-Bridge-*-preview-*.tar.gz \
    "$OUT_DIR"/X-Bridge-*-preview-*.zip \
    "$OUT_DIR"/xbridge_*.deb \
    "$OUT_DIR"/xbridge-*.rpm \
    "$OUT_DIR"/SHA256SUMS \
    "$OUT_DIR"/SHA256SUMS.linux
for f in "$TAR_NAME" "$WIN_NAME" "$DEB_NAME" "$RPM_NAME" SHA256SUMS; do
    mv "$STAGE/$f" "$OUT_DIR/$f"
done
(cd "$OUT_DIR" && sha256sum -c SHA256SUMS)
echo "Released clean 4-package set (${VERSION}-preview) into $OUT_DIR"
