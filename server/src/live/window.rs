//! One capture producer and one ordered reader. The queue stores accounting
//! only. No past packet bodies or desktop snapshots are retained for retries.
mod drag;
mod feedback;
use super::{
    ReceiveEvent, receive,
    render::{Renderer, Sample, Update},
    stats::Flow,
};
use crate::{display::Wake, sessions::Lease};
use anyhow::{Result, ensure};
pub(super) use drag::Activity;
use feedback::Feedback;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    sync::Notify,
    time::{Instant, sleep_until},
};
use xb_protocol::{
    Size, Stamp,
    control::Control,
    live::RateEstimator,
    window::{Receipt, Window},
};
use xb_transport::Wire;

const HIGH_WATER: usize = 512 * 1024;
const LAN_HIGH_WATER: usize = 4 * 1024 * 1024;
const LAN_HARD_WATER: usize = 16 * 1024 * 1024;
const LAN_LARGE_INFLIGHT: usize = 2;
const LAN_MIN_BPS: u64 = 20_000_000;
const LAN_MAX_RTT_US: u64 = 10_000;
const MIN_SOFT_WATER: usize = 16 * 1024;
const QUIET: u8 = 4;
const HEARTBEAT: Duration = Duration::from_millis(128);

/// Damage from a title bar or exposed background can arrive just ahead of
/// CopyWindow. Sampling there on every other tick delivers two positions in
/// one reply, followed by a reply with no movement. Both look like frames.
/// Retarget the periodic clock only after seeing this twice in eight slots.
#[derive(Default)]
struct MovePhase {
    no_move: bool,
    bursts: u8,
    hold: u8,
}

impl MovePhase {
    fn observe(&mut self, groups: usize) -> bool {
        self.bursts = (self.bursts << 1) | u8::from(self.no_move && groups >= 2);
        self.no_move = groups == 0;
        if self.hold != 0 {
            self.hold -= 1;
            return false;
        }
        if self.bursts.count_ones() < 2 {
            return false;
        }
        self.bursts = 0;
        self.hold = 16;
        true
    }
}

/// This is the latest time to sample if the previous publication was
/// armed but no damage has arrived yet. During motion a small grace
/// avoids sampling just before a periodic application submits its image.
/// Do not shift subsequent deadlines on each such short wait.
fn grace(quiet: u8, period: Duration) -> Duration {
    if quiet >= QUIET {
        HEARTBEAT.saturating_sub(period)
    } else {
        (period / 4).min(Duration::from_millis(4))
    }
}

/// After a quiet interval the previous response was only a heartbeat.
/// Real damage can cut the next wait short even if it arrives just after
/// that heartbeat. Input without damage must still respect the period.
fn input_deadline(now: Instant, due: Instant, heartbeat: Instant) -> Instant {
    (now + Duration::from_millis(2)).clamp(due, heartbeat)
}

#[allow(clippy::too_many_arguments)]
async fn await_sample(
    due: Instant,
    period: Duration,
    quiet: u8,
    signal: Option<&Wake>,
    activity: &Notify,
    assist_watch: &mut tokio::sync::watch::Receiver<Vec<(u64, xb_protocol::live::AssistEntry)>>,
    queue: &Mutex<Queue>,
    convergence_deadline: Option<std::time::Instant>,
) -> Result<Instant> {
    let draining = || queue.lock().unwrap().draining;
    let conv_at = convergence_deadline.map(Instant::from_std);
    let Some(signal) = signal.filter(|_| !draining()) else {
        let wait = conv_at.map_or(due, |c| due.min(c));
        if wait > Instant::now() {
            tokio::select! {
                _ = sleep_until(wait) => {}
                _ = assist_watch.changed() => return Ok(Instant::now()),
            }
        }
        return Ok(if conv_at.is_some_and(|c| c <= due) {
            Instant::now()
        } else {
            due
        });
    };
    let resting = quiet >= QUIET;
    if !resting && due > Instant::now() {
        let wait = conv_at.map_or(due, |c| due.min(c));
        sleep_until(wait).await;
    }
    if draining() {
        return Ok(due);
    }
    let mut latest = due + grace(quiet, period);
    if let Some(c) = conv_at {
        latest = latest.min(c);
    }
    if latest <= Instant::now() {
        return Ok(Instant::now());
    }
    tokio::select! {
        biased;
        result = signal.changed() => result?,
        _ = assist_watch.changed() => return Ok(Instant::now()),
        _ = activity.notified() => {
            if resting && !draining() {
                // The input stream can be handled before the X application
                // draws. Give the write a short head start. Cursor-only input
                // still gets a bounded response, with no spin on key repeats.
                let until = input_deadline(Instant::now(), due, latest);
                tokio::select! {
                    result = signal.changed() => result?,
                    _ = sleep_until(until) => {},
                }
            }
        },
        _ = sleep_until(latest) => {},
    }
    Ok(if resting || conv_at.is_some_and(|c| c <= Instant::now()) {
        Instant::now()
    } else {
        due
    })
}

fn wall_us() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_micros() as u64
}

#[derive(Clone, Copy)]
struct Flight {
    stamp: Stamp,
    bytes: usize,
    reset: bool,
    changed: bool,
    issued: Option<Instant>,
    send_us: u64,
}

struct Queue {
    applied: super::stats::Application,
    refresh: Option<drag::Refresh>,
    // Credits include issued responses and those still to be sampled.
    credits: usize,
    period_ms: u64,
    confirmed: Stamp,
    tail: Stamp,
    serial: u64,
    inflight: VecDeque<Flight>,
    bytes: usize,
    invalid: bool,
    draining: bool,
    feedback: Option<Feedback>,
    rate: Option<Arc<Mutex<RateEstimator>>>,
}

impl Queue {
    fn new(window: Window, confirmed: Stamp, serial: u64) -> Self {
        Self {
            applied: super::stats::Application::default(),
            refresh: None,
            credits: window.depth as usize,
            period_ms: u64::from(window.period_ms),
            confirmed,
            tail: confirmed,
            serial,
            inflight: VecDeque::new(),
            bytes: 0,
            invalid: false,
            draining: false,
            feedback: None,
            rate: None,
        }
    }

