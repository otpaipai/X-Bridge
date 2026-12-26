//! Batched XTEST input, pre-interned atoms, XFixes cursor, and XKB `SyncLocks`.
use anyhow::Result;
use std::{
    collections::BTreeSet,
    io::IoSlice,
    time::{Duration, Instant},
};
use x11rb::{
    connection::{Connection, RequestConnection},
    cookie::VoidCookie,
    errors::ParseError,
    protocol::{
        Event,
        xfixes::{ConnectionExt as _, CursorNotifyMask},
        xproto::{
            Atom, BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ConnectionExt as _, KEY_PRESS_EVENT,
            KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT, PropMode,
        },
        xtest::ConnectionExt as _,
    },
    rust_connection::RustConnection,
    x11_utils::TryParse,
};
use xb_protocol::live::{CursorShape, Input};

const XKB_CAPS_LOCK_MASK: u8 = 0x02;
const XKB_DEFAULT_NUM_LOCK_MASK: u8 = 0x10;
const XK_NUM_LOCK: u32 = 0xff7f;
const XKB_USE_CORE_KBD: u16 = 0x0100;
const XKB_USE_EXTENSION_REQ: u8 = 0;
const XKB_LATCH_LOCK_STATE_REQ: u8 = 5;

#[derive(Clone, Copy)]
pub(super) struct DisplayAtoms {
    pub(super) assistants: Atom,
    pub(super) utf8_string: Atom,
}

impl DisplayAtoms {
    pub(super) fn intern(conn: &RustConnection) -> Result<Self> {
        let assistants_cookie = conn.intern_atom(false, b"_XBRIDGE_ASSISTANTS")?;
        let utf8_cookie = conn.intern_atom(false, b"UTF8_STRING")?;
        Ok(Self {
            assistants: assistants_cookie.reply()?.atom,
            utf8_string: utf8_cookie.reply()?.atom,
        })
    }
}

pub(super) fn set_assistants_property(
    conn: &RustConnection,
    root: u32,
    atoms: DisplayAtoms,
    text: &str,
) {
    if text.is_empty() {
        let _ = conn.delete_property(root, atoms.assistants);
    } else {
        let _ = conn.change_property(
            PropMode::REPLACE,
            root,
            atoms.assistants,
            atoms.utf8_string,
            8,
            text.len() as u32,
            text.as_bytes(),
        );
    }
    let _ = conn.flush();
}

#[derive(Clone, Copy)]
pub(super) enum XkbLockSync {
    Unprobed,
    Ready { major_opcode: u8, num_mask: u8 },
    Unavailable,
}

#[derive(Clone, Copy)]
struct RawXkbUseExtensionReply {
    supported: bool,
}

impl TryParse for RawXkbUseExtensionReply {
    fn try_parse(value: &[u8]) -> std::result::Result<(Self, &[u8]), ParseError> {
        if value.len() < 32 || value[0] != 1 {
            return Err(ParseError::InvalidValue);
        }
        Ok((
            Self {
                supported: value[1] != 0,
            },
            &value[32..],
        ))
    }
}

fn resolve_num_lock_mask(conn: &RustConnection) -> Option<u8> {
    let setup = conn.setup();
    let min_kc = setup.min_keycode;
    let max_kc = setup.max_keycode;
    if max_kc < min_kc {
        return None;
    }
    let count = max_kc.wrapping_sub(min_kc).saturating_add(1);
    let kb_cookie = conn.get_keyboard_mapping(min_kc, count).ok()?;
    let mod_cookie = conn.get_modifier_mapping().ok()?;
    let kb = kb_cookie.reply().ok()?;
    let mods = mod_cookie.reply().ok()?;
    let syms_per_kc = usize::from(kb.keysyms_per_keycode);
    let kpm = usize::from(mods.keycodes_per_modifier());
    if syms_per_kc == 0 || kpm == 0 {
        return None;
    }
    for mod_idx in 0..8usize {
        if mod_idx == 1 {
            continue; // Lock is reserved for Caps_Lock
        }
        let slice_start = mod_idx * kpm;
        let slice_end = slice_start + kpm;
        let Some(mod_kcs) = mods.keycodes.get(slice_start..slice_end) else {
            continue;
        };
        for &kc in mod_kcs {
            if kc < min_kc || kc > max_kc {
                continue;
            }
            let kc_offset = usize::from(kc - min_kc) * syms_per_kc;
            if let Some(syms) = kb.keysyms.get(kc_offset..kc_offset + syms_per_kc)
                && syms.contains(&XK_NUM_LOCK)
            {
                return Some(1u8 << mod_idx);
            }
        }
    }
    None
}

