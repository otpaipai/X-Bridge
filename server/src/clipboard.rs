//! Text-only X11 CLIPBOARD + PRIMARY bridge with XFixes streaming watch.
//! The owner belongs to the session, not to a connection.
use crate::dlp::DlpAuditContext;
use anyhow::{Result, bail, ensure};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    io::Errno,
    net::{RecvFlags, recv},
};
use std::{
    io::Write,
    os::unix::net::UnixStream,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};
use tokio::sync::{oneshot, watch};
use x11rb::{
    CURRENT_TIME, NONE,
    connection::{Connection, RequestConnection},
    protocol::{
        Event,
        xfixes::{ConnectionExt as _, SelectionEvent, SelectionEventMask},
        xproto::*,
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};
use xb_protocol::{
    control::DlpPolicy,
    exchange::{Clipboard, TEXT_LIMIT, text},
};
use xb_transport::Wire;

const SELECTION_WAIT: Duration = Duration::from_secs(3);
const WATCH_READ_WAIT: Duration = Duration::from_millis(800);
const CLIPBOARD_DEBOUNCE: Duration = Duration::from_millis(10);
const PRIMARY_DEBOUNCE: Duration = Duration::from_millis(150);

x11rb::atom_manager! {
    Atoms: Cookie {
        PRIMARY, CLIPBOARD, TARGETS, TIMESTAMP, UTF8_STRING, TEXT, INCR,
        PLAIN: b"text/plain",
        PLAIN_UTF8: b"text/plain;charset=utf-8",
        _XBRIDGE_DATA,
    }
}

#[derive(Clone)]
pub struct Service {
    jobs: mpsc::SyncSender<Job>,
    wake: Arc<UnixStream>,
    updates: watch::Receiver<(u64, String)>,
}
struct Job {
    request: Clipboard,
    active: watch::Receiver<bool>,
    reply: oneshot::Sender<Clipboard>,
}
impl Service {
    pub fn start(conn: RustConnection) -> Result<Self> {
        let (jobs, rx) = mpsc::sync_channel(8);
        let (wake, read) = UnixStream::pair()?;
        let (updates_tx, updates) = watch::channel((0u64, String::new()));
        let mut owner = Owner::new(conn, read, updates_tx)?;
        std::thread::Builder::new()
            .name("xb-clipboard".into())
            .spawn(move || {
                // The socket pair is closed by the last Service. Detached desktops
                // sleep in poll and continue to answer X11 applications on demand.
                if let Err(err) = owner.run(rx) {
                    eprintln!("xb-clipboard error: {err:#}");
                }
            })?;
        Ok(Self {
            jobs,
            wake: Arc::new(wake),
            updates,
        })
    }

    #[cfg(test)]
    pub async fn serve(
        &self,
        wire: &mut Wire,
        epoch: u64,
        active: watch::Receiver<bool>,
    ) -> Result<()> {
        self.serve_with_policy(
            wire,
            epoch,
            active,
            DlpPolicy::default(),
            &DlpAuditContext::noop(),
        )
        .await
    }

    pub async fn serve_with_policy(
        &self,
        wire: &mut Wire,
        epoch: u64,
        active: watch::Receiver<bool>,
        policy: DlpPolicy,
        audit: &DlpAuditContext,
    ) -> Result<()> {
        let request = Clipboard::decode(wire.read(TEXT_LIMIT).await?, epoch)?;
        if !audit.allow_clipboard(policy, &request) {
            return match request {
                Clipboard::Write(_) | Clipboard::Read => {
                    wire.send(&Clipboard::Unsupported.encode(epoch)?).await
                }
                Clipboard::Watch => Ok(()),
                _ => bail!("unexpected clipboard response"),
            };
        }
        if request == Clipboard::Watch {
            let mut rx = self.updates.clone();
            // Mark pre-existing state as seen so attaching never overwrites
            // the viewer's local clipboard until a new remote copy occurs.
            rx.borrow_and_update();
            let mut active = active;
            loop {
                if !*active.borrow() {
                    return Ok(());
                }
                tokio::select! {
                    biased;
                    changed_active = active.changed() => {
                        if changed_active.is_err() || !*active.borrow() {
                            return Ok(());
                        }
                    }
                    // Watch is one-way after the initial request. Retire a
                    // disconnected subscriber even if no one copies text.
                    _ = wire.read_stream(0) => return Ok(()),
                    changed_clip = rx.changed() => {
                        if changed_clip.is_err() {
                            return Ok(());
                        }
                        let text = rx.borrow_and_update().1.clone();
                        let pkt = Clipboard::Value(text).encode(epoch)?;
                        wire.send(&pkt).await?;
                    }
                }
            }
        }
        ensure!(
            matches!(request, Clipboard::Read | Clipboard::Write(_)),
            "unexpected clipboard response"
        );
        let (reply, rx) = oneshot::channel();
        self.jobs
            .try_send(Job {
                request,
                active,
                reply,
            })
            .map_err(|_| anyhow::anyhow!("clipboard busy"))?;
        (&*self.wake).write_all(&[1])?;
        let response = tokio::time::timeout(SELECTION_WAIT + Duration::from_secs(1), rx).await??;
        wire.send(&response.encode(epoch)?).await
    }
}

struct Owner {
    conn: RustConnection,
    wake: UnixStream,
    pending_wake: bool,
    in_watch: bool,
    shutdown: bool,
    atoms: Atoms,
    window: Window,
    content: Option<String>,
    owns_clipboard: bool,
    owns_primary: bool,
    timestamp: Timestamp,
    updates_tx: watch::Sender<(u64, String)>,
    seq: u64,
    last_pushed_text: Option<String>,
    pending_clipboard_at: Option<Instant>,
    pending_primary_at: Option<Instant>,
}

fn hidden(conn: &RustConnection) -> Result<Window> {
    let id = conn.generate_id()?;
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        id,
        conn.setup().roots[0].root,
        0,
        0,
        1,
        1,
        0,
        WindowClass::INPUT_OUTPUT,
        x11rb::COPY_FROM_PARENT,
        &CreateWindowAux::new()
            .event_mask(EventMask::PROPERTY_CHANGE)
            .override_redirect(1),
    )?
    .check()?;
    Ok(id)
}

