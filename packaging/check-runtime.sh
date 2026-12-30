#!/usr/bin/env bash
# Read-only check for the extracted Linux bundle. Do not open a display.
set -eu
if [[ "${1:-}" == --auth ]]; then
    set -o pipefail
    if (( $# < 2 || $# > 3 )) || [[ -z $2 || $2 == -* || $2 =~ [[:space:][:cntrl:]:/\\] ]]; then
        echo "Usage: sudo ./check-runtime.sh --auth USER [CLIENT_IP]" >&2
        exit 2
    fi
    cd "$(dirname "$0")"
    user=$2
    if [[ -r /etc/xbridge/node.env ]]; then
        # Never source a site configuration from a root diagnostic.
        if grep -Eq '^[[:space:]]*XBRIDGE_PASSWORD_AUTH=(auto|passwd|off)([[:space:]]|$)' /etc/xbridge/node.env; then
            echo "Gateway configuration overrides the PAM password default. Review XBRIDGE_PASSWORD_AUTH in /etc/xbridge/node.env."
        fi
        for updated in /etc/xbridge/node.env.{rpmnew,dpkg-dist}; do
            if [[ -f $updated ]]; then
                echo "Review $updated and retain site-specific settings."
            fi
        done
    fi
    # Match the gateway's unprivileged NSS lookup. Never print password fields,
    # including on systems where a legacy passwd map still contains hashes.
    lookup=()
    if (( EUID == 0 )); then
        lookup=(runuser -u xbridge-node --)
    elif [[ $(id -un) != xbridge-node ]]; then
        echo "Run as root to check the gateway's NSS view and PAM account policies." >&2
        exit 2
    fi
    nss_ids() {
        "${lookup[@]}" /usr/bin/env -i /usr/bin/getent "$@" passwd -- "$user" | cut -s -d: -f3,4
    }
    sources=$(awk '$1 == "passwd:" {sub(/#.*/, ""); print; exit}' /etc/nsswitch.conf)
    if [[ $sources =~ [[:space:]]sss([[:space:]]|$) && -d /run/systemd/system ]] &&
       ! systemctl is-active --quiet sssd.service; then
        echo "SSSD is not active. For SSSD accounts restore the service with sudo systemctl start sssd before testing." >&2
    fi
    if ! ids=$(nss_ids) || [[ ! $ids =~ ^[0-9]+:[0-9]+$ ]]; then
        echo "Gateway NSS lookup failed. Check the configured identity providers." >&2
        exit 1
    fi
    echo "Gateway NSS uid:gid=$ids"
    failed=0
    sss_match=0
    for src in files sss nis; do
        [[ $sources =~ [[:space:]]$src([[:space:]]|$) ]] || continue
        if found=$(nss_ids -s "$src") && [[ $found =~ ^[0-9]+:[0-9]+$ ]]; then
            echo "$src uid:gid=$found"
            if [[ $found != "$ids" ]]; then
                echo "Conflicting account identities. Verify NSS order and domain names." >&2
                failed=1
            elif [[ $src == sss ]]; then
                sss_match=1
            fi
        else
            echo "$src returned no account or is unavailable"
        fi
    done
    for stack in xbridge xbridge-session; do
        file=/etc/pam.d/$stack
        [[ -r $file ]] || { echo "Missing $file. Check the system package." >&2; exit 1; }
        if [[ -e $file.rpmnew ]]; then
            echo "Review $file.rpmnew and retain site-specific PAM rules."
        fi
        if grep -Eq '^[[:space:]]*(auth|account)[[:space:]]+(substack|include)[[:space:]]+password-auth([[:space:]]|$)' "$file" &&
           [[ ! -r /etc/pam.d/password-auth ]]; then
            echo "$file requires the EL password-auth stack. Check your distribution's PAM configuration." >&2
            exit 1
        fi
    done
    # An isolated account check can succeed even after an actual login denial.
    # Report on-disk policy separately. Only the administrator can opt in to a change.
    if (( EUID == 0 )) && (( sss_match && !failed )) && [[ -x ./xb-sssd-ad ]]; then
        echo "SSSD domain policy on disk (read-only, verify the user's domain against the SSSD logs):"
        ./xb-sssd-ad || echo "Review the SSSD report separately from the account check below." >&2
    fi
    echo "Checking PAM account policy only. No password, MFA, or desktop session is tested."
    if ! ./xb-pam-auth --check-account "${@:2}"; then
        echo "Check the PAM service rules and identity provider logs. For AD, verify remote interactive policy for both services." >&2
        exit 1
    fi
    echo "Verify with a fresh password login. For a denial check journalctl -u xbridge-pam -u xbridge-node and the matching SSSD domain log."
    exit "$failed"
fi
if [[ "${1:-}" == --ssh ]]; then
    if [[ ! -x /usr/sbin/sshd ]]; then
        echo "SSH transport unavailable. Install openssh-server if SSH access is needed." >&2
        exit 1
    fi
    if ! effective=$(/usr/sbin/sshd -T 2>/dev/null); then
        echo "Could not check SSH subsystem. Run sudo /usr/sbin/sshd -t and sudo /usr/sbin/sshd -T." >&2
        exit 1
    fi
    if ! grep -Eiq '^subsystem[[:space:]]+xbridge[[:space:]]+/opt/xbridge/xb-gateway[[:space:]]*$' <<<"$effective"; then
        cat >&2 <<'EOF'
SSH subsystem xbridge is not active. Check whether /etc/ssh/sshd_config includes sshd_config.d/*.conf.
If omitted, ask the administrator to add the following line once in the global section before Match:
  Subsystem xbridge /opt/xbridge/xb-gateway
Check sudo /usr/sbin/sshd -t and sudo /opt/xbridge/check-runtime.sh --ssh before reloading sshd.
EOF
        exit 1
    fi
    echo "SSH subsystem xbridge is configured."
    exit 0
fi
if [[ "${1:-}" == --help ]]; then
    echo "Usage: ./check-runtime.sh [--basic | --ssh | --auth USER [CLIENT_IP] | --personal | [--desktop auto|xfce|mate|gnome|openbox|xterm|xstartup] [--profiles DIR] [--xstartup FILE] [--real-home]]"
    exit 0
fi
original=$PWD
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

# Probe optional packages separately from resolving the selected desktop.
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
if [[ ! -r /usr/share/fonts/X11/misc/6x13.pcf.gz && ! -r /usr/share/X11/fonts/misc/6x13.pcf.gz ]]; then
    echo "check X11 fixed fonts (Debian xfonts-base / EL xorg-x11-fonts-misc)"
fi
if [[ -r /usr/share/mate-panel/layouts/familiar.layout ]] && command -v dpkg-query >/dev/null; then
    for pkg in mate-indicator-applet mate-applet-brisk-menu mate-applets; do
        if ! dpkg-query -W -f='${db:Status-Status}' "$pkg" 2>/dev/null | grep -qx installed; then
            echo "optional MATE familiar panel may miss applets. Check $pkg"
        fi
    done
fi
if [[ ! -r /usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc ]]; then
    echo "optional Chinese text support: check CJK font coverage"
fi
if [[ ! -x /usr/bin/fcitx5 || ! -r /usr/share/fcitx5/inputmethod/pinyin.conf ]]; then
    echo "optional --pinyin requires fcitx5 and fcitx5-pinyin"
fi
if [[ ! -x /usr/bin/openssl ]] || ! /usr/bin/openssl version | grep -Eq '^OpenSSL (1\.1\.1([a-z]+)?([[:space:]-]|$)|3\.)'; then
    echo "optional init-tls requires OpenSSL 1.1.1 or 3.x at /usr/bin/openssl"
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
if (( missing )); then exit 1; fi
./xb-server --version
case "${1:-}" in
    --basic) echo "basic runtime check passed. Desktop selection was not checked." ;;
    --personal)
        [[ -x ./xb-user-serve ]] || { echo "Personal service requires the DEB or RPM package." >&2; exit 1; }
        if [[ $PWD == /opt/xbridge && ! -f /usr/lib/systemd/user/xbridge.service ]]; then
            echo "Personal systemd --user service is not supported on RHEL 7 (systemd 219). Use the system gateway (sudo systemctl enable --now xbridge-node) or standalone xb-server serve." >&2
            exit 1
        fi
        ./xb-user-serve --check
        echo "Ready to start with systemctl --user enable --now xbridge" ;;
    *)
        if [[ -f "${HOME:-}/.vnc/xstartup" || -f "${HOME:-}/.config/tigervnc/xstartup" ]]; then
            echo "VNC startup detected. Review it before selecting --xstartup FILE. Keep the last program in the foreground (exec xterm)."
        fi
        server="$PWD/xb-server"
        cd "$original"
        "$server" check-desktop "$@"
        echo "Runtime and selected desktop entry checked. No service, script or session was started." ;;
esac