fn init_xkb_lock_sync(conn: &RustConnection) -> XkbLockSync {
    let Ok(Some(ext)) = conn.extension_information("XKEYBOARD") else {
        return XkbLockSync::Unavailable;
    };
    let len = 2u16.to_ne_bytes();
    let maj = 1u16.to_ne_bytes();
    let min = 0u16.to_ne_bytes();
    let req = [
        ext.major_opcode,
        XKB_USE_EXTENSION_REQ,
        len[0],
        len[1],
        maj[0],
        maj[1],
        min[0],
        min[1],
    ];
    let Ok(cookie) =
        conn.send_request_with_reply::<RawXkbUseExtensionReply>(&[IoSlice::new(&req)], Vec::new())
    else {
        return XkbLockSync::Unavailable;
    };
    let Ok(reply) = cookie.reply() else {
        return XkbLockSync::Unavailable;
    };
    if !reply.supported {
        return XkbLockSync::Unavailable;
    }
    let num_mask = resolve_num_lock_mask(conn).unwrap_or(XKB_DEFAULT_NUM_LOCK_MASK);
    XkbLockSync::Ready {
        major_opcode: ext.major_opcode,
        num_mask,
    }
}

fn queue_xkb_lock_state<'a>(
    conn: &'a RustConnection,
    xkb: &mut XkbLockSync,
    caps: bool,
    num: bool,
) -> Result<Option<VoidCookie<'a, RustConnection>>> {
    if matches!(*xkb, XkbLockSync::Unprobed) {
        *xkb = init_xkb_lock_sync(conn);
    }
    let XkbLockSync::Ready {
        major_opcode,
        num_mask,
    } = *xkb
    else {
        return Ok(None);
    };
    let affect_mod_locks = XKB_CAPS_LOCK_MASK | num_mask;
    let mod_locks = (if caps { XKB_CAPS_LOCK_MASK } else { 0 }) | (if num { num_mask } else { 0 });
    let len = 4u16.to_ne_bytes();
    let dev = XKB_USE_CORE_KBD.to_ne_bytes();
    let req = [
        major_opcode,
        XKB_LATCH_LOCK_STATE_REQ,
        len[0],
        len[1],
        dev[0],
        dev[1],
        affect_mod_locks,
        mod_locks,
        0, // lock_group
        0, // group_lock
        0, // affect_mod_latches
        0, // mod_latches
        0, // pad
        0, // latch_group
        0, // group_latch lo
        0, // group_latch hi
    ];
    Ok(Some(conn.send_request_without_reply(
        &[IoSlice::new(&req)],
        Vec::new(),
    )?))
}

#[cfg(test)]
fn apply_xkb_lock_state(
    conn: &RustConnection,
    xkb: &mut XkbLockSync,
    caps: bool,
    num: bool,
) -> Result<()> {
    if let Some(cookie) = queue_xkb_lock_state(conn, xkb, caps, num)? {
        cookie.check()?;
    }
    Ok(())
}

// A network burst can give two scroll detents the same X11 timestamp.
// Some toolkits then invoke just one action. Only space consecutive presses
// in the same direction. Never delay a release, a key, or an ordinary click.
pub(super) struct WheelPacing {
    pub(super) gap_ms: u8,
    pub(super) last: Option<(u8, Instant)>,
}

impl WheelPacing {
    pub(super) fn delay(&self, button: u8, now: Instant) -> u32 {
        if let Some((previous, when)) = self.last
            && previous == button
        {
            let elapsed = now.saturating_duration_since(when).as_millis();
            u128::from(self.gap_ms).saturating_sub(elapsed) as u32
        } else {
            0
        }
    }
}

fn queue_release_all<'a>(
    conn: &'a RustConnection,
    root: u32,
    buttons: &mut BTreeSet<u8>,
    keys: &mut BTreeSet<u8>,
    wheel: &mut WheelPacing,
    last_cookie: &mut Option<VoidCookie<'a, RustConnection>>,
) -> Result<()> {
    wheel.last = None;
    // Complete a drag with the modifiers that were active at disconnect.
    for button in std::mem::take(buttons) {
        if let Some(prev) = last_cookie.take() {
            prev.ignore_error();
        }
        *last_cookie =
            Some(conn.xtest_fake_input(BUTTON_RELEASE_EVENT, button, 0, root, 0, 0, 0)?);
    }
    for code in std::mem::take(keys) {
        if let Some(prev) = last_cookie.take() {
            prev.ignore_error();
        }
        *last_cookie = Some(conn.xtest_fake_input(KEY_RELEASE_EVENT, code, 0, root, 0, 0, 0)?);
    }
    Ok(())
}