impl Owner {
    fn new(
        conn: RustConnection,
        wake: UnixStream,
        updates_tx: watch::Sender<(u64, String)>,
    ) -> Result<Self> {
        let atoms = Atoms::new(&conn)?.reply()?;
        let window = hidden(&conn)?;
        // This private Xvfb supports BIG-REQUESTS. A maximum-sized outgoing
        // selection fits one ChangeProperty. Other owners can still send INCR.
        ensure!(
            conn.maximum_request_bytes() >= TEXT_LIMIT + 32,
            "X11 request bound too small"
        );
        conn.xfixes_query_version(5, 0)?.reply()?;
        conn.xfixes_select_selection_input(
            window,
            atoms.CLIPBOARD,
            SelectionEventMask::SET_SELECTION_OWNER,
        )?
        .check()?;
        conn.xfixes_select_selection_input(
            window,
            Atom::from(AtomEnum::PRIMARY),
            SelectionEventMask::SET_SELECTION_OWNER,
        )?
        .check()?;
        Ok(Self {
            conn,
            wake,
            pending_wake: false,
            in_watch: false,
            shutdown: false,
            window,
            atoms,
            content: None,
            owns_clipboard: false,
            owns_primary: false,
            timestamp: CURRENT_TIME,
            updates_tx,
            seq: 0,
            last_pushed_text: None,
            pending_clipboard_at: None,
            pending_primary_at: None,
        })
    }

