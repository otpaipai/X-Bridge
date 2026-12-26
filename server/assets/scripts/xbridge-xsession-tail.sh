if command -v gsettings >/dev/null 2>&1; then
  if [ @DS_Q@ = 'mate' ]; then
    gsettings set org.mate.Marco.general compositing-manager false >/dev/null 2>&1 || true
  fi
  if [ @DS_Q@ = 'gnome-flashback-metacity' ]; then
    gsettings set org.gnome.metacity compositing-manager false >/dev/null 2>&1 || true
  fi
  case @DS_Q@ in
    gnome*)
      gsettings set org.gnome.desktop.interface enable-animations false >/dev/null 2>&1 || true
      gsettings set org.gnome.desktop.session idle-delay 0 >/dev/null 2>&1 || true
      ;;
  esac
fi
if [ @DS_Q@ != 'xterm' ] && [ -r /etc/X11/Xsession ]; then
  if [ -w "$XDG_RUNTIME_DIR" ] && command -v sed >/dev/null 2>&1 \
     && sed 's|^[[:space:]]*ERRFILE=\$HOME/\.xsession-errors$|ERRFILE="${ERRFILE:-$HOME/.xsession-errors}"|' /etc/X11/Xsession > "$XDG_RUNTIME_DIR/Xsession" 2>/dev/null; then
    exec /bin/sh "$XDG_RUNTIME_DIR/Xsession" @QUOTED_DEBIAN_EXEC@
  fi
  exec /bin/sh /etc/X11/Xsession @QUOTED_DEBIAN_EXEC@
elif [ @DS_Q@ != 'xterm' ] && [ -x /etc/X11/xinit/Xsession ]; then
  exec /etc/X11/xinit/Xsession @QUOTED_TOKENS@
else
  @XRDB_MERGE@
  exec @QUOTED_TOKENS@
fi