/// Queue all input events in one X11 batch and execute a single `.check()` +
/// `flush()` at the end, avoiding a synchronous `GetInputFocus` round-trip per
/// motion/key/button event while preserving `WheelPacing` inter-detent delays.
pub(super) fn send_input_batch(
    conn: &RustConnection,
    root: u32,
    buttons: &mut BTreeSet<u8>,
    keys: &mut BTreeSet<u8>,
    wheel: &mut WheelPacing,
    xkb: &mut XkbLockSync,
    events: &[Input],
) -> Result<()> {
    let mut last_cookie: Option<VoidCookie<'_, RustConnection>> = None;
    for event in events {
        let (kind, detail, x, y) = match *event {
            Input::Motion { x, y } => (MOTION_NOTIFY_EVENT, 0, x as i16, y as i16),
            Input::Button { button, down } => {
                if down {
                    buttons.insert(button);
                } else {
                    buttons.remove(&button);
                }
                (
                    if down {
                        BUTTON_PRESS_EVENT
                    } else {
                        BUTTON_RELEASE_EVENT
                    },
                    button,
                    0,
                    0,
                )
            }
            Input::Key { code, down } => {
                if down {
                    keys.insert(code);
                } else {
                    keys.remove(&code);
                }
                (
                    if down {
                        KEY_PRESS_EVENT
                    } else {
                        KEY_RELEASE_EVENT
                    },
                    code,
                    0,
                    0,
                )
            }
            Input::ReleaseAll => {
                queue_release_all(conn, root, buttons, keys, wheel, &mut last_cookie)?;
                continue;
            }
            Input::SyncLocks { caps, num } => {
                if let Some(cookie) = queue_xkb_lock_state(conn, xkb, caps, num)? {
                    if let Some(prev) = last_cookie.take() {
                        prev.ignore_error();
                    }
                    last_cookie = Some(cookie);
                }
                continue;
            }
        };
        let is_wheel = kind == BUTTON_PRESS_EVENT && (4..=7).contains(&detail);
        // XTEST orders the next request after this one on this client
        // connection. The X server can keep dispatching other clients.
        let now = is_wheel.then(Instant::now);
        let delay = now.map_or(0, |t| wheel.delay(detail, t));
        if let Some(prev) = last_cookie.take() {
            prev.ignore_error();
        }
        last_cookie = Some(conn.xtest_fake_input(kind, detail, delay, root, x, y, 0)?);
        if let Some(t) = now {
            wheel.last = Some((detail, t + Duration::from_millis(u64::from(delay))));
        }
    }
    if let Some(cookie) = last_cookie {
        cookie.check()?;
    }
    conn.flush()?;
    Ok(())
}

pub(super) fn release_all(
    conn: &RustConnection,
    root: u32,
    buttons: &mut BTreeSet<u8>,
    keys: &mut BTreeSet<u8>,
    wheel: &mut WheelPacing,
) -> Result<()> {
    let mut last_cookie: Option<VoidCookie<'_, RustConnection>> = None;
    queue_release_all(conn, root, buttons, keys, wheel, &mut last_cookie)?;
    if let Some(cookie) = last_cookie {
        cookie.check()?;
    }
    conn.flush()?;
    Ok(())
}