    fn drain_wake(&mut self) -> Result<bool> {
        let mut buf = [0u8; 16];
        loop {
            match recv(&self.wake, &mut buf[..], RecvFlags::DONTWAIT) {
                Ok((0, _)) => {
                    self.shutdown = true;
                    return Ok(true);
                }
                Ok((n, _)) => {
                    if n > 0 {
                        self.pending_wake = true;
                    }
                }
                Err(Errno::AGAIN) => return Ok(false),
                Err(Errno::INTR) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn primary_atom(&self) -> Atom {
        let _ = self.atoms.PRIMARY;
        Atom::from(AtomEnum::PRIMARY)
    }

    fn next_watch_deadline(&self) -> Option<Instant> {
        match (self.pending_clipboard_at, self.pending_primary_at) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }

    fn process_due_watches(&mut self) {
        let now = Instant::now();
        if self.pending_clipboard_at.is_some_and(|due| now >= due) {
            self.pending_clipboard_at = None;
            self.push_selection_if_changed(self.atoms.CLIPBOARD);
        }
        let now = Instant::now();
        if self.pending_primary_at.is_some_and(|due| now >= due) {
            self.pending_primary_at = None;
            let primary = self.primary_atom();
            self.push_selection_if_changed(primary);
        }
    }

    fn push_selection_if_changed(&mut self, selection: Atom) {
        let Ok(owner) = self.owner_of(selection) else {
            return;
        };
        if owner == NONE || owner == self.window {
            return;
        }
        let end = Instant::now() + WATCH_READ_WAIT;
        self.in_watch = true;
        let read_res = self.read_from_owner(selection, owner, end);
        self.in_watch = false;
        let Ok(text) = read_res else {
            return;
        };
        if text.is_empty() || self.last_pushed_text.as_deref() == Some(text.as_str()) {
            return;
        }
        self.seq += 1;
        self.last_pushed_text = Some(text.clone());
        self.updates_tx.send_replace((self.seq, text));
    }

    fn run(&mut self, rx: mpsc::Receiver<Job>) -> Result<()> {
        loop {
            if self.shutdown {
                return Ok(());
            }
            while let Some(e) = self.conn.poll_for_event()? {
                self.dispatch(e)?;
            }
            if !self.pending_wake {
                self.process_due_watches();
                if self.shutdown {
                    return Ok(());
                }
                while let Some(e) = self.conn.poll_for_event()? {
                    self.dispatch(e)?;
                }
            }
            if self.pending_wake {
                self.pending_wake = false;
                loop {
                    match rx.try_recv() {
                        Ok(Job {
                            request,
                            active,
                            reply,
                        }) => {
                            if reply.is_closed() || !*active.borrow() {
                                continue;
                            }
                            let end = Instant::now() + SELECTION_WAIT;
                            let result = match request {
                                Clipboard::Read => self.read(end).map(Clipboard::Value),
                                Clipboard::Write(s) => self
                                    .claim(s, end, &active, &reply)
                                    .map(|()| Clipboard::Done),
                                _ => unreachable!(),
                            };
                            if self.shutdown {
                                return Ok(());
                            }
                            if *active.borrow() {
                                let _ = reply.send(result.unwrap_or(Clipboard::Unsupported));
                            }
                        }
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
                    }
                }
                continue;
            }
            self.conn.flush()?;
            let timeout: Option<Timespec> = match self.next_watch_deadline() {
                Some(due) => {
                    let wait = due.saturating_duration_since(Instant::now());
                    if wait.is_zero() {
                        continue;
                    }
                    Some(wait.try_into()?)
                }
                None => None,
            };
            let mut fds = [
                PollFd::new(self.conn.stream(), PollFlags::IN),
                PollFd::new(&self.wake, PollFlags::IN),
            ];
            rustix::io::retry_on_intr(|| poll(&mut fds, timeout.as_ref()))?;
            if !fds[1].revents().is_empty() && self.drain_wake()? {
                return Ok(());
            }
        }
    }

    fn dispatch(&mut self, event: Event) -> Result<()> {
        let primary = self.primary_atom();
        match event {
            Event::SelectionClear(e) if e.owner == self.window => {
                if e.selection == self.atoms.CLIPBOARD {
                    self.owns_clipboard = false;
                } else if e.selection == primary {
                    self.owns_primary = false;
                }
                if !self.owns_clipboard && !self.owns_primary {
                    self.content = None;
                }
            }
            Event::SelectionRequest(e)
                if e.owner == self.window
                    && (e.selection == self.atoms.CLIPBOARD || e.selection == primary) =>
            {
                let property = if e.property == NONE {
                    e.target
                } else {
                    e.property
                };
                let ok = self.supply(e.requestor, property, e.target).is_ok();
                let reply = SelectionNotifyEvent {
                    response_type: SELECTION_NOTIFY_EVENT,
                    sequence: 0,
                    time: e.time,
                    requestor: e.requestor,
                    selection: e.selection,
                    target: e.target,
                    property: if ok { property } else { NONE },
                };
                // The requestor may disappear during a conversion.
                self.conn
                    .send_event(false, e.requestor, EventMask::NO_EVENT, reply)?
                    .ignore_error();
                self.conn.flush()?;
            }
            Event::XfixesSelectionNotify(ev)
                if ev.subtype == SelectionEvent::SET_SELECTION_OWNER =>
            {
                if ev.owner == NONE || ev.owner == self.window {
                    if ev.selection == self.atoms.CLIPBOARD {
                        self.pending_clipboard_at = None;
                    } else if ev.selection == primary {
                        self.pending_primary_at = None;
                    }
                } else if ev.selection == self.atoms.CLIPBOARD {
                    self.owns_clipboard = false;
                    if !self.owns_primary {
                        self.content = None;
                    }
                    self.pending_clipboard_at = Some(Instant::now() + CLIPBOARD_DEBOUNCE);
                } else if ev.selection == primary {
                    self.owns_primary = false;
                    if !self.owns_clipboard {
                        self.content = None;
                    }
                    self.pending_primary_at = Some(Instant::now() + PRIMARY_DEBOUNCE);
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn supply(&self, to: Window, property: Atom, target: Atom) -> Result<()> {
        let a = &self.atoms;
        let Some(s) = self.content.as_deref() else {
            bail!("no selection")
        };
        let latin = s.chars().all(|c| u32::from(c) <= 255);
        let replace = PropMode::REPLACE;
        if target == a.TARGETS {
            let mut types = vec![
                a.TARGETS,
                a.TIMESTAMP,
                a.UTF8_STRING,
                a.PLAIN_UTF8,
                a.PLAIN,
                a.TEXT,
            ];
            if latin {
                types.push(u32::from(AtomEnum::STRING))
            }
            self.conn
                .change_property32(replace, to, property, AtomEnum::ATOM, &types)?
                .check()?;
        } else if target == a.TIMESTAMP {
            self.conn
                .change_property32(replace, to, property, AtomEnum::INTEGER, &[self.timestamp])?
                .check()?;
        } else if target == u32::from(AtomEnum::STRING) && latin {
            let data: Vec<_> = s.chars().map(|c| c as u8).collect();
            self.conn
                .change_property8(replace, to, property, target, &data)?
                .check()?;
        } else {
            ensure!(
                [a.UTF8_STRING, a.TEXT, a.PLAIN, a.PLAIN_UTF8].contains(&target),
                "unsupported target"
            );
            let typ = if target == a.TEXT {
                a.UTF8_STRING
            } else {
                target
            };
            self.conn
                .change_property8(replace, to, property, typ, s.as_bytes())?
                .check()?;
        }
        Ok(())
    }

    fn wait(&mut self, end: Instant, accept: impl Fn(&Event) -> bool) -> Result<Event> {
        self.conn.flush()?;
        loop {
            if self.shutdown {
                bail!("clipboard shutdown");
            }
            let left = end.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "selection timeout");
            if let Some(event) = self.conn.poll_for_event()? {
                if accept(&event) {
                    return Ok(event);
                }
                self.dispatch(event)?;
                continue;
            }
            let mut fds = [
                PollFd::new(self.conn.stream(), PollFlags::IN),
                PollFd::new(&self.wake, PollFlags::IN),
            ];
            let limit = left.try_into()?;
            rustix::io::retry_on_intr(|| poll(&mut fds, Some(&limit)))?;
            if !fds[1].revents().is_empty() {
                if self.drain_wake()? {
                    bail!("clipboard shutdown");
                }
                if self.in_watch && self.pending_wake {
                    bail!("clipboard job pending");
                }
            }
        }
    }

    fn owner_of(&self, selection: Atom) -> Result<Window> {
        Ok(self.conn.get_selection_owner(selection)?.reply()?.owner)
    }

    fn claim(
        &mut self,
        s: String,
        end: Instant,
        active: &watch::Receiver<bool>,
        reply: &oneshot::Sender<Clipboard>,
    ) -> Result<()> {
        let w = self.window;
        let prop = self.atoms._XBRIDGE_DATA;
        let primary = self.primary_atom();
        self.conn
            .change_property8(PropMode::REPLACE, w, prop, AtomEnum::STRING, b"")?
            .check()?;
        let Event::PropertyNotify(event) = self.wait(end, |e| {
            matches!(e,Event::PropertyNotify(p)
            if p.window==w && p.atom==prop && p.state==Property::NEW_VALUE)
        })?
        else {
            unreachable!()
        };
        // Do not hold the lease guard across an X server round trip.
        let (set_clip, set_prim) = {
            let current = active.borrow();
            ensure!(*current && !reply.is_closed(), "clipboard request expired");
            (
                self.conn
                    .set_selection_owner(w, self.atoms.CLIPBOARD, event.time)?,
                self.conn.set_selection_owner(w, primary, event.time)?,
            )
        };
        set_clip.check()?;
        set_prim.check()?;
        ensure!(
            self.owner_of(self.atoms.CLIPBOARD)? == w,
            "lost clipboard ownership"
        );
        self.owns_clipboard = true;
        self.owns_primary = self.owner_of(primary)? == w;
        self.pending_clipboard_at = None;
        self.pending_primary_at = None;
        self.timestamp = event.time;
        let normalized = s.replace("\r\n", "\n");
        self.last_pushed_text = Some(normalized.clone());
        self.content = Some(normalized);
        Ok(())
    }

    fn read(&mut self, end: Instant) -> Result<String> {
        let clipboard = self.atoms.CLIPBOARD;
        let primary = self.primary_atom();
        let clip_owner = self.owner_of(clipboard)?;
        if clip_owner == self.window {
            if let Some(s) = self.content.clone() {
                if !s.is_empty() {
                    return Ok(s);
                }
                let prim_owner = self.owner_of(primary)?;
                if prim_owner == NONE || prim_owner == self.window {
                    return Ok(s);
                }
            }
        } else if clip_owner != NONE
            && let Ok(s) = self.read_from_owner(clipboard, clip_owner, end)
        {
            if !s.is_empty() {
                return Ok(s);
            }
            let prim_owner = self.owner_of(primary)?;
            if prim_owner == NONE || prim_owner == self.window {
                return Ok(s);
            }
        }

        // Fall back to PRIMARY if CLIPBOARD was unowned, or if PRIMARY is
        // currently owned by an external X11 application.
        let prim_owner = self.owner_of(primary)?;
        if clip_owner != NONE && clip_owner != self.window && prim_owner == self.window {
            bail!("clipboard selection unsupported");
        }
        ensure!(prim_owner != NONE, "no clipboard owner");
        if prim_owner == self.window {
            return self
                .content
                .clone()
                .ok_or_else(|| anyhow::anyhow!("empty selection"));
        }
        self.read_from_owner(primary, prim_owner, end)
    }

    fn read_from_owner(&mut self, selection: Atom, owner: Window, end: Instant) -> Result<String> {
        // One fresh requestor per read. Late replies or abandoned INCR chunks
        // from a previous owner cannot be mistaken for a subsequent response.
        let w = hidden(&self.conn)?;
        let result = self.read_external(w, selection, end);
        let _ = self.conn.destroy_window(w)?.check();
        ensure!(
            self.owner_of(selection)? == owner,
            "owner changed while reading"
        );
        result
    }

    fn convert(
        &mut self,
        w: Window,
        selection: Atom,
        target: Atom,
        end: Instant,
        limit: usize,
    ) -> Result<GetPropertyReply> {
        let prop = self.atoms._XBRIDGE_DATA;
        self.conn
            .convert_selection(w, selection, target, prop, CURRENT_TIME)?;
        let Event::SelectionNotify(e) = self.wait(end, |e| {
            matches!(e,Event::SelectionNotify(n)
            if n.requestor==w && n.selection==selection && n.target==target)
        })?
        else {
            unreachable!()
        };
        ensure!(e.property == prop, "conversion declined");
        self.property(w, limit)
    }

    fn property(&self, w: Window, limit: usize) -> Result<GetPropertyReply> {
        let reply = self
            .conn
            .get_property(
                true,
                w,
                self.atoms._XBRIDGE_DATA,
                AtomEnum::ANY,
                0,
                limit.div_ceil(4) as u32,
            )?
            .reply()?;
        ensure!(
            reply.bytes_after == 0 && reply.value.len() <= limit,
            "oversized selection"
        );
        Ok(reply)
    }

    fn read_external(&mut self, w: Window, selection: Atom, end: Instant) -> Result<String> {
        let targets = self.convert(w, selection, self.atoms.TARGETS, end, 4096)?;
        ensure!(
            targets.type_ == u32::from(AtomEnum::ATOM) && targets.format == 32,
            "invalid targets"
        );
        let offered: Vec<_> = targets.value32().unwrap().collect();
        let a = &self.atoms;
        let target = [
            a.UTF8_STRING,
            a.PLAIN_UTF8,
            a.PLAIN,
            a.TEXT,
            u32::from(AtomEnum::STRING),
        ]
        .into_iter()
        .find(|t| offered.contains(t))
        .ok_or_else(|| anyhow::anyhow!("no text target"))?;
        let mut data = self.convert(w, selection, target, end, TEXT_LIMIT)?;
        if data.type_ == self.atoms.INCR {
            // xclip supplies a format-32 INCR marker without a length hint.
            // Never reserve from this estimate. Bound each chunk and the sum.
            ensure!(
                data.format == 32
                    && (data.value.is_empty()
                        || (data.value.len() == 4
                            && data.value32().unwrap().next().unwrap() as usize <= TEXT_LIMIT)),
                "invalid INCR length"
            );
            let mut bytes = Vec::new();
            let mut typ = NONE;
            let prop = self.atoms._XBRIDGE_DATA;
            loop {
                self.wait(end, |e| {
                    matches!(e,Event::PropertyNotify(n)
                    if n.window==w && n.atom==prop && n.state==Property::NEW_VALUE)
                })?;
                data = self.property(w, TEXT_LIMIT - bytes.len())?;
                ensure!(
                    data.format == 8 && (typ == NONE || data.type_ == typ),
                    "changed INCR format"
                );
                typ = data.type_;
                if data.value.is_empty() {
                    break;
                }
                bytes.extend_from_slice(&data.value);
            }
            data.value = bytes;
        }
        let a = &self.atoms;
        ensure!(data.format == 8, "non-byte clipboard format");
        let s = if data.type_ == u32::from(AtomEnum::STRING) {
            let s: String = data.value.into_iter().map(char::from).collect();
            text(s.as_bytes())?;
            s
        } else {
            ensure!(
                [a.UTF8_STRING, a.PLAIN_UTF8, a.PLAIN, a.TEXT].contains(&data.type_),
                "non-text property"
            );
            text(&data.value)?.to_owned()
        };
        Ok(s.replace("\r\n", "\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::io::{FdFlags, fcntl_setfd};
    use std::{
        io::Read,
        os::fd::AsRawFd,
        path::Path,
        process::{Command, Stdio},
    };
    use x11rb::rust_connection::DefaultStream;

    #[tokio::test(start_paused = true)]
    async fn quiet_watch_releases_subscription_on_disconnect() -> Result<()> {
        let (jobs, _jobs) = mpsc::sync_channel(1);
        let (wake, _peer) = UnixStream::pair()?;
        let (updates_tx, updates) = watch::channel((0, String::new()));
        let service = Service {
            jobs,
            wake: Arc::new(wake),
            updates,
        };
        let (_active, active) = watch::channel(true);
        let (local, remote) = tokio::io::duplex(1024);
        let mut client = Wire::new(local);
        client.send(&Clipboard::Watch.encode(7)?).await?;
        let task =
            tokio::spawn(async move { service.serve(&mut Wire::new(remote), 7, active).await });
        tokio::time::sleep(xb_transport::TRANSFER * 3).await;
        updates_tx.send((1, "after idle".into()))?;
        assert_eq!(
            client.read(TEXT_LIMIT).await?,
            Clipboard::Value("after idle".into()).encode(7)?
        );
        drop(client);
        tokio::time::timeout(Duration::from_secs(1), task).await???;
        assert!(updates_tx.is_closed());
        Ok(())
    }

    fn read_x11_selection(
        conn: &RustConnection,
        selection: Atom,
        utf8: Atom,
        prop: Atom,
    ) -> String {
        let w = hidden(conn).unwrap();
        conn.convert_selection(w, selection, utf8, prop, CURRENT_TIME)
            .unwrap();
        conn.flush().unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            assert!(Instant::now() < deadline, "timed out reading selection");
            if let Some(Event::SelectionNotify(ev)) = conn.poll_for_event().unwrap()
                && ev.requestor == w
                && ev.selection == selection
            {
                assert_eq!(ev.property, prop, "selection conversion declined");
                let reply = conn
                    .get_property(true, w, prop, AtomEnum::ANY, 0, 1024)
                    .unwrap()
                    .reply()
                    .unwrap();
                let _ = conn.destroy_window(w).unwrap().check();
                return String::from_utf8(reply.value).unwrap();
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn spawn_test_xvfb(screen: &str) -> (std::process::Child, u32, String) {
        static TEST_DISPLAYFD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let (mut r_pipe, w_pipe) = std::io::pipe().unwrap();
        let wfd = w_pipe.as_raw_fd();
        let xvfb = {
            let _guard = TEST_DISPLAYFD_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            fcntl_setfd(&w_pipe, FdFlags::empty()).unwrap();
            let child = Command::new("/usr/bin/Xvfb")
                .args([
                    "-displayfd",
                    &wfd.to_string(),
                    "-nolisten",
                    "tcp",
                    "-noreset",
                    "-screen",
                    "0",
                    screen,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            drop(w_pipe);
            child
        };
        let mut buf = Vec::new();
        let mut byte = [0u8; 16];
        while !buf.contains(&b'\n') {
            let n = r_pipe.read(&mut byte).unwrap();
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&byte[..n]);
        }
        let disp: u32 = std::str::from_utf8(&buf).unwrap().trim().parse().unwrap();
        let sock_path = format!("/tmp/.X11-unix/X{disp}");
        (xvfb, disp, sock_path)
    }

    #[tokio::test]
    async fn dual_clipboard_primary_sync_and_debounced_watch_stream() {
        if !Path::new("/usr/bin/Xvfb").is_file() {
            return;
        }
        let (mut xvfb, _disp, sock_path) = spawn_test_xvfb("320x240x24");

        let connect_x11 = || {
            let stream = UnixStream::connect(&sock_path).unwrap();
            let (ds, _) = DefaultStream::from_unix_stream(stream).unwrap();
            RustConnection::connect_to_stream(ds, 0).unwrap()
        };

        let svc = Service::start(connect_x11()).unwrap();
        let peer_x11 = connect_x11();
        let atoms = Atoms::new(&peer_x11).unwrap().reply().unwrap();
        let primary = Atom::from(AtomEnum::PRIMARY);
        let (_alive_tx, active_rx) = watch::channel(true);
        let epoch = 7u64;

        // 1) Start a persistent Clipboard::Watch stream first
        let (watch_client_io, watch_server_io) = tokio::io::duplex(65536);
        let mut watch_client = Wire::new(watch_client_io);
        let mut watch_server = Wire::new(watch_server_io);
        let svc_watch = svc.clone();
        let active_watch = active_rx.clone();
        let watch_task = tokio::spawn(async move {
            svc_watch
                .serve(&mut watch_server, epoch, active_watch)
                .await
        });
        watch_client
            .send(&Clipboard::Watch.encode(epoch).unwrap())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;

        // 2) Client -> Server Write("win\r\nmiddle") claims BOTH CLIPBOARD and PRIMARY without echoing on Watch
        {
            let (c_io, s_io) = tokio::io::duplex(65536);
            let (mut c_wire, mut s_wire) = (Wire::new(c_io), Wire::new(s_io));
            let svc_w = svc.clone();
            let act_w = active_rx.clone();
            let serve_fut =
                tokio::spawn(async move { svc_w.serve(&mut s_wire, epoch, act_w).await });
            c_wire
                .send(
                    &Clipboard::Write("win\r\nmiddle".into())
                        .encode(epoch)
                        .unwrap(),
                )
                .await
                .unwrap();
            let resp = Clipboard::decode(c_wire.read(TEXT_LIMIT).await.unwrap(), epoch).unwrap();
            assert_eq!(resp, Clipboard::Done);
            serve_fut.await.unwrap().unwrap();
        }
        assert_eq!(
            read_x11_selection(
                &peer_x11,
                atoms.CLIPBOARD,
                atoms.UTF8_STRING,
                atoms._XBRIDGE_DATA
            ),
            "win\nmiddle"
        );
        assert_eq!(
            read_x11_selection(&peer_x11, primary, atoms.UTF8_STRING, atoms._XBRIDGE_DATA),
            "win\nmiddle"
        );

        // Ensure our own Write was NOT echoed to Watch!
        assert!(
            tokio::time::timeout(Duration::from_millis(80), watch_client.read(TEXT_LIMIT))
                .await
                .is_err(),
            "X-Bridge echoed its own Clipboard::Write onto Watch stream"
        );

        // 3) Spawn an X11 owner thread simulating rapid PRIMARY drag updates ("drag-1", "drag-2", "drag-final")
        //    followed by clearing CLIPBOARD so Read falls back to PRIMARY.
        let sock_for_thread = sock_path.clone();
        let owner_handle = std::thread::spawn(move || {
            let stream = UnixStream::connect(&sock_for_thread).unwrap();
            let (ds, _) = DefaultStream::from_unix_stream(stream).unwrap();
            let c = RustConnection::connect_to_stream(ds, 0).unwrap();
            let a = Atoms::new(&c).unwrap().reply().unwrap();
            let w = hidden(&c).unwrap();
            let prim = Atom::from(AtomEnum::PRIMARY);

            // Clear CLIPBOARD so only PRIMARY is owned externally
            c.set_selection_owner(NONE, a.CLIPBOARD, CURRENT_TIME)
                .unwrap()
                .check()
                .unwrap();

            let mut current_text = String::new();
            for step in ["drag-1", "drag-2", "drag-final"] {
                current_text = step.to_owned();
                c.set_selection_owner(w, prim, CURRENT_TIME)
                    .unwrap()
                    .check()
                    .unwrap();
                std::thread::sleep(Duration::from_millis(25));
            }

            let until = Instant::now() + Duration::from_millis(600);
            while Instant::now() < until {
                while let Some(ev) = c.poll_for_event().unwrap() {
                    if let Event::SelectionRequest(req) = ev {
                        let prop = if req.property == NONE {
                            req.target
                        } else {
                            req.property
                        };
                        let ok = if req.target == a.TARGETS {
                            let types = [a.TARGETS, a.UTF8_STRING];
                            c.change_property32(
                                PropMode::REPLACE,
                                req.requestor,
                                prop,
                                AtomEnum::ATOM,
                                &types,
                            )
                            .unwrap()
                            .check()
                            .is_ok()
                        } else if req.target == a.UTF8_STRING {
                            c.change_property8(
                                PropMode::REPLACE,
                                req.requestor,
                                prop,
                                a.UTF8_STRING,
                                current_text.as_bytes(),
                            )
                            .unwrap()
                            .check()
                            .is_ok()
                        } else {
                            false
                        };
                        let notify = SelectionNotifyEvent {
                            response_type: SELECTION_NOTIFY_EVENT,
                            sequence: 0,
                            time: req.time,
                            requestor: req.requestor,
                            selection: req.selection,
                            target: req.target,
                            property: if ok { prop } else { NONE },
                        };
                        c.send_event(false, req.requestor, EventMask::NO_EVENT, notify)
                            .unwrap()
                            .ignore_error();
                        c.flush().unwrap();
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });

        // Watch should receive ONLY the settled debounced PRIMARY value "drag-final"!
        let pushed_pkt =
            tokio::time::timeout(Duration::from_secs(2), watch_client.read(TEXT_LIMIT))
                .await
                .expect("timed out waiting for Watch push")
                .unwrap();
        let pushed = Clipboard::decode(pushed_pkt, epoch).unwrap();
        assert_eq!(pushed, Clipboard::Value("drag-final".into()));

        // Manual Clipboard::Read should also fall back to PRIMARY ("drag-final") since CLIPBOARD is unowned!
        {
            let (c_io, s_io) = tokio::io::duplex(65536);
            let (mut c_wire, mut s_wire) = (Wire::new(c_io), Wire::new(s_io));
            let svc_r = svc.clone();
            let act_r = active_rx.clone();
            let serve_fut =
                tokio::spawn(async move { svc_r.serve(&mut s_wire, epoch, act_r).await });
            c_wire
                .send(&Clipboard::Read.encode(epoch).unwrap())
                .await
                .unwrap();
            let resp = Clipboard::decode(c_wire.read(TEXT_LIMIT).await.unwrap(), epoch).unwrap();
            assert_eq!(resp, Clipboard::Value("drag-final".into()));
            serve_fut.await.unwrap().unwrap();
        }

        owner_handle.join().unwrap();
        drop(_alive_tx);
        let _ = watch_task.await;
        drop(svc);
        drop(peer_x11);
        let _ = xvfb.kill();
        let _ = xvfb.wait();
        let _ = std::fs::remove_file(&sock_path);
    }

    #[test]
    fn owner_wait_wakes_immediately_on_job_and_shutdown() {
        if !Path::new("/usr/bin/Xvfb").is_file() {
            return;
        }
        let (mut xvfb, _disp, sock_path) = spawn_test_xvfb("160x120x24");
        let stream = UnixStream::connect(&sock_path).unwrap();
        let (ds, _) = DefaultStream::from_unix_stream(stream).unwrap();
        let conn = RustConnection::connect_to_stream(ds, 0).unwrap();

        let (mut wake_tx, wake_rx) = UnixStream::pair().unwrap();
        let (updates_tx, _updates_rx) = watch::channel((0u64, String::new()));
        let mut owner = Owner::new(conn, wake_rx, updates_tx).unwrap();

        // 1) During a background watch read, a job wake aborts wait() in well under 3s.
        owner.in_watch = true;
        let start = Instant::now();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            wake_tx.write_all(&[1]).unwrap();
            wake_tx
        });
        let err = owner
            .wait(Instant::now() + SELECTION_WAIT, |_| false)
            .unwrap_err();
        let elapsed = start.elapsed();
        assert!(err.to_string().contains("job pending"), "{err:#}");
        assert!(elapsed < Duration::from_millis(500), "took {elapsed:?}");
        assert!(owner.pending_wake);
        let wake_tx = writer.join().unwrap();

        // 2) Shutdown wakes wait() immediately even during an active job.
        owner.in_watch = false;
        owner.pending_wake = false;
        let start = Instant::now();
        let closer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            drop(wake_tx);
        });
        let err = owner
            .wait(Instant::now() + SELECTION_WAIT, |_| false)
            .unwrap_err();
        let elapsed = start.elapsed();
        assert!(err.to_string().contains("shutdown"), "{err:#}");
        assert!(elapsed < Duration::from_millis(500), "took {elapsed:?}");
        assert!(owner.shutdown);
        closer.join().unwrap();

        let _ = xvfb.kill();
        let _ = xvfb.wait();
        let _ = std::fs::remove_file(&sock_path);
    }

    #[tokio::test]
    async fn dlp_clipboard_policies_enforce_c2s_s2c_and_disabled() -> Result<()> {
        use crate::audit::AuditLogger;
        use serde_json::Value;
        use xb_protocol::control::{ClipboardPolicy, FilePolicy};

        let (jobs, _rx) = mpsc::sync_channel(8);
        let (wake, _read) = UnixStream::pair()?;
        let (_updates_tx, updates) = watch::channel((0u64, String::new()));
        let svc = Service {
            jobs,
            wake: Arc::new(wake),
            updates,
        };
        let (_alive_tx, active_rx) = watch::channel(true);
        let (audit, buf) = AuditLogger::memory(Some("cad01"));
        let ctx = DlpAuditContext {
            audit,
            user: Some("alice".into()),
            peer: Some("10.0.0.2".into()),
            session: Some("11111111111111111111111111111111".into()),
        };
        let epoch = 9u64;

        // c2s-only blocks Read -> Unsupported and Watch -> immediate clean Ok(())
        let c2s = DlpPolicy {
            clipboard: ClipboardPolicy::ClientToServerOnly,
            files: FilePolicy::Bidirectional,
        };
        {
            let (c_io, s_io) = tokio::io::duplex(4096);
            let (mut c_wire, mut s_wire) = (Wire::new(c_io), Wire::new(s_io));
            let svc_r = svc.clone();
            let act_r = active_rx.clone();
            let ctx_r = ctx.clone();
            let fut = tokio::spawn(async move {
                svc_r
                    .serve_with_policy(&mut s_wire, epoch, act_r, c2s, &ctx_r)
                    .await
            });
            c_wire.send(&Clipboard::Read.encode(epoch)?).await?;
            let resp = Clipboard::decode(c_wire.read(TEXT_LIMIT).await?, epoch)?;
            assert_eq!(resp, Clipboard::Unsupported);
            fut.await??;
        }
        {
            let (c_io, s_io) = tokio::io::duplex(4096);
            let (mut c_wire, mut s_wire) = (Wire::new(c_io), Wire::new(s_io));
            let svc_w = svc.clone();
            let act_w = active_rx.clone();
            let ctx_w = ctx.clone();
            let fut = tokio::spawn(async move {
                let res = svc_w
                    .serve_with_policy(&mut s_wire, epoch, act_w, c2s, &ctx_w)
                    .await;
                let _ = s_wire.finish().await;
                res
            });
            c_wire.send(&Clipboard::Watch.encode(epoch)?).await?;
            assert!(c_wire.read(TEXT_LIMIT).await.is_err());
            fut.await??;
        }

        // s2c-only blocks Write -> Unsupported
        let s2c = DlpPolicy {
            clipboard: ClipboardPolicy::ServerToClientOnly,
            files: FilePolicy::Bidirectional,
        };
        {
            let (c_io, s_io) = tokio::io::duplex(4096);
            let (mut c_wire, mut s_wire) = (Wire::new(c_io), Wire::new(s_io));
            let svc_wr = svc.clone();
            let act_wr = active_rx.clone();
            let ctx_wr = ctx.clone();
            let fut = tokio::spawn(async move {
                svc_wr
                    .serve_with_policy(&mut s_wire, epoch, act_wr, s2c, &ctx_wr)
                    .await
            });
            c_wire
                .send(&Clipboard::Write("secret".into()).encode(epoch)?)
                .await?;
            let resp = Clipboard::decode(c_wire.read(TEXT_LIMIT).await?, epoch)?;
            assert_eq!(resp, Clipboard::Unsupported);
            fut.await??;
        }

        let raw = String::from_utf8(buf.lock().unwrap().clone())?;
        let lines: Vec<Value> = raw
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["details"]["operation"], "read");
        assert_eq!(lines[0]["details"]["policy"], "c2s-only");
        assert_eq!(lines[1]["details"]["operation"], "watch");
        assert_eq!(lines[1]["details"]["policy"], "c2s-only");
        assert_eq!(lines[2]["details"]["operation"], "write");
        assert_eq!(lines[2]["details"]["policy"], "s2c-only");
        Ok(())
    }
}