    fn lan_fast_path(&self) -> Option<(u64, u64)> {
        if self.draining || self.invalid {
            return None;
        }
        let f = self.feedback.as_ref()?;
        if f.limit < self.credits {
            return None;
        }
        let (bps, min_rtt_us) = self.rate.as_ref().and_then(|r| {
            let r = r.lock().ok()?;
            Some((r.estimated_bytes_per_sec()?, r.min_rtt_us()?))
        })?;
        if bps < LAN_MIN_BPS || min_rtt_us > LAN_MAX_RTT_US {
            return None;
        }
        Some((bps, min_rtt_us))
    }

    // Bound admitted backlog by BDP + target queueing time when adaptive pacing is
    // enabled so bursty updates (e.g. app startup splash) do not stall active drags
    // without starving higher-RTT links. On uncongested low-RTT LAN links, expand
    // the cap up to LAN_HIGH_WATER (paired with LAN_LARGE_INFLIGHT) so heavy frames
    // can overlap capture/encode with network/replay without piling up backlog.
    fn soft_high_water(&self) -> usize {
        if self.draining || self.feedback.is_none() {
            return HIGH_WATER;
        }
        let Some((bps, min_rtt_us)) = self.rate.as_ref().and_then(|r| {
            let r = r.lock().ok()?;
            Some((r.estimated_bytes_per_sec()?, r.min_rtt_us()))
        }) else {
            return HIGH_WATER;
        };
        let rtt_ms = (min_rtt_us.unwrap_or(0) / 1000).min(250);
        let target_queue_ms = (self.period_ms * 2).clamp(32, 64);
        let budget = (u128::from(bps) * u128::from(rtt_ms + target_queue_ms) / 1000) as usize;
        let cap = if self.lan_fast_path().is_some() {
            LAN_HIGH_WATER
        } else {
            HIGH_WATER
        };
        budget.clamp(MIN_SOFT_WATER, cap)
    }

    /// Byte budget for admitting the next frame. When exactly one frame is in
    /// flight on a proven fast low-latency LAN, allow one bounded overlapping
    /// frame up to `clamp(bps / 4, 4 MiB, 16 MiB)` so 4–6+ MB lossless pan/zoom
    /// frames overlap capture/encode with wire/replay without serializing or
    /// queuing more than two frames.
    fn admission_water(&self) -> usize {
        let base = self.soft_high_water();
        if self.inflight.len() == 1
            && let Some((bps, _)) = self.lan_fast_path()
        {
            let giant = (bps / 4).clamp(LAN_HIGH_WATER as u64, LAN_HARD_WATER as u64) as usize;
            return base.max(giant);
        }
        base
    }

    fn inflight_cap(&self) -> usize {
        if self.bytes > HIGH_WATER {
            self.limit().min(LAN_LARGE_INFLIGHT)
        } else {
            self.limit()
        }
    }

    fn limit(&self) -> usize {
        if self.draining {
            self.credits
        } else {
            self.feedback
                .as_ref()
                .map_or(self.credits, |f| f.limit.min(self.credits))
        }
    }

    fn available(&self) -> bool {
        self.inflight.len() < self.inflight_cap()
            && self.bytes < self.admission_water()
            && !self.inflight.back().is_some_and(|f| f.reset)
    }

    fn blocked(&self) -> u8 {
        let mut mask = 0;
        if self.inflight.len() >= self.credits {
            mask |= 1;
        } else if self.inflight.len() >= self.inflight_cap() {
            mask |= 2;
        }
        if self.bytes >= self.admission_water() {
            mask |= 4;
        }
        if self.inflight.back().is_some_and(|f| f.reset) {
            mask |= 8;
        }
        mask
    }

    fn is_congested(&self) -> bool {
        self.limit() < self.credits
            || self.inflight.len() >= self.limit()
            || self.bytes.saturating_mul(2) >= self.soft_high_water()
    }

    fn status(&self, flow: &mut Flow) {
        flow.applied = self.applied;
        flow.credits = self.credits;
        flow.limit = self.limit();
        flow.pending = self.inflight.len();
        flow.bytes = self.bytes;
        flow.congested = self.is_congested();
        if let Some(policy) = &self.feedback {
            (flow.last_us, flow.min_us) = policy.times();
        }
    }

    fn enqueue(&mut self, mut flight: Flight) -> Result<bool> {
        ensure!(
            flight.stamp.epoch == self.tail.epoch && flight.bytes > 0,
            "invalid update"
        );
        if flight.changed {
            ensure!(
                flight.stamp.frame > self.tail.frame
                    && (flight.reset || self.tail.frame.checked_add(1) == Some(flight.stamp.frame)),
                "wrong pipeline predecessor"
            );
        } else {
            ensure!(
                flight.stamp == self.tail && !flight.reset,
                "wrong idle stamp"
            );
        }
        // Serialize a large message or a new baseline. One whole legal frame
        // must always make progress, even when it exceeds the soft budget.
        // When crossing HIGH_WATER on a fast LAN, allow at most LAN_LARGE_INFLIGHT
        // overlapping frames so capture/encode hides wire/replay without runaway lag.
        let water = self.admission_water();
        let large_overlap = self.bytes.saturating_add(flight.bytes) > HIGH_WATER
            && self.inflight.len() >= LAN_LARGE_INFLIGHT;
        if !self.available()
            || (!self.inflight.is_empty()
                && (flight.reset || flight.bytes > water - self.bytes || large_overlap))
        {
            return Ok(false);
        }
        self.tail = flight.stamp;
        self.bytes += flight.bytes;
        // Record admission, never the time spent waiting for a free slot.
        // The interval includes writing and receiver replay, not scanout.
        flight.issued = (self.feedback.is_some() || self.rate.is_some()).then(Instant::now);
        flight.send_us = if self.rate.is_some() { wall_us() } else { 0 };
        self.inflight.push_back(flight);
        Ok(true)
    }