pub(super) fn fetch_cursor(
    conn: &RustConnection,
    root: u32,
    cursor_selected: &mut bool,
    reset: bool,
) -> Result<Option<CursorShape>> {
    let mut changed = reset;
    if !*cursor_selected {
        conn.xfixes_select_cursor_input(root, CursorNotifyMask::DISPLAY_CURSOR)?
            .check()?;
        *cursor_selected = true;
        changed = true;
    }
    // Multiple pointer changes between polls require only the last image.
    for _ in 0..256 {
        let Some(event) = conn.poll_for_event()? else {
            break;
        };
        if matches!(event, Event::XfixesCursorNotify(_)) {
            changed = true;
        }
    }
    if !changed {
        return Ok(None);
    }
    let Ok(reply) = conn.xfixes_get_cursor_image()?.reply() else {
        return Ok(Some(CursorShape::default()));
    };
    let shape = CursorShape {
        width: reply.width,
        height: reply.height,
        xhot: reply.xhot,
        yhot: reply.yhot,
        argb: reply.cursor_image,
    };
    Ok(Some(if shape.check().is_ok() {
        shape
    } else {
        CursorShape::default()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::{
        catalog::{find_in_std_path, is_executable_file, temp_test_dir},
        supervisor::{Group, WAIT, X11SocketCleanup, connect, read_displayfd},
        xauth::{RealHomeXauthGuard, authority, authority_wildcard},
    };
    use rustix::{
        io::{FdFlags, fcntl_setfd},
        process::{Pid, Signal, kill_process_group},
    };
    use std::{
        fs::{self, DirBuilder},
        os::{fd::AsRawFd, unix::fs::DirBuilderExt},
        path::Path,
        process::{Command, Stdio},
    };

    #[test]
    fn wheel_gap_only_fills_the_remaining_time_in_the_same_direction() {
        let now = Instant::now();
        let mut window = WheelPacing {
            gap_ms: 4,
            last: None,
        };
        assert_eq!(window.delay(4, now), 0);
        for button in 4..=7 {
            window.last = Some((button, now));
            assert_eq!(window.delay(button, now), 4);
            assert_eq!(window.delay(button, now + Duration::from_micros(2950)), 2);
            assert_eq!(window.delay(button, now + Duration::from_millis(4)), 0);
            assert_eq!(window.delay(button, now + Duration::from_secs(100)), 0);
            for d in 4..=7 {
                assert_eq!(window.delay(d, now), if button == d { 4 } else { 0 });
            }
        }
        window.gap_ms = 0;
        assert_eq!(window.delay(7, now), 0);
    }

    struct RawXkbGetStateReply {
        locked_mods: u8,
    }

    impl TryParse for RawXkbGetStateReply {
        fn try_parse(value: &[u8]) -> std::result::Result<(Self, &[u8]), ParseError> {
            if value.len() < 32 || value[0] != 1 {
                return Err(ParseError::InvalidValue);
            }
            Ok((
                Self {
                    locked_mods: value[11],
                },
                &value[32..],
            ))
        }
    }

    fn query_xkb_locked_mods(conn: &RustConnection, major_opcode: u8) -> u8 {
        let len = 2u16.to_ne_bytes();
        let dev = XKB_USE_CORE_KBD.to_ne_bytes();
        let req = [major_opcode, 4, len[0], len[1], dev[0], dev[1], 0, 0];
        conn.send_request_with_reply::<RawXkbGetStateReply>(&[IoSlice::new(&req)], Vec::new())
            .unwrap()
            .reply()
            .unwrap()
            .locked_mods
    }

    #[test]
    fn xvfb_displayfd_xauth_sync_cleanup_and_xkb_synclocks_without_phantom_keys() {
        use x11rb::protocol::xproto::ChangeWindowAttributesAux;
        use x11rb::protocol::xproto::EventMask;

        let xvfb = Path::new("/usr/bin/Xvfb");
        if !is_executable_file(xvfb) {
            return;
        }
        let root = temp_test_dir("synclocks");
        let fake_home = root.join("real-home");
        DirBuilder::new().mode(0o700).create(&fake_home).unwrap();
        let auth = root.join("Xauthority");
        let mut cookie = [0u8; 16];
        getrandom::fill(&mut cookie).unwrap();
        authority_wildcard(&auth, &cookie).unwrap();

        let (read_end, write_end) = std::io::pipe().unwrap();
        let wfd = write_end.as_raw_fd();
        let mut cmd = Command::new(xvfb);
        cmd.args(["-displayfd", &wfd.to_string()])
            .args(["-nolisten", "tcp", "-noreset", "-s", "0", "-dpms", "-auth"])
            .arg(&auth)
            .args(["-screen", "0", "320x240x24", "-nocursor"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        fcntl_setfd(&write_end, FdFlags::empty()).unwrap();
        let mut server = Group::start(&mut cmd).unwrap();
        drop(write_end);

        let disp = read_displayfd(read_end, &server, WAIT).unwrap();
        let socket_cleanup = X11SocketCleanup { display_num: disp };
        authority(&auth, disp, &cookie).unwrap();

        // Verify ~/.Xauthority merge and removal via RealHomeXauthGuard
        if find_in_std_path("xauth").is_some() {
            let guard = RealHomeXauthGuard::sync_add(&fake_home, disp, &cookie)
                .expect("xauth sync_add should succeed");
            assert!(fake_home.join(".Xauthority").is_file());
            drop(guard);
            let listed = Command::new("xauth")
                .args(["-f"])
                .arg(fake_home.join(".Xauthority"))
                .arg("list")
                .output()
                .unwrap();
            let list_txt = String::from_utf8_lossy(&listed.stdout);
            assert!(
                !list_txt.contains(&format!(":{disp} ")),
                "expected :{disp} removed from ~/.Xauthority, got: {list_txt}"
            );
        }

        // Connect two independent X11 clients: one controller, one observer listening for key events
        let conn = connect(&mut server, disp, &cookie).unwrap();
        let observer = connect(&mut server, disp, &cookie).unwrap();
        let root_win = observer.setup().roots[0].root;
        observer
            .change_window_attributes(
                root_win,
                &ChangeWindowAttributesAux::new()
                    .event_mask(EventMask::KEY_PRESS | EventMask::KEY_RELEASE),
            )
            .unwrap()
            .check()
            .unwrap();

        let atoms = DisplayAtoms::intern(&conn).unwrap();
        assert_ne!(atoms.assistants, 0);
        assert_ne!(atoms.utf8_string, 0);
        set_assistants_property(&conn, root_win, atoms, "alice");
        set_assistants_property(&conn, root_win, atoms, "");

        let mut xkb = XkbLockSync::Unprobed;
        apply_xkb_lock_state(&conn, &mut xkb, true, true).unwrap();
        let _ = init_xkb_lock_sync(&observer);
        let XkbLockSync::Ready {
            major_opcode,
            num_mask,
        } = xkb
        else {
            panic!("expected XKB Ready on Xvfb");
        };

        for (caps, num) in [(true, true), (false, true), (true, false), (false, false)] {
            apply_xkb_lock_state(&conn, &mut xkb, caps, num).unwrap();
            conn.flush().unwrap();
            let expected =
                (if caps { XKB_CAPS_LOCK_MASK } else { 0 }) | (if num { num_mask } else { 0 });
            let locked = query_xkb_locked_mods(&observer, major_opcode);
            assert_eq!(
                locked & (XKB_CAPS_LOCK_MASK | num_mask),
                expected,
                "mismatch for caps={caps}, num={num}"
            );
            let ptr = observer.query_pointer(root_win).unwrap().reply().unwrap();
            assert_eq!(
                (u16::from(ptr.mask) as u8) & (XKB_CAPS_LOCK_MASK | num_mask),
                expected
            );
            // Verify ZERO phantom KeyPress / KeyRelease events were injected!
            while let Some(ev) = observer.poll_for_event().unwrap() {
                assert!(
                    !matches!(ev, Event::KeyPress(_) | Event::KeyRelease(_)),
                    "SyncLocks injected phantom key event: {ev:?}"
                );
            }
        }

        // Verify batched XTEST input delivers events cleanly with a single check()
        let mut buttons = BTreeSet::new();
        let mut keys = BTreeSet::new();
        let mut wheel = WheelPacing {
            gap_ms: 4,
            last: None,
        };
        send_input_batch(
            &conn,
            root_win,
            &mut buttons,
            &mut keys,
            &mut wheel,
            &mut xkb,
            &[
                Input::Motion { x: 10, y: 20 },
                Input::Motion { x: 30, y: 40 },
                Input::Button {
                    button: 1,
                    down: true,
                },
                Input::Button {
                    button: 1,
                    down: false,
                },
                Input::Button {
                    button: 4,
                    down: true,
                },
                Input::Button {
                    button: 4,
                    down: true,
                },
            ],
        )
        .unwrap();
        let ptr = observer.query_pointer(root_win).unwrap().reply().unwrap();
        assert_eq!((ptr.root_x, ptr.root_y), (30, 40));

        drop(observer);
        drop(conn);
        // Simulate SIGKILL bypassing Xorg's own socket unlink, and verify X11SocketCleanup unlinks it!
        let pid = Pid::from_child(&server.0);
        let _ = kill_process_group(pid, Signal::KILL);
        let _ = server.0.wait();
        drop(server);
        drop(socket_cleanup);
        assert!(
            !Path::new(&format!("/tmp/.X11-unix/X{disp}")).exists(),
            "stale /tmp/.X11-unix/X{disp} was not unlinked after SIGKILL"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
