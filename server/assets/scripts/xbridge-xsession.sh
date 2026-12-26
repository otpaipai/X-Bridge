#!/bin/sh
exec </dev/null
export HOME=@HOME@
export USER=@USER@
export USERNAME=@USER@
export LOGNAME=@USER@
export SHELL=@SHELL@
export LANG=@LANG@
export DISPLAY=':@DISPLAY@'
export XAUTHORITY=@AUTH@
if [ -n "${XB_ISOLATED_DBUS:-}" ]; then
  export DBUS_SESSION_BUS_ADDRESS="$XB_ISOLATED_DBUS"
fi
export XDG_RUNTIME_DIR=@RUN_DIR@
export XDG_CONFIG_HOME=@CFG_DIR@
export XDG_CACHE_HOME=@CACHE_DIR@
export ERRFILE="$XDG_RUNTIME_DIR/xsession-errors"
export ICEAUTHORITY="$XDG_RUNTIME_DIR/ICEauthority"
exec >>"$XDG_RUNTIME_DIR/session.log" 2>&1
export XDG_SESSION_TYPE='x11'
export DESKTOP_SESSION=@DESKTOP_SESSION@
export GDMSESSION=@DESKTOP_SESSION@
export XDG_SESSION_DESKTOP=@DESKTOP_SESSION@
export XDG_CURRENT_DESKTOP=@XDG_CURRENT_DESKTOP@
unset WAYLAND_DISPLAY XDG_SEAT XDG_SEAT_PATH XDG_SESSION_ID XDG_SESSION_PATH XDG_VTNR
@PINYIN_BLOCK@
@KWIN_BLOCK@
if [ -d /etc/xbridge/pre-session.d ]; then
  for _xb_hook in /etc/xbridge/pre-session.d/*.sh; do
    if [ -f "$_xb_hook" ] && [ -r "$_xb_hook" ]; then
      _xb_meta=$(/usr/bin/stat -L -c '%u %f' "$_xb_hook" 2>/dev/null || stat -L -c '%u %f' "$_xb_hook" 2>/dev/null || true)
      _xb_uid=${_xb_meta%% *}
      _xb_hex=${_xb_meta#* }
      if [ "$_xb_uid" = "0" ] && [ -n "$_xb_hex" ] && [ $(( 0x$_xb_hex & 022 )) -eq 0 ]; then
        . "$_xb_hook"
      fi
    fi
  done
  unset _xb_hook _xb_meta _xb_uid _xb_hex
fi
export DISPLAY=':@DISPLAY@'
export XAUTHORITY=@AUTH@
if [ -n "${XB_ISOLATED_DBUS:-}" ]; then
  export DBUS_SESSION_BUS_ADDRESS="$XB_ISOLATED_DBUS"
fi
export XDG_RUNTIME_DIR=@RUN_DIR@
export XDG_CONFIG_HOME=@CFG_DIR@
export XDG_CACHE_HOME=@CACHE_DIR@
case ":${XDG_DATA_DIRS:-}:" in
  *:@XDG_DATA@:*) ;;
  "::") export XDG_DATA_DIRS=@XDG_DATA@:'/usr/local/share:/usr/share' ;;
  *) export XDG_DATA_DIRS=@XDG_DATA@:"$XDG_DATA_DIRS" ;;
esac
export ERRFILE="$XDG_RUNTIME_DIR/xsession-errors"
export ICEAUTHORITY="$XDG_RUNTIME_DIR/ICEauthority"
if [ "${XBRIDGE_CLEAN_DE_LIBS:-0}" = "1" ]; then
  export XB_USER_LD_LIBRARY_PATH="${LD_LIBRARY_PATH:-}"
  unset LD_LIBRARY_PATH
fi
cd @HOME@ || true
if [ -x /usr/bin/setxkbmap ]; then
  if [ -r /etc/default/keyboard ]; then
    (
      . /etc/default/keyboard
      if [ -n "${XKBLAYOUT:-}" ]; then
        /usr/bin/setxkbmap ${XKBMODEL:+-model "$XKBMODEL"} -layout "$XKBLAYOUT" ${XKBVARIANT:+-variant "$XKBVARIANT"} ${XKBOPTIONS:+-option "$XKBOPTIONS"} >/dev/null 2>&1 || true
      fi
    )
  elif [ -r /etc/vconsole.conf ]; then
    (
      . /etc/vconsole.conf
      LAYOUT="${XKBLAYOUT:-${KEYMAP%%-*}}"
      if [ -n "$LAYOUT" ]; then
        /usr/bin/setxkbmap -layout "$LAYOUT" >/dev/null 2>&1 || true
      fi
    )
  fi
fi
if [ -n "${DBUS_SESSION_BUS_ADDRESS:-}" ] && command -v xfconf-query >/dev/null 2>&1; then
  (xfconf-query -c xfce4-session -p /general/LockCommand -n -t string -s /bin/true >/dev/null 2>&1 || true) &
fi
@LAUNCH_TAIL@
