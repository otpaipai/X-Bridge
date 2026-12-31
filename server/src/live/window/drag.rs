//! Adaptive 16 ms streams can take an earlier sample during inexpensive
//! drags. The producer still waits for damage, credits and byte admission.
use super::{Queue, Update};
use std::{sync::Mutex, time::Duration};
use tokio::{sync::Notify, time::Instant};
use xb_protocol::{live::Input, window::MIN_PERIOD_MS};

const FAST: Duration = Duration::from_millis(MIN_PERIOD_MS as u64);
pub(super) const NORMAL: Duration = Duration::from_millis(16);
const RECENT: Duration = Duration::from_millis(40);
const MAX_FAST_UPDATE_BYTES: usize = 24 * 1024;
const MAX_FAST_QUEUE_BYTES: usize = 48 * 1024;

/// Local phase reference for the *start* of a sample. A receipt's relative
/// phase is measured at client apply. The sample-to-apply delay cancels when
/// anchored to the issued instant, without assuming synchronized clocks.
#[derive(Clone, Copy)]
pub(super) struct Refresh {
    issued: Instant,
    period: u64,
    phase: u64,
}

impl Refresh {
    pub(super) fn from_ack(
        issued: Option<Instant>,
        now: Instant,
        ack: xb_protocol::window::Receipt,
    ) -> Option<Self> {
        let issued = issued?;
        let period = u64::from(ack.vsync_period_us);
        let phase = u64::from(ack.vsync_phase_us);
        if !ack.applied
            || !ack.renew
            || !(2_000..=50_000).contains(&period)
            || !(1..=period).contains(&phase)
            || now.saturating_duration_since(issued) > RECENT
        {
            return None;
        }
        Some(Self {
            issued,
            period,
            phase,
        })
    }

    pub(super) fn correction(self, due: Instant, render: Duration) -> Duration {
        let elapsed = due.saturating_duration_since(self.issued);
        if elapsed > RECENT || render >= FAST {
            return Duration::ZERO;
        }
        // At 60 Hz use two samples per refresh. Target a 1 ms presentation
        // margin. Only slew forwards, so the 8 ms floor and credits hold.
        let cadence = self.period / (self.period / 8_000).max(1);
        let arrival = elapsed.as_micros() as u64 + render.as_micros() as u64 + 1_000;
        let error = (self.phase + cadence - arrival % cadence) % cadence;
        if error > cadence / 2 {
            return Duration::ZERO;
        }
        Duration::from_micros((error / 2).min(750))
    }
}

#[derive(Default)]
struct Pointer {
    held: bool,
    moved: Option<Instant>,
    translated: Option<Instant>,
}

#[derive(Default)]
pub(in crate::live) struct Activity {
    pub(in crate::live) ready: Notify,
    pointer: Mutex<Pointer>,
}

impl Activity {
    pub(in crate::live) fn observe(&self, events: &[Input], now: Instant) {
        let mut p = self.pointer.lock().unwrap();
        for event in events {
            match *event {
                Input::Button { button: 1, down } => {
                    *p = Pointer {
                        held: down,
                        ..Pointer::default()
                    };
                }
                Input::Motion { .. } if p.held => p.moved = Some(now),
                Input::ReleaseAll => *p = Pointer::default(),
                _ => {}
            }
        }
    }

    pub(super) fn dragging(&self, now: Instant) -> bool {
        let p = self.pointer.lock().unwrap();
        p.held
            && p.moved
                .is_some_and(|t| now.saturating_duration_since(t) < RECENT)
    }

