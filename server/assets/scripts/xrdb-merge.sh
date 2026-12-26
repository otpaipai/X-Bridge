if command -v xrdb >/dev/null 2>&1; then
  if [ -d /etc/X11/Xresources ]; then
    for f in /etc/X11/Xresources/*; do
      [ -f "$f" ] && xrdb -merge "$f" >/dev/null 2>&1 || true
    done
    unset f
  elif [ -f /etc/X11/Xresources ]; then
    xrdb -merge /etc/X11/Xresources >/dev/null 2>&1 || true
  fi
  [ -f "$HOME/.Xresources" ] && xrdb -merge "$HOME/.Xresources" >/dev/null 2>&1 || true
fi
