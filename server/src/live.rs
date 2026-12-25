mod cache;
mod moves;
mod render;
mod stats;
pub use render::{CompressionMode, RenderOptions};
mod window;

use crate::sessions::Lease;
use anyhow::{Context, Result, bail, ensure};
use render::Renderer;
use xb_protocol::window::{OPEN, Window};
use xb_protocol::{
    Packet, Size, Stamp,
    control::{Control, Denial, MAX_CONTROL},
    live::{INPUT, InputStream, parse_poll},
    parse_applied,
};
use xb_transport::{TRANSFER, Wire};

/// Keep one ordered reader. Consume input here even when the downstream
/// writer is blocked. Input cannot extend the current poll/ACK deadline.
async fn receive(
    wire: &mut Wire,
    lease: &Lease,
    inputs: &mut InputStream,
    size: Size,
    ready: bool,
    activity: Option<&tokio::sync::Notify>,
) -> Result<Packet> {
    let deadline = tokio::time::Instant::now() + TRANSFER;
    loop {
        let msg = tokio::time::timeout_at(deadline, wire.read(MAX_CONTROL)).await??;
        if msg.tag != INPUT {
            return Ok(msg);
        }
        ensure!(ready, "input before desktop baseline");
        let events = inputs.decode(&msg, size)?;
        if !lease.allows_input() {
            continue;
        }
        let device = lease.display.clone().context("no live display")?;
        let active = lease.active.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let mut display = device.lock().unwrap();
            // A failed concurrent write can cancel the reader while this job
            // is queued. Never inject into a later controller's desktop.
            ensure!(*active.borrow(), "retired input stream");
            display.input(&events)
        })
        .await??;
        if let Some(activity) = activity {
            activity.notify_one();
        }
    }
}

pub async fn serve(wire: &mut Wire, lease: &Lease, options: &RenderOptions) -> Result<Stamp> {
    let epoch = lease.info.epoch;
    let mut size = lease.info.size;
    let mut resized = false;
    let mut known_geometry = false;
    let display = lease.display.as_ref().context("no live display")?;
    let mut renderer = Renderer::new(epoch, options)?;
    let mut inputs = InputStream::new(epoch);
    let mut previous = Stamp { epoch, frame: 0 };
    let mut serial = 0;
    let mut paced = tokio::time::interval(std::time::Duration::from_millis(8));
    paced.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let ready = known_geometry && !resized;
        let msg = receive(wire, lease, &mut inputs, size, ready, None).await?;
        if msg.tag == OPEN {
            ensure!(ready, "window before desktop baseline");
            let stream = window::Stream {
                config: Window::parse(&msg, previous)?,
                adaptive: options.adaptive_window,
                base: previous,
                serial,
                size,
            };
            (renderer, previous, serial) = stream.run(wire, lease, &mut inputs, renderer).await?;
            continue;
        }
        match Control::decode(&msg) {
            Ok(Control::Detach(stamp)) => {
                ensure!(stamp == previous, "detach out of sequence");
                return Ok(stamp);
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
                        .await??;
                if actual != size {
                    lease.resized(actual).map_err(|e| anyhow::anyhow!("{e}"))?;
                    inputs.resized()?;
                    known_geometry = false;
                    size = actual;
                    resized = true;
                }
                wire.control(Control::Resized(previous, size)).await?;
                continue;
            }
            _ => {}
        }
        let events = parse_poll(&msg, previous, size)?;
        ensure!(
            !resized || events.is_empty(),
            "input before resize baseline"
        );
        paced.tick().await;
        let writer = wire.writer();
        let (expect_ack, decision) = tokio::sync::oneshot::channel();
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
                return Ok::<_, anyhow::Error>(None);
            }
            let packet = receive(wire, lease, &mut inputs, size, ready, None).await?;
            Ok(Some(parse_applied(&packet)?))
        };
        let ((next, sent, reset, bytes, started), ack) =
            tokio::try_join!(transmit, acknowledgement)?;
        resized = false;
        renderer = next;
        let Some((stamp, success)) = ack else {
            ensure!(sent == previous, "missing acknowledgement");
            continue;
        };
        ensure!(stamp == sent, "unexpected acknowledgement");
        if success {
            renderer.observe_rate(bytes, started.elapsed());
            if let Some(delivered_size) = renderer.last_size()
                && delivered_size != size
            {
                size = delivered_size;
                inputs.resized()?;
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