    fn acknowledge(&mut self, ack: Receipt) -> Result<()> {
        let next = self.inflight.front().ok_or(xb_protocol::Error::Ack)?;
        ensure!(
            ack.stamp == next.stamp && self.serial.checked_add(1) == Some(ack.serial),
            "pipeline acknowledgement out of sequence"
        );
        ensure!(
            !ack.renew || (ack.applied && !self.draining),
            "cannot renew a draining pipeline"
        );
        if self.invalid {
            ensure!(!ack.applied, "invalid dependency acknowledged");
        } else if !ack.applied {
            ensure!(
                next.changed && !next.reset,
                "rejected baseline or idle response"
            );
            self.invalid = true;
        }
        let now = Instant::now();
        self.refresh = drag::Refresh::from_ack(next.issued, now, ack);
        if next.changed {
            self.applied = super::stats::valid_client_process_us(
                ack.applied,
                ack.client_recv_us,
                ack.client_apply_us,
            )
            .map_or_else(super::stats::Application::default, |elapsed_us| {
                super::stats::Application {
                    frame: ack.stamp.frame,
                    elapsed_us,
                }
            });
        }
        if ack.applied
            && let (Some(rate), Some(start)) = (&self.rate, next.issued)
            && let Ok(mut r) = rate.lock()
        {
            let rtt_us = now
                .saturating_duration_since(start)
                .as_micros()
                .min(u128::from(u64::MAX)) as u64;
            let server_send_us = if ack.server_send_us != 0 {
                ack.server_send_us
            } else {
                next.send_us
            };
            if server_send_us != 0 && ack.client_recv_us != 0 {
                if next.bytes <= 1024 {
                    // Keep unloaded RTT floor calibrated for BDP soft-water sizing.
                    r.observe(next.bytes, rtt_us);
                }
                r.observe_one_way(next.bytes, server_send_us, ack.client_recv_us);
            } else {
                r.observe(next.bytes, rtt_us);
            }
        }
        if ack.renew
            && !next.reset
            && next.bytes < HIGH_WATER
            && let (Some(f), Some(start)) = (&mut self.feedback, next.issued)
        {
            f.observe_bytes(start, now, next.bytes, next.changed);
        }
        self.serial = ack.serial;
        self.bytes -= next.bytes;
        if !ack.renew {
            self.credits -= 1;
            self.draining = true;
        }
        self.confirmed = if self.invalid {
            Stamp {
                frame: 0,
                ..ack.stamp
            }
        } else {
            ack.stamp
        };
        self.inflight.pop_front();
        Ok(())
    }
}

pub(super) enum WindowOutcome {
    Drained(Box<Renderer>, Stamp, u64),
    Evicted,
    Completed(Stamp),
}

/// Adaptive windowing is enabled by default whenever the negotiated pipeline
/// depth is 3 or more, keeping legacy `--adaptive-window` callers compatible.
pub(super) fn adaptive_enabled(_flag: bool, config: Window) -> bool {
    config.depth >= 3
}

pub(super) struct Stream {
    pub config: Window,
    pub adaptive: bool,
    pub base: Stamp,
    pub serial: u64,
    pub size: Size,
}

