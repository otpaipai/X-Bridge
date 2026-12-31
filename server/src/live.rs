mod cache;
mod moves;
pub(crate) mod render;
mod stats;
pub use render::{CompressionMode, RenderOptions};
mod window;

use crate::sessions::Lease;
use anyhow::{Context, Result, bail, ensure};
use render::Renderer;
use window::WindowOutcome;
use xb_protocol::window::{OPEN, Window};
use xb_protocol::{
    Packet, Size, Stamp,
    control::{Control, Denial, MAX_CONTROL},
    live::{INPUT, InputStream, parse_poll},
    parse_applied,
};
use xb_transport::{TRANSFER, Wire};

pub enum LiveOutcome {
    Detached(Stamp),
    Completed(Stamp),
    Evicted,
}

pub(super) enum ReceiveEvent {
    Packet(Packet),
    Evicted,
    Finished,
}

struct SessionInputs {
    stream: InputStream,
    injector: std::sync::Arc<std::sync::Mutex<crate::display::Injector>>,
}

/// Keep one ordered reader. Consume input here even when the downstream
/// writer is blocked. Input cannot extend the current poll/ACK deadline.
async fn receive(
    wire: &mut Wire,
    lease: &Lease,
    inputs: &mut SessionInputs,
    size: Size,
    ready: bool,
    check_finished: bool,
    activity: Option<&window::Activity>,
) -> Result<ReceiveEvent> {
    let mut active_rx = lease.active.clone();
    if !*active_rx.borrow() {
        return Ok(ReceiveEvent::Evicted);
    }
    let deadline = tokio::time::Instant::now() + TRANSFER;
    let mut finish_poll = tokio::time::interval(std::time::Duration::from_millis(100));
    finish_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Consume immediate first tick so we don't lock display redundantly before reading.
    finish_poll.tick().await;
    loop {
        let msg = tokio::select! {
            biased;
            changed = active_rx.changed() => {
                if changed.is_err() || !*active_rx.borrow() {
                    return Ok(ReceiveEvent::Evicted);
                }
                continue;
            }
            _ = finish_poll.tick(), if check_finished => {
                if lease.display.as_ref().is_some_and(|d| d.lock().unwrap().finished()) {
                    return Ok(ReceiveEvent::Finished);
                }
                continue;
            }
            res = tokio::time::timeout_at(deadline, wire.read(MAX_CONTROL)) => match res {
                Ok(Ok(pkt)) => pkt,
                Ok(Err(e)) => {
                    if !*active_rx.borrow() {
                        return Ok(ReceiveEvent::Evicted);
                    }
                    return Err(e);
                }
                Err(e) => {
                    if !*active_rx.borrow() {
                        return Ok(ReceiveEvent::Evicted);
                    }
                    return Err(e.into());
                }
            },
        };
        if msg.tag != INPUT {
            return Ok(ReceiveEvent::Packet(msg));
        }
        ensure!(ready, "input before desktop baseline");
        let raw_events = inputs.stream.decode(&msg, size)?;
        if !lease.allows_input() {
            continue;
        }
        let events = lease.filter_input(&raw_events);
        if events.is_empty() {
            continue;
        }
        if let Some(activity) = activity {
            activity.observe(&events, tokio::time::Instant::now());
        }
        let device = inputs.injector.clone();
        let active = lease.active.clone();
        let injected = tokio::task::spawn_blocking(move || -> Result<()> {
            let mut injector = device.lock().unwrap();
            // A failed concurrent write can cancel the reader while this job
            // is queued. Never inject into a later controller's desktop.
            ensure!(*active.borrow(), "retired input stream");
            injector.input(&events)
        })
        .await?;
        if let Err(e) = injected {
            if !*lease.active.borrow() {
                return Ok(ReceiveEvent::Evicted);
            }
            if check_finished
                && lease
                    .display
                    .as_ref()
                    .is_some_and(|d| d.lock().unwrap().finished())
            {
                return Ok(ReceiveEvent::Finished);
            }
            return Err(e);
        }
        if let Some(activity) = activity {
            activity.ready.notify_one();
        }
    }
}

