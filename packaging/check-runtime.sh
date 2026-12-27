#!/usr/bin/env bash
# Read-only check for the extracted Linux bundle. Do not open a display.
set -eu
cd "$(dirname "$0")"
missing=0
for name in xb-server xb-pam-auth xb-client xb-replay Xvfb; do
    if [[ ! -x $name ]]; then
        echo "missing executable $name" >&2
        missing=1
        continue
    fi
    # Inspect only this bundle's own binaries.
    if ! libraries=$(ldd "./$name" 2>&1) || grep -q 'not found' <<<"$libraries"; then
        printf '%s\n' "$name" "$libraries" >&2
        missing=1
    fi
done
for program in dbus-run-session xkbcomp; do
    if ! command -v "$program" >/dev/null; then
        echo "missing $program" >&2
        missing=1
    fi
done
# Both shipped Xvfb builds use these rules before starting any desktop.
if [[ ! -r /usr/share/X11/xkb/rules/evdev ]]; then
    echo "missing XKB keyboard data: install xkb-data or xkeyboard-config" >&2
    missing=1
fi

# Desktop selection is per session. An administrator may supply an arbitrary
# xstartup script or an Xsession, so only shared dependencies are mandatory.
xfce_missing=()
if ! command -v xfce4-session >/dev/null && ! command -v startxfce4 >/dev/null; then
    xfce_missing+=(xfce4-session)
fi
for program in xfwm4 xfsettingsd xfce4-panel xfdesktop Thunar; do
    if ! command -v "$program" >/dev/null; then
        xfce_missing+=("$program")
    fi
done
if (( ${#xfce_missing[@]} )); then
    echo "optional XFCE components missing: ${xfce_missing[*]}"
fi
if ! command -v xterm >/dev/null; then
    echo "optional --desktop xterm requires xterm"
fi
if ! command -v xfwm4 >/dev/null || { ! command -v xfce4-terminal >/dev/null && ! command -v xterm >/dev/null; }; then
    echo "optional light-eda requires xfwm4 and either xfce4-terminal or xterm"
fi
if [[ ! -r /usr/share/fonts/X11/misc/6x13.pcf.gz ]]; then
    echo "check that X11 fixed fonts are available (xfonts-base)"
fi
if [[ ! -r /usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc ]]; then
    echo "optional Chinese text support: check CJK font coverage"
fi
if [[ ! -x /usr/bin/fcitx5 || ! -r /usr/share/fcitx5/inputmethod/pinyin.conf ]]; then
    echo "optional --pinyin requires fcitx5 and fcitx5-pinyin"
fi
if [[ ! -x /usr/bin/openssl ]] || ! /usr/bin/openssl version | grep -q '^OpenSSL 3\.'; then
    echo "optional init-tls requires OpenSSL 3 at /usr/bin/openssl"
fi
if [[ -d /dev/shm ]]; then
    shm_avail_mib=$(df -Pm /dev/shm 2>/dev/null | awk 'NR==2 {print $4}')
    if [[ -n ${shm_avail_mib:-} && $shm_avail_mib -lt 256 ]]; then
        echo "warning: /dev/shm has only ${shm_avail_mib} MiB free; multi-session 4K desktops recommend >= 1024 MiB"
    fi
fi
if [[ -r /sys/devices/system/node/online ]] && grep -qE '[-,]' /sys/devices/system/node/online; then
    if [[ ! -x /usr/bin/numactl ]]; then
        echo "multi-socket NUMA host detected: install numactl for automatic per-session socket affinity"
    fi
fi
if [[ $missing == 0 ]]; then
    ./xb-server --version
    echo "basic runtime check passed. Check the selected desktop separately. No services or sessions were started."
fi
exit "$missing"