impl Stream {
    pub async fn run(
        self,
        wire: &mut Wire,
        lease: &Lease,
        inputs: &mut super::SessionInputs,
        mut renderer: Renderer,
    ) -> Result<WindowOutcome> {
        let mut active_watch = lease.active.clone();
        if !*active_watch.borrow() {
            return Ok(WindowOutcome::Evicted);
        }
        let mut queue = Queue::new(self.config, self.base, self.serial);
        queue.rate = renderer.rate_tracker();
        if adaptive_enabled(self.adaptive, self.config) {
            queue.feedback = Some(Feedback::new(self.config));
        }
        let queue = Mutex::new(queue);
        let wake = Notify::new();
        let activity = Activity::default();
        let writer = wire.writer();
        let stats = renderer.has_stats();
        let track_flow = stats || renderer.wants_flow();
        let transport = renderer.transport();
        let mut assist_watch = lease.hub.subscribe_assist();
        // Clear initial unseen flag so only subsequent changes wake early.
        let _ = assist_watch.borrow_and_update();
        let produce = async {
            let mut due = Instant::now();
            let normal = Duration::from_millis(u64::from(self.config.period_ms));
            let mut period = normal;
            let adaptive_drag = self.adaptive && normal == drag::NORMAL;
            let mut quiet = 0u8;
            let mut armed = false;
            let mut motion = MovePhase::default();
            let mut shift = Duration::ZERO;
            loop {
                // Reading a partial packet is not cancellation safe. Keep the
                // other future alive while pacing or blocked in the writer.
                let mut flow = Flow {
                    phase_us: shift.as_micros() as u64,
                    ..Flow::default()
                };
                let mut paced = false;
                let (previous, invalid, draining) = loop {
                    let available = {
                        let q = queue.lock().unwrap();
                        if q.credits == 0 {
                            return Ok::<_, anyhow::Error>(renderer);
                        }
                        let ready = q.available();
                        if ready && (paced || q.invalid) {
                            flow.congested = q.is_congested();
                            if track_flow {
                                q.status(&mut flow);
                            }
                            break (q.tail, q.invalid, q.draining);
                        }
                        // Apply probe timing before capture. Keep the reader
                        // running and recheck admission after the wait.
                        if ready
                            && !q.draining
                            && let Some(f) = &q.feedback
                            && let Some(at) =
                                f.paced_until(q.inflight.back().and_then(|p| p.issued))
                        {
                            due = due.max(at);
                        }
                        if !ready && track_flow {
                            flow.deferred |= q.blocked();
                        }
                        ready
                    };
                    if available {
                        let signal = renderer.wake.as_ref().filter(|_| armed);
                        due = await_sample(
                            due,
                            period,
                            quiet,
                            signal,
                            &activity.ready,
                            &mut assist_watch,
                            &queue,
                            renderer.convergence_deadline(),
                        )
                        .await?;
                        // A receipt can lower the target during the timer.
                        // Check again before acquiring a new desktop sample.
                        paced = true;
                    } else {
                        let start = stats.then(Instant::now);
                        wake.notified().await;
                        if let Some(t) = start {
                            flow.wait_us += t.elapsed().as_micros() as u64;
                        }
                    }
                };
                let sample_start = Instant::now();
                let update = if invalid {
                    // The peer must be able to account for every remaining
                    // credit without waiting for any more desktop activity.
                    Update::idle(previous)
                } else {
                    if due.elapsed() >= period {
                        due = Instant::now();
                    }
                    // Arm as part of publication, before the server can draw
                    // again. A stale hint can only cause an extra sample.
                    armed = renderer.wake.is_some() && !draining;
                    flow.dragging = !draining && activity.dragging(sample_start);
                    let sample = Sample::Window {
                        arm: armed,
                        flow,
                        ephemeral_preview: writer.supports_ephemeral_preview() && !draining,
                    };
                    let update;
                    (renderer, update) = renderer
                        .prepare(lease, previous, false, Vec::new(), sample)
                        .await?;
                    update
                };
                let flight = Flight {
                    stamp: update.image.stamp,
                    bytes: update.bytes(),
                    reset: update.reset,
                    changed: update.image.stamp != previous,
                    issued: None,
                    send_us: 0,
                };
                shift = Duration::ZERO;
                // Schedule from the start of this sample, never from the
                // completion time of capture, rendering or transmission.
                period = if armed && adaptive_drag {
                    activity.period(&queue.lock().unwrap(), &update, Instant::now())
                } else {
                    normal
                };
                if !invalid {
                    due += period;
                    if period < normal
                        && due > Instant::now()
                        && let Some(refresh) = queue.lock().unwrap().refresh
                    {
                        shift = refresh.correction(due, sample_start.elapsed());
                        due += shift;
                    }
                }
                if armed && flight.changed && !flight.reset && period == normal {
                    if motion.observe(update.move_groups) && due > Instant::now() {
                        // Keep the next deadlines at this phase. Do not use
                        // a correction when the next deadline already passed.
                        shift = grace(0, period);
                        due += shift;
                    }
                } else {
                    motion = MovePhase::default();
                }
                quiet = if flight.changed || update.cursor.is_some() || update.assist.is_some() {
                    0
                } else {
                    quiet.saturating_add(1)
                };
                let admitted_serial = if let Some(tr) = &transport {
                    let wait_start = Instant::now();
                    let (serial, pending, pending_bytes) = loop {
                        let admitted = {
                            let mut q = queue.lock().unwrap();
                            if q.enqueue(flight)? {
                                let serial = q
                                    .serial
                                    .checked_add(q.inflight.len() as u64)
                                    .ok_or_else(|| anyhow::anyhow!("pipeline serial overflow"))?;
                                Some((serial, q.inflight.len(), q.bytes))
                            } else {
                                None
                            }
                        };
                        if let Some(state) = admitted {
                            break state;
                        }
                        wake.notified().await;
                    };
                    let wait_us = wait_start.elapsed().as_micros() as u64;
                    tr.admit(
                        flight.stamp,
                        serial,
                        flight.changed,
                        flight.reset,
                        flight.bytes,
                        pending,
                        pending_bytes,
                        wait_us,
                    )?;
                    Some(serial)
                } else {
                    while !queue.lock().unwrap().enqueue(flight)? {
                        wake.notified().await;
                    }
                    None
                };
                update.send(&writer).await?;
                if let (Some(tr), Some(serial)) = (&transport, admitted_serial) {
                    tr.written(flight.stamp, serial)?;
                }
            }
        };
        let confirm = async {
            loop {
                let msg =
                    match receive(wire, lease, inputs, self.size, true, false, Some(&activity))
                        .await?
                    {
                        ReceiveEvent::Packet(pkt) => pkt,
                        ReceiveEvent::Evicted | ReceiveEvent::Finished => {
                            return Ok::<_, anyhow::Error>(None);
                        }
                    };
                let ack = Receipt::parse(&msg)?;
                let done = {
                    let mut q = queue.lock().unwrap();
                    q.acknowledge(ack)?;
                    wake.notify_one();
                    if q.draining {
                        activity.ready.notify_one();
                    }
                    (q.credits == 0).then_some((q.confirmed, q.serial))
                };
                if let Some(tr) = &transport {
                    let client_process_us = super::stats::valid_client_process_us(
                        ack.applied,
                        ack.client_recv_us,
                        ack.client_apply_us,
                    );
                    tr.ack(ack.stamp, ack.serial, ack.applied, client_process_us)?;
                }
                if let Some(result) = done {
                    return Ok(Some(result));
                }
            }
        };
        tokio::pin!(produce);
        tokio::pin!(confirm);
        let mut prod_renderer = None;
        let mut conf_done = None;
        while prod_renderer.is_none() || conf_done.is_none() {
            tokio::select! {
                biased;
                changed = active_watch.changed() => {
                    if changed.is_err() || !*active_watch.borrow() {
                        writer.cancel_ephemeral_preview();
                        return Ok(WindowOutcome::Evicted);
                    }
                }
                res = &mut produce, if prod_renderer.is_none() => {
                    match res {
                        Ok(r) => prod_renderer = Some(r),
                        Err(e) => {
                            if !*active_watch.borrow() {
                                return Ok(WindowOutcome::Evicted);
                            }
                            if lease
                                .display
                                .as_ref()
                                .is_some_and(|d| d.lock().unwrap().finished())
                            {
                                let final_stamp = {
                                    let q = queue.lock().unwrap();
                                    if q.invalid {
                                        Stamp {
                                            epoch: self.base.epoch,
                                            frame: 0,
                                        }
                                    } else {
                                        q.tail
                                    }
                                };
                                writer.cancel_ephemeral_preview();
                                let _ = writer
                                    .send(&Control::Complete(final_stamp).encode()?)
                                    .await;
                                return Ok(WindowOutcome::Completed(final_stamp));
                            }
                            return Err(e);
                        }
                    }
                }
                res = &mut confirm, if conf_done.is_none() => {
                    match res {
                        Ok(Some(pair)) => conf_done = Some(pair),
                        Ok(None) => return Ok(WindowOutcome::Evicted),
                        Err(e) => {
                            if !*active_watch.borrow() {
                                return Ok(WindowOutcome::Evicted);
                            }
                            return Err(e);
                        }
                    }
                }
            }
        }
        let (confirmed, serial) = conf_done.unwrap();
        // Ensure no dangling out-of-band preview uni-stream survives into resize/control.
        writer.cancel_ephemeral_preview();
        Ok(WindowOutcome::Drained(
            Box::new(prod_renderer.unwrap()),
            confirmed,
            serial,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const BASE: Stamp = Stamp { epoch: 5, frame: 1 };
    #[test]
    fn phase_only_shifts_for_repeated_alternating_window_moves() {
        for normal in [vec![0; 100], vec![1; 100], vec![2; 100], [0, 1].repeat(50)] {
            let mut phase = MovePhase::default();
            for groups in normal {
                assert!(!phase.observe(groups));
            }
        }
        let mut phase = MovePhase::default();
        for groups in [0, 2, 1, 1, 1, 1, 1, 1, 1, 0, 2, 0] {
            assert!(!phase.observe(groups));
        }
        assert!(phase.observe(2));
        for groups in [0, 2].repeat(8) {
            assert!(!phase.observe(groups));
        }
    }

    #[test]
    fn damage_grace_is_short_and_heartbeat_is_bounded() {
        for ms in 8..=100 {
            let period = Duration::from_millis(ms);
            let active = grace(QUIET - 1, period);
            assert!(active <= period / 4 && active <= Duration::from_millis(4));
            assert_eq!(period + grace(QUIET, period), HEARTBEAT);
            assert_eq!(period + grace(u8::MAX, period), HEARTBEAT);
        }
    }
    #[test]
    fn input_without_damage_respects_pacing_and_heartbeat() {
        let start = Instant::now();
        let heartbeat = start + HEARTBEAT;
        for ms in 8..=100 {
            let due = start + Duration::from_millis(ms);
            assert_eq!(input_deadline(start, due, heartbeat), due);
            assert_eq!(
                input_deadline(due, due, heartbeat),
                due + Duration::from_millis(2)
            );
            assert_eq!(input_deadline(heartbeat, due, heartbeat), heartbeat);
        }
    }

    fn queue() -> Queue {
        Queue::new(
            Window {
                depth: 3,
                period_ms: 16,
            },
            BASE,
            10,
        )
    }
    fn flight(frame: u64, bytes: usize) -> Flight {
        Flight {
            stamp: Stamp { frame, ..BASE },
            bytes,
            reset: false,
            changed: true,
            issued: None,
            send_us: 0,
        }
    }
    fn ack(frame: u64, serial: u64, applied: bool, renew: bool) -> Receipt {
        Receipt::new(Stamp { frame, ..BASE }, serial, applied, renew)
    }

    #[test]
    fn client_processing_is_timed_only_on_valid_applied_frames() {
        let mut q = queue();
        let mut flow = Flow::default();
        for (frame, recv, apply, expected) in [
            (2, 41, 49, (2, 8)),
            (3, 60, 31, (0, 0)),
            (4, 0, 17, (0, 0)),
            (5, 8, 5_000_008, (0, 0)),
            (6, u64::MAX, 1, (0, 0)),
            (7, 100, 104, (7, 4)),
        ] {
            assert!(q.enqueue(flight(frame, 512)).unwrap());
            q.acknowledge(ack(frame, frame + 9, true, true).with_timestamps(1, recv, apply))
                .unwrap();
            q.status(&mut flow);
            assert_eq!((flow.applied.frame, flow.applied.elapsed_us), expected);
        }
        let mut idle = flight(7, 12);
        idle.changed = false;
        assert!(q.enqueue(idle).unwrap());
        q.acknowledge(ack(7, 17, true, true).with_timestamps(10, 5, 55))
            .unwrap();
        q.status(&mut flow);
        assert_eq!((flow.applied.frame, flow.applied.elapsed_us), (7, 4));
    }

    #[test]
    fn sliding_window_requires_ordered_exact_receipts() {
        let mut q = queue();
        assert!(q.acknowledge(ack(2, 11, true, true)).is_err());
        assert!(q.enqueue(flight(3, 16)).is_err());
        for n in 2..=4 {
            assert!(q.enqueue(flight(n, 16)).unwrap())
        }
        assert!(!q.enqueue(flight(5, 16)).unwrap());
        assert!(q.acknowledge(ack(3, 11, true, true)).is_err());
        assert!(q.acknowledge(ack(2, 12, true, true)).is_err());
        assert!(
            q.acknowledge(Receipt {
                stamp: Stamp { epoch: 9, frame: 2 },
                ..ack(2, 11, true, true)
            })
            .is_err()
        );
        assert_eq!((q.credits, q.confirmed, q.bytes), (3, BASE, 48));
        q.acknowledge(ack(2, 11, true, true)).unwrap();
        assert!(q.enqueue(flight(5, 16)).unwrap());
        assert!(q.acknowledge(ack(2, 11, true, true)).is_err());
        q.acknowledge(ack(3, 12, true, false)).unwrap();
        assert!(q.acknowledge(ack(4, 13, true, true)).is_err());
        q.acknowledge(ack(4, 13, true, false)).unwrap();
        q.acknowledge(ack(5, 14, true, false)).unwrap();
        assert_eq!((q.credits, q.confirmed.frame, q.bytes), (0, 5, 0));
    }

    #[test]
    fn reduced_admission_still_drains_every_granted_response() {
        let config = Window {
            depth: 8,
            period_ms: 16,
        };
        let mut q = Queue::new(config, BASE, 10);
        let mut policy = Feedback::new(config);
        policy.limit = 2;
        q.feedback = Some(policy);
        assert!(q.enqueue(flight(2, 32)).unwrap());
        assert!(q.enqueue(flight(3, 32)).unwrap());
        assert!(!q.enqueue(flight(4, 32)).unwrap());
        assert_eq!(q.blocked(), 2);
        let mut status = Flow::default();
        q.status(&mut status);
        assert_eq!(
            (status.credits, status.limit, status.pending, status.bytes),
            (8, 2, 2, 64)
        );
        assert_eq!(q.credits, 8);
        assert!(q.acknowledge(ack(3, 11, true, false)).is_err());
        assert!(!q.available());
        q.acknowledge(ack(2, 11, true, false)).unwrap();
        for n in 4..=9 {
            assert!(q.enqueue(flight(n, 32)).unwrap());
        }
        assert!(!q.available());
        assert_eq!(q.blocked(), 1);
        for n in 3..=9 {
            q.acknowledge(ack(n, n + 9, true, false)).unwrap();
        }
        assert_eq!((q.credits, q.bytes, q.confirmed.frame), (0, 0, 9));
    }

    #[test]
    fn byte_bound_and_serialized_resets() {
        let mut q = queue();
        assert!(q.enqueue(flight(2, HIGH_WATER - 1)).unwrap());
        assert!(!q.enqueue(flight(3, 2)).unwrap());
        assert!(q.enqueue(flight(3, 1)).unwrap());
        assert!(!q.available());
        q.acknowledge(ack(2, 11, true, true)).unwrap();
        let reset = Flight {
            reset: true,
            ..flight(7, HIGH_WATER + 1)
        };
        assert!(!q.enqueue(reset).unwrap());
        q.acknowledge(ack(3, 12, true, true)).unwrap();
        assert!(q.enqueue(reset).unwrap());
        assert!(!q.available());
        assert_eq!(q.blocked(), 4 | 8);
        assert!(q.acknowledge(ack(7, 13, false, false)).is_err());
        q.acknowledge(ack(7, 13, true, true)).unwrap();
        assert!(q.available());
    }

    #[test]
    fn failure_invalidates_every_later_dependency_including_idle() {
        let mut q = queue();
        assert!(q.enqueue(flight(2, 32)).unwrap());
        assert!(q.enqueue(flight(3, 32)).unwrap());
        q.acknowledge(ack(2, 11, false, false)).unwrap();
        assert!(q.acknowledge(ack(3, 12, true, false)).is_err());
        assert!(
            q.enqueue(Flight {
                changed: false,
                ..flight(3, 32)
            })
            .unwrap()
        );
        q.acknowledge(ack(3, 12, false, false)).unwrap();
        assert!(q.acknowledge(ack(3, 12, false, false)).is_err());
        q.acknowledge(ack(3, 13, false, false)).unwrap();
        assert_eq!((q.credits, q.bytes, q.confirmed.frame), (0, 0, 0));
    }

    fn rate_with(bps: u64, min_rtt_us: u64) -> Arc<Mutex<RateEstimator>> {
        let mut r = RateEstimator::default();
        // Seed unloaded RTT floor via a small idle reply.
        r.observe(128, min_rtt_us);
        // Seed a 100 KB transfer taking min_rtt + (100_000 / bps) s.
        let xfer_us = (100_000u128 * 1_000_000 / u128::from(bps)).max(250) as u64;
        r.observe(100_000, min_rtt_us + xfer_us);
        Arc::new(Mutex::new(r))
    }

    #[test]
    fn soft_water_bounds_backlog_by_bdp_plus_queue_time() {
        let config = Window {
            depth: 6,
            period_ms: 16,
        };
        let mut q = Queue::new(config, BASE, 10);
        q.feedback = Some(Feedback::new(config));
        // 10 Mbps = 1,250,000 B/s, RTT = 20 ms -> (20 + 32) ms = 65,000 B soft water.
        q.rate = Some(rate_with(1_250_000, 20_000));
        let water = q.soft_high_water();
        assert!(
            (63_000..=67_000).contains(&water),
            "expected ~65 KB soft water at 10 Mbps / 20 ms RTT, got {water}"
        );
        // A single 80 KB burst is admitted on an empty queue (never deadlocks),
        // then blocks further captures until acknowledged.
        assert!(q.enqueue(flight(2, 80_000)).unwrap());
        assert!(!q.available());
        assert_eq!(q.blocked() & 4, 4);
        assert!(!q.enqueue(flight(3, 2_000)).unwrap());
        q.acknowledge(ack(2, 11, true, true)).unwrap();
        assert!(q.available());
        // Re-seed steady 10 Mbps / 20 ms RTT because the synthetic instant ACK above
        // measured sub-millisecond loopback throughput in RateEstimator.
        q.rate = Some(rate_with(1_250_000, 20_000));
        // Small active drag frames still pipeline under the 65 KB budget.
        assert!(q.enqueue(flight(3, 30_000)).unwrap());
        assert!(q.enqueue(flight(4, 2_000)).unwrap());
        assert!(q.available());
        assert!(!q.enqueue(flight(5, 40_000)).unwrap());
        // Draining always falls back to HIGH_WATER so granted credits finish.
        q.draining = true;
        assert_eq!(q.soft_high_water(), HIGH_WATER);
    }

    #[test]
    fn soft_water_preserves_bdp_on_high_rtt_and_clamps_bounds() {
        let config = Window {
            depth: 6,
            period_ms: 16,
        };
        let mut q = Queue::new(config, BASE, 10);
        // Without feedback enabled, always keep full HIGH_WATER.
        q.rate = Some(rate_with(1_250_000, 20_000));
        assert_eq!(q.soft_high_water(), HIGH_WATER);

        // With feedback enabled and no >= 32 KiB rate samples yet, keep full HIGH_WATER.
        q.feedback = Some(Feedback::new(config));
        let mut small_only = RateEstimator::default();
        small_only.observe(128, 20_000);
        small_only.observe(2_000, 22_000);
        small_only.observe(16_000, 25_000);
        q.rate = Some(Arc::new(Mutex::new(small_only)));
        assert_eq!(q.soft_high_water(), HIGH_WATER);

        // 60 ms RTT at 10 Mbps -> BDP is 75 KB; soft water must stay above BDP (~115 KB).
        q.rate = Some(rate_with(1_250_000, 60_000));
        let high_rtt = q.soft_high_water();
        assert!(
            (112_000..=118_000).contains(&high_rtt),
            "expected ~115 KB soft water at 10 Mbps / 60 ms RTT, got {high_rtt}"
        );

        // Fast LAN link expands via BDP + target queue time and clamps at LAN_HIGH_WATER.
        q.rate = Some(rate_with(100_000_000, 1_000));
        let lan_100 = q.soft_high_water();
        assert!(
            (3_200_000..=3_400_000).contains(&lan_100),
            "expected ~3.3 MB soft water at 100 MB/s / 1 ms RTT, got {lan_100}"
        );
        q.rate = Some(rate_with(200_000_000, 1_000));
        assert_eq!(q.soft_high_water(), LAN_HIGH_WATER);

        // Very slow link clamps to MIN_SOFT_WATER.
        q.rate = Some(rate_with(100_000, 20_000));
        assert_eq!(q.soft_high_water(), MIN_SOFT_WATER);
    }

    #[test]
    fn lan_large_frames_overlap_at_most_two_within_budget() {
        let config = Window {
            depth: 6,
            period_ms: 16,
        };
        let mut q = Queue::new(config, BASE, 10);
        q.feedback = Some(Feedback::new(config));
        let lan = || rate_with(100_000_000, 1_000);
        q.rate = Some(lan());
        let frame_bytes = 1_200_000;

        // First 1.2 MB frame leaves room for one overlapping heavy frame.
        assert!(q.enqueue(flight(2, frame_bytes)).unwrap());
        assert!(q.available());
        // Second 1.2 MB frame overlaps capture/encode with network/replay (2.4 MB <= 3.3 MB).
        assert!(q.enqueue(flight(3, frame_bytes)).unwrap());
        assert!(!q.available());
        assert_eq!(q.blocked() & 2, 2);
        assert!(!q.enqueue(flight(4, 64 * 1024)).unwrap());

        // Releasing frame 2 opens a slot for frame 4.
        q.acknowledge(ack(2, 11, true, true)).unwrap();
        q.rate = Some(lan());
        assert!(q.available());
        assert!(q.enqueue(flight(4, frame_bytes)).unwrap());
        assert!(!q.available());

        // Drain cleanly to zero credits without deadlock.
        q.acknowledge(ack(3, 12, true, false)).unwrap();
        assert!(!q.available());
        q.acknowledge(ack(4, 13, true, false)).unwrap();
        assert!(q.available());
        for n in 5..=8 {
            assert!(
                q.enqueue(Flight {
                    changed: false,
                    ..flight(n, 32)
                })
                .unwrap_err()
                .to_string()
                .contains("wrong idle stamp")
            );
            assert!(
                q.enqueue(Flight {
                    stamp: Stamp { frame: 4, ..BASE },
                    changed: false,
                    ..flight(n, 32)
                })
                .unwrap()
            );
        }
        for n in 0..4 {
            q.acknowledge(Receipt::new(
                Stamp { frame: 4, ..BASE },
                14 + n,
                true,
                false,
            ))
            .unwrap();
        }
        assert_eq!((q.credits, q.bytes, q.confirmed.frame), (0, 0, 4));

        // Two small frames in flight cannot admit a large frame crossing HIGH_WATER.
        let mut q = Queue::new(config, BASE, 10);
        q.feedback = Some(Feedback::new(config));
        q.rate = Some(lan());
        assert!(q.enqueue(flight(2, 100 * 1024)).unwrap());
        assert!(q.enqueue(flight(3, 100 * 1024)).unwrap());
        assert!(!q.enqueue(flight(4, 700 * 1024)).unwrap());
        q.acknowledge(ack(2, 11, true, true)).unwrap();
        q.rate = Some(lan());
        assert!(q.enqueue(flight(4, 700 * 1024)).unwrap());
        assert!(!q.available());
    }

    #[test]
    fn lan_overlap_backs_off_on_wan_congestion_drain_and_reset() {
        let config = Window {
            depth: 6,
            period_ms: 16,
        };
        let mut q = Queue::new(config, BASE, 10);
        q.feedback = Some(Feedback::new(config));

        // Fast throughput on a high-RTT WAN stays capped at HIGH_WATER.
        q.rate = Some(rate_with(50_000_000, 50_000));
        assert_eq!(q.soft_high_water(), HIGH_WATER);

        // Low RTT below LAN_MIN_BPS stays below HIGH_WATER.
        q.rate = Some(rate_with(15_000_000, 1_000));
        assert!(q.soft_high_water() <= HIGH_WATER);

        // Missing unloaded RTT floor (one-way rate only) stays capped at HIGH_WATER.
        let mut no_rtt = RateEstimator::default();
        no_rtt.observe_one_way(128, 1_000_000, 1_001_000);
        no_rtt.observe_one_way(100_000, 1_010_000, 1_012_000);
        assert_eq!(no_rtt.min_rtt_us(), None);
        assert!(no_rtt.estimated_bytes_per_sec().unwrap() >= LAN_MIN_BPS);
        q.rate = Some(Arc::new(Mutex::new(no_rtt)));
        assert_eq!(q.soft_high_water(), HIGH_WATER);

        // Healthy LAN allows overlap, but a new baseline reset is still strictly serialized.
        q.rate = Some(rate_with(100_000_000, 1_000));
        assert!(q.enqueue(flight(2, 1_200_000)).unwrap());
        assert!(q.available());
        let reset = Flight {
            reset: true,
            ..flight(5, 1_200_000)
        };
        assert!(!q.enqueue(reset).unwrap());

        // Congested Feedback disables LAN overlap immediately.
        q.feedback.as_mut().unwrap().limit = 3;
        assert_eq!(q.soft_high_water(), HIGH_WATER);
        assert!(!q.available());
        q.feedback.as_mut().unwrap().limit = 6;
        assert!(q.available());

        // Draining falls back to HIGH_WATER immediately.
        q.draining = true;
        assert_eq!(q.soft_high_water(), HIGH_WATER);
        assert!(!q.available());
        q.draining = false;

        // Invalidated queue disables LAN overlap immediately.
        q.invalid = true;
        assert_eq!(q.soft_high_water(), HIGH_WATER);
        assert!(!q.available());
        q.invalid = false;

        // Throughput drop snaps back to HIGH_WATER and halts further heavy enqueue.
        q.rate = Some(rate_with(5_000_000, 1_000));
        assert!(q.soft_high_water() <= HIGH_WATER);
        assert!(!q.available());

        // Oversized single frame exceeding LAN_HIGH_WATER still makes progress on an empty queue.
        // On a proven fast LAN (200 MB/s / 1 ms RTT), allow strictly one overlapping frame up to
        // LAN_HARD_WATER (16 MiB), never on a draining/congested/high-RTT queue.
        let mut q = Queue::new(config, BASE, 10);
        q.feedback = Some(Feedback::new(config));
        q.rate = Some(rate_with(200_000_000, 1_000));
        assert!(q.enqueue(flight(2, LAN_HIGH_WATER + 1)).unwrap());
        assert!(q.available());
        q.draining = true;
        assert!(!q.available());
        q.draining = false;
        assert!(q.available());

        // 6.1 MB giant pan/zoom frames overlap strictly 2-deep on fast LAN (100 MB/s / 1 ms),
        // stay capped at LAN_HARD_WATER (16 MiB), and serialize when bandwidth drops to 20 MB/s.
        let mut q = Queue::new(config, BASE, 10);
        q.feedback = Some(Feedback::new(config));
        q.rate = Some(rate_with(100_000_000, 1_000));
        let giant = 6_100_000;
        assert!(q.enqueue(flight(2, giant)).unwrap());
        assert!(q.available());
        assert!(q.enqueue(flight(3, giant)).unwrap());
        assert!(!q.available());
        assert_eq!(q.blocked() & (2 | 4), 2 | 4);
        assert!(!q.enqueue(flight(4, 32 * 1024)).unwrap());

        // Exceeding LAN_HARD_WATER (16 MiB) on the second frame still serializes.
        let mut q = Queue::new(config, BASE, 10);
        q.feedback = Some(Feedback::new(config));
        q.rate = Some(rate_with(200_000_000, 1_000));
        assert!(q.enqueue(flight(2, 10 * 1024 * 1024)).unwrap());
        assert!(q.available());
        assert!(!q.enqueue(flight(3, 7 * 1024 * 1024)).unwrap());

        // At 20 MB/s (160 Mbps), bps / 4 = 5 MB < 6.1 MB so giant frames still serialize.
        let mut q = Queue::new(config, BASE, 10);
        q.feedback = Some(Feedback::new(config));
        q.rate = Some(rate_with(20_000_000, 1_000));
        assert!(q.enqueue(flight(2, giant)).unwrap());
        assert!(!q.available());
        assert_eq!(q.blocked() & 4, 4);

        // On high-RTT WAN or congested feedback, giant frames never overlap.
        let mut q = Queue::new(config, BASE, 10);
        q.feedback = Some(Feedback::new(config));
        q.rate = Some(rate_with(100_000_000, 30_000));
        assert!(q.enqueue(flight(2, giant)).unwrap());
        assert!(!q.available());
        q.rate = Some(rate_with(100_000_000, 1_000));
        q.feedback.as_mut().unwrap().limit = 5;
        assert!(!q.available());

        // Single frame exceeding LAN_HARD_WATER still makes progress on an empty queue and blocks.
        let mut q = Queue::new(config, BASE, 10);
        q.feedback = Some(Feedback::new(config));
        q.rate = Some(rate_with(200_000_000, 1_000));
        assert!(q.enqueue(flight(2, LAN_HARD_WATER + 1)).unwrap());
        assert!(!q.available());
        assert_eq!(q.blocked() & 4, 4);
    }

    #[test]
    fn adaptive_window_defaults_on_for_depth_three_and_off_below() {
        for depth in 0..3 {
            let cfg = Window {
                depth,
                period_ms: 16,
            };
            assert!(!adaptive_enabled(false, cfg));
            assert!(!adaptive_enabled(true, cfg));
        }
        for depth in 3..=8 {
            let cfg = Window {
                depth,
                period_ms: 16,
            };
            assert!(adaptive_enabled(false, cfg));
            assert!(adaptive_enabled(true, cfg));
        }
    }

    #[test]
    fn receipt_timestamps_feed_one_way_rate_estimator() {
        let mut q = queue();
        let rate = Arc::new(Mutex::new(RateEstimator::default()));
        q.rate = Some(rate.clone());

        // First sample with client_recv_us calibrates min_owd_us (client lags server by 500 ms).
        assert!(q.enqueue(flight(2, 65_536)).unwrap());
        q.inflight.front_mut().unwrap().send_us = 10_000_000;
        q.acknowledge(ack(2, 11, true, true).with_timestamps(0, 9_510_000, 9_510_500))
            .unwrap();
        assert_eq!(rate.lock().unwrap().min_owd_us(), Some(-490_000));
        assert_eq!(rate.lock().unwrap().estimated_bytes_per_sec(), None);

        // Subsequent samples with +6.5 ms transfer delay estimate ~10 MB/s -> Zstd1,
        // ignoring client_apply_us overhead.
        for n in 0..4u64 {
            assert!(q.enqueue(flight(3 + n, 65_536)).unwrap());
            let base_send = 10_100_000 + n * 20_000;
            q.inflight.back_mut().unwrap().send_us = base_send;
            q.acknowledge(ack(3 + n, 12 + n, true, true).with_timestamps(
                base_send,
                base_send - 490_000 + 6_500,
                base_send - 490_000 + 50_000,
            ))
            .unwrap();
        }
        assert_eq!(
            rate.lock().unwrap().select(),
            xb_protocol::live::Compression::Zstd1
        );
    }
}
