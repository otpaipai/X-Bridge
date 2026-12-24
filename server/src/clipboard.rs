//! Text-only X11 CLIPBOARD bridge. The owner belongs to the session, not to
//! a connection. No PRIMARY access, clipboard history, or automatic reads.
use anyhow::{Result, bail, ensure};
use rustix::event::{PollFd, PollFlags, poll};
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};
use tokio::sync::{oneshot, watch};
use x11rb::{
    CURRENT_TIME, NONE,
    connection::{Connection, RequestConnection},
    protocol::{Event, xproto::*},
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};
use xb_protocol::exchange::{Clipboard, TEXT_LIMIT, text};
use xb_transport::Wire;

const SELECTION_WAIT: Duration = Duration::from_secs(3);

x11rb::atom_manager! {
    Atoms: Cookie {
        CLIPBOARD, TARGETS, TIMESTAMP, UTF8_STRING, TEXT, INCR,
        PLAIN: b"text/plain",
        PLAIN_UTF8: b"text/plain;charset=utf-8",
        _XBRIDGE_DATA,
    }
}

#[derive(Clone)]
pub struct Service {
    jobs: mpsc::SyncSender<Job>,
    wake: Arc<UnixStream>,
}
struct Job {
    request: Clipboard,
    active: watch::Receiver<bool>,
    reply: oneshot::Sender<Clipboard>,
}
impl Service {
    pub fn start(conn: RustConnection) -> Result<Self> {
        let (jobs, rx) = mpsc::sync_channel(2);
        let (wake, read) = UnixStream::pair()?;
        let mut owner = Owner::new(conn)?;
        std::thread::Builder::new()
            .name("xb-clipboard".into())
            .spawn(move || {
                // The socket pair is closed by the last Service. Detached desktops
                // sleep in poll and continue to answer X11 applications on demand.
                let _ = owner.run(read, rx);
            })?;
        Ok(Self {
            jobs,
            wake: Arc::new(wake),
        })
    }

    pub async fn serve(
        &self,
        wire: &mut Wire,
        epoch: u64,
        active: watch::Receiver<bool>,
    ) -> Result<()> {
        let request = Clipboard::decode(wire.read(TEXT_LIMIT).await?, epoch)?;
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
    atoms: Atoms,
    window: Window,
    content: Option<String>,
    timestamp: Timestamp,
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
    fn new(conn: RustConnection) -> Result<Self> {
        let atoms = Atoms::new(&conn)?.reply()?;
        let window = hidden(&conn)?;
        // This private Xvfb supports BIG-REQUESTS. A maximum-sized outgoing
        // selection fits one ChangeProperty. Other owners can still send INCR.
        ensure!(
            conn.maximum_request_bytes() >= TEXT_LIMIT + 32,
            "X11 request bound too small"
        );
        Ok(Self {
            conn,
            window,
            atoms,
            content: None,
            timestamp: CURRENT_TIME,
        })
    }

    fn run(&mut self, mut wake: UnixStream, rx: mpsc::Receiver<Job>) -> Result<()> {
        loop {
            while let Some(e) = self.conn.poll_for_event()? {
                self.dispatch(e)?;
            }
            self.conn.flush()?;
            let mut fds = [
                PollFd::new(self.conn.stream(), PollFlags::IN),
                PollFd::new(&wake, PollFlags::IN),
            ];
            rustix::io::retry_on_intr(|| poll(&mut fds, None))?;
            if !fds[1].revents().is_empty() {
                if wake.read(&mut [0])? == 0 {
                    return Ok(());
                }
                let Job {
                    request,
                    active,
                    reply,
                } = rx.recv()?;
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
                if *active.borrow() {
                    let _ = reply.send(result.unwrap_or(Clipboard::Unsupported));
                }
            }
        }
    }

    fn dispatch(&mut self, event: Event) -> Result<()> {
        match event {
            Event::SelectionClear(e)
                if e.owner == self.window && e.selection == self.atoms.CLIPBOARD =>
            {
                self.content = None;
            }
            Event::SelectionRequest(e)
                if e.owner == self.window && e.selection == self.atoms.CLIPBOARD =>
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
            let left = end.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "selection timeout");
            if let Some(event) = self.conn.poll_for_event()? {
                if accept(&event) {
                    return Ok(event);
                }
                self.dispatch(event)?;
                continue;
            }
            let mut fds = [PollFd::new(self.conn.stream(), PollFlags::IN)];
            let limit = left.try_into()?;
            rustix::io::retry_on_intr(|| poll(&mut fds, Some(&limit)))?;
        }
    }

    fn owner(&self) -> Result<Window> {
        Ok(self
            .conn
            .get_selection_owner(self.atoms.CLIPBOARD)?
            .reply()?
            .owner)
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
        let set = {
            let current = active.borrow();
            ensure!(*current && !reply.is_closed(), "clipboard request expired");
            self.conn
                .set_selection_owner(w, self.atoms.CLIPBOARD, event.time)?
        };
        set.check()?;
        ensure!(self.owner()? == w, "lost clipboard ownership");
        self.timestamp = event.time;
        self.content = Some(s.replace("\r\n", "\n"));
        Ok(())
    }

    fn read(&mut self, end: Instant) -> Result<String> {
        let owner = self.owner()?;
        ensure!(owner != NONE, "no clipboard owner");
        if owner == self.window {
            return self
                .content
                .clone()
                .ok_or_else(|| anyhow::anyhow!("empty selection"));
        }
        // One fresh requestor per read. Late replies or abandoned INCR chunks
        // from a previous owner cannot be mistaken for a subsequent response.
        let w = hidden(&self.conn)?;
        let result = self.read_external(w, end);
        self.conn.destroy_window(w)?.check()?;
        ensure!(self.owner()? == owner, "owner changed while reading");
        result
    }

    fn convert(
        &mut self,
        w: Window,
        target: Atom,
        end: Instant,
        limit: usize,
    ) -> Result<GetPropertyReply> {
        let prop = self.atoms._XBRIDGE_DATA;
        let selection = self.atoms.CLIPBOARD;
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

    fn read_external(&mut self, w: Window, end: Instant) -> Result<String> {
        let targets = self.convert(w, self.atoms.TARGETS, end, 4096)?;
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
        let mut data = self.convert(w, target, end, TEXT_LIMIT)?;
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