pub async fn serve(wire: &mut Wire, lease: &Lease, options: &RenderOptions) -> Result<LiveOutcome> {
    let epoch = lease.info.epoch;
    let mut size = lease.info.size;
    let mut resized = false;
    let mut known_geometry = false;
    let display = lease.display.as_ref().context("no live display")?;
    let mut renderer = Renderer::new(epoch, options, wire.negotiated())?;
    let mut inputs = SessionInputs {
        stream: InputStream::new(epoch),
        injector: display.lock().unwrap().injector.clone(),
    };
    let mut previous = Stamp { epoch, frame: 0 };
    let mut serial = 0;
    let mut paced = tokio::time::interval(std::time::Duration::from_millis(8));
    paced.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let ready = known_geometry && !resized;
        let msg = match receive(wire, lease, &mut inputs, size, ready, ready, None).await? {
            ReceiveEvent::Packet(pkt) => pkt,
            ReceiveEvent::Evicted => return Ok(LiveOutcome::Evicted),
            ReceiveEvent::Finished => {
                let _ = wire.control(Control::Complete(previous)).await;
                return Ok(LiveOutcome::Completed(previous));
            }
        };
        if msg.tag == OPEN {
            ensure!(ready, "window before desktop baseline");
            let stream = window::Stream {
                config: Window::parse(&msg, previous)?,
                adaptive: options.adaptive_window,
                base: previous,
                serial,
                size,
            };
            match stream.run(wire, lease, &mut inputs, renderer).await? {
                WindowOutcome::Drained(next_renderer, next_prev, next_serial) => {
                    renderer = *next_renderer;
                    previous = next_prev;
                    serial = next_serial;
                    continue;
                }
                WindowOutcome::Evicted => return Ok(LiveOutcome::Evicted),
                WindowOutcome::Completed(done_stamp) => {
                    return Ok(LiveOutcome::Completed(done_stamp));
                }
            }
        }
        match Control::decode(&msg) {
            Ok(Control::Detach(stamp)) => {
                ensure!(stamp == previous, "detach out of sequence");
                return Ok(LiveOutcome::Detached(stamp));
            }
            Ok(Control::Authorize(stamp)) => {
                ensure!(stamp == previous, "authorization out of sequence");
                if lease.is_shadow() {
                    wire.control(Control::Denied(Denial::Forbidden)).await?;
                } else {
                    wire.control(Control::Granted(lease.ticket.clone())).await?;
                }
                continue;
            }
            Ok(Control::SetShadowAccess(stamp, access)) => {
                ensure!(stamp == previous, "shadow access out of sequence");
                match lease.set_shadow_access(access) {
                    Ok(()) => {
                        wire.control(Control::ShadowAccessChanged(previous, access))
                            .await?;
                    }
                    Err(denied) => {
                        wire.control(Control::Denied(denied)).await?;
                    }
                }
                continue;
            }
            Ok(Control::Resize(stamp, requested)) => {
                ensure!(stamp == previous, "resize out of sequence");
                if lease.is_shadow() {
                    wire.control(Control::Denied(Denial::Forbidden)).await?;
                    continue;
                }
                let device = display.clone();
                let actual =
                    tokio::task::spawn_blocking(move || device.lock().unwrap().resize(requested))
                        .await?;
                let actual = match actual {
                    Ok(sz) => sz,
                    Err(e) => {
                        if !*lease.active.borrow() {
                            return Ok(LiveOutcome::Evicted);
                        }
                        if display.lock().unwrap().finished() {
                            let _ = wire.control(Control::Complete(previous)).await;
                            return Ok(LiveOutcome::Completed(previous));
                        }
                        return Err(e);
                    }
                };
                if actual != size {
                    lease.resized(actual).map_err(|e| anyhow::anyhow!("{e}"))?;
                    inputs.stream.resized()?;
                    known_geometry = false;
                    size = actual;
                    resized = true;
                }
                wire.control(Control::Resized(previous, size)).await?;
                continue;
            }
            _ => {}
        }
        let raw_events = parse_poll(&msg, previous, size)?;
        ensure!(
            !resized || raw_events.is_empty(),
            "input before resize baseline"
        );
        let events = if lease.allows_input() {
            lease.filter_input(&raw_events)
        } else {
            Vec::new()
        };
        paced.tick().await;
        let writer = wire.writer();
        let (expect_ack, decision) = tokio::sync::oneshot::channel();
        let outcome = {
            let transmit = async {
                let (renderer, update) = renderer
                    .prepare(
                        lease,
                        previous,
                        resized,
                        events,
                        render::Sample::Poll(expect_ack),
                    )
                    .await?;
                let bytes = update.bytes();
                let started = std::time::Instant::now();
                update.send(&writer).await?;
                Ok::<_, anyhow::Error>((renderer, update.image.stamp, update.reset, bytes, started))
            };
            let acknowledgement = async {
                // A no-change poll has no ACK. Its next upstream packet belongs
                // to the normal control loop and must never be read speculatively.
                if decision.await.is_err() {
                    return Ok::<_, anyhow::Error>(AckOutcome::NoChange);
                }
                match receive(wire, lease, &mut inputs, size, ready, false, None).await? {
                    ReceiveEvent::Packet(packet) => Ok(AckOutcome::Ack(parse_applied(&packet)?)),
                    ReceiveEvent::Evicted | ReceiveEvent::Finished => Ok(AckOutcome::Evicted),
                }
            };
            let mut active_evict = lease.active.clone();
            let mut tx_done = None;
            let mut ack_done = None;
            tokio::pin!(transmit);
            tokio::pin!(acknowledgement);
            loop {
                if tx_done.is_some()
                    && ack_done.is_some()
                    && let (Some(tx), Some(ack)) = (tx_done.take(), ack_done.take())
                {
                    break Ok((tx, ack));
                }
                tokio::select! {
                    biased;
                    changed = active_evict.changed() => {
                        if changed.is_err() || !*active_evict.borrow() {
                            return Ok(LiveOutcome::Evicted);
                        }
                    }
                    res = &mut transmit, if tx_done.is_none() => match res {
                        Ok(val) => tx_done = Some(val),
                        Err(e) => break Err(e),
                    },
                    res = &mut acknowledgement, if ack_done.is_none() => match res {
                        Ok(AckOutcome::Evicted) => return Ok(LiveOutcome::Evicted),
                        Ok(ack) => ack_done = Some(ack),
                        Err(e) => break Err(e),
                    },
                }
            }
        };
        let ((next, sent, reset, bytes, started), ack) = match outcome {
            Ok(pair) => pair,
            Err(e) => {
                if !*lease.active.borrow() {
                    return Ok(LiveOutcome::Evicted);
                }
                if display.lock().unwrap().finished() {
                    let _ = wire.control(Control::Complete(previous)).await;
                    return Ok(LiveOutcome::Completed(previous));
                }
                return Err(e);
            }
        };
        resized = false;
        renderer = next;
        let (stamp, success) = match ack {
            AckOutcome::Evicted => return Ok(LiveOutcome::Evicted),
            AckOutcome::NoChange => {
                ensure!(sent == previous, "missing acknowledgement");
                continue;
            }
            AckOutcome::Ack(pair) => pair,
        };
        ensure!(stamp == sent, "unexpected acknowledgement");
        if success {
            renderer.observe_rate(bytes, started.elapsed());
            if let Some(delivered_size) = renderer.last_size()
                && delivered_size != size
            {
                size = delivered_size;
                inputs.stream.resized()?;
            }
        }
        known_geometry |= success;
        if !success && reset {
            bail!("full reset rejected");
        }
        previous = if success {
            stamp
        } else {
            Stamp { epoch, frame: 0 }
        };
    }
}

enum AckOutcome {
    NoChange,
    Ack((Stamp, bool)),
    Evicted,
}