    pub(super) fn period(&self, queue: &Queue, update: &Update, now: Instant) -> Duration {
        let mut p = self.pointer.lock().unwrap();
        let recent = |t: Instant| now.saturating_duration_since(t) < RECENT;
        if !p.moved.is_some_and(recent) || queue.draining || queue.invalid || update.reset {
            p.translated = None;
            return NORMAL;
        }
        // A drag can produce an idle reply between adjacent positions.
        // Require actual movement on the source desktop, then tolerate
        // short gaps. Mouse motion alone cannot keep the fast clock alive.
        if update.motion {
            p.translated = Some(now);
        }
        // Leave one free credit even after issuing this reply. Larger
        // repaints, long return paths and backpressure keep normal pacing for
        // this tick without forgetting an active drag gesture.
        let limit = queue.limit();
        let age = queue.feedback.as_ref().map_or(0, |f| f.times().0);
        if limit < 4
            || queue.inflight.len() + 1 >= limit
            || age > FAST.as_micros() as u64 * limit as u64
            || update.bytes() > MAX_FAST_UPDATE_BYTES
            || queue.bytes > MAX_FAST_QUEUE_BYTES
            || queue.bytes + update.bytes() >= queue.soft_high_water()
        {
            return NORMAL;
        }
        if p.translated.is_some_and(recent) {
            FAST
        } else {
            NORMAL
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xb_protocol::{Stamp, window::Window};

    fn stream() -> (Queue, Update) {
        let base = Stamp { epoch: 1, frame: 1 };
        let window = Window {
            depth: 6,
            period_ms: 16,
        };
        let mut queue = Queue::new(window, base, 0);
        queue.feedback = Some(super::super::Feedback::new(window));
        let mut update = Update::idle(base);
        update.motion = true;
        (queue, update)
    }

    const DOWN: Input = Input::Button {
        button: 1,
        down: true,
    };
    const MOVE: Input = Input::Motion { x: 10, y: 25 };

    #[test]
    fn fast_clock_needs_drag_and_recent_pixel_motion_in_the_same_gesture() {
        let (queue, mut update) = stream();
        let a = Activity::default();
        let now = Instant::now();
        a.observe(&[MOVE, DOWN], now);
        assert_eq!(a.period(&queue, &update, now), NORMAL);
        a.observe(&[MOVE], now);
        update.motion = false;
        assert_eq!(a.period(&queue, &update, now), NORMAL);
        update.motion = true;
        assert_eq!(a.period(&queue, &update, now), FAST);
        update.motion = false;
        assert_eq!(a.period(&queue, &update, now), FAST);
        a.observe(&[MOVE], now + RECENT);
        assert_eq!(a.period(&queue, &update, now + RECENT), NORMAL);
        for release in [
            Input::Button {
                button: 1,
                down: false,
            },
            Input::ReleaseAll,
        ] {
            a.observe(&[DOWN, MOVE], now);
            update.motion = true;
            assert_eq!(a.period(&queue, &update, now), FAST);
            a.observe(&[release, DOWN, MOVE], now);
            update.motion = false;
            assert_eq!(a.period(&queue, &update, now), NORMAL);
            update.motion = true;
            a.observe(&[release, MOVE], now);
            assert_eq!(a.period(&queue, &update, now), NORMAL);
        }
        a.observe(&[DOWN, MOVE], now);
        assert_eq!(a.period(&queue, &update, now + RECENT), NORMAL);
    }

    #[test]
    fn refresh_only_slews_fresh_bounded_samples() {
        use xb_protocol::window::Receipt;
        let now = Instant::now();
        let receipt = Receipt::new(Stamp { epoch: 1, frame: 1 }, 1, true, true);
        let at =
            |period, phase| Refresh::from_ack(Some(now), now, receipt.with_vsync(period, phase));
        assert!(at(0, 0).is_none());
        assert!(at(16_667, 0).is_none());
        assert!(at(8_333, 8_334).is_none());
        assert!(at(1, 1).is_none());
        let p = at(16_666, 2_000).unwrap();
        assert_eq!(
            p.correction(now + FAST, Duration::ZERO),
            Duration::from_micros(666)
        );
        assert_eq!(
            at(8_333, 3_000)
                .unwrap()
                .correction(now + FAST, Duration::ZERO),
            Duration::from_micros(750)
        );
        assert_eq!(
            p.correction(now + RECENT + FAST, Duration::ZERO),
            Duration::ZERO
        );
        assert_eq!(p.correction(now + FAST, FAST), Duration::ZERO);
        assert!(
            Refresh::from_ack(
                Some(now),
                now + RECENT + FAST,
                receipt.with_vsync(16_666, 2_000)
            )
            .is_none()
        );
    }

    #[test]
    fn constrained_streams_keep_the_normal_clock() {
        let (mut queue, mut update) = stream();
        let a = Activity::default();
        let now = Instant::now();
        a.observe(&[DOWN, MOVE], now);
        assert_eq!(a.period(&queue, &update, now), FAST);
        queue.bytes = 50_000;
        assert_eq!(a.period(&queue, &update, now), NORMAL);
        queue.bytes = 0;
        queue.credits = 3;
        assert_eq!(a.period(&queue, &update, now), NORMAL);
        queue.credits = 6;
        // Transient large update returns NORMAL without clearing the gesture.
        update.motion = false;
        update.image.body.resize(MAX_FAST_UPDATE_BYTES + 1, 0);
        assert_eq!(a.period(&queue, &update, now), NORMAL);
        update.image.body.clear();
        assert_eq!(a.period(&queue, &update, now), FAST);
        queue.draining = true;
        assert_eq!(a.period(&queue, &update, now), NORMAL);
        queue.draining = false;
        update.reset = true;
        assert_eq!(a.period(&queue, &update, now), NORMAL);
        update.reset = false;
        update.motion = true;
        assert_eq!(a.period(&queue, &update, now), FAST);
        queue
            .feedback
            .as_mut()
            .unwrap()
            .observe(now - Duration::from_millis(55), now, true);
        assert_eq!(a.period(&queue, &update, now), NORMAL);
    }
}
