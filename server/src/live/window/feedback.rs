//! Optional, per-window admission control. Only local timestamps and
//! ordered application receipts are used. The receiver's credit contract
//! and the independent byte limit stay in force.
use std::time::Duration;
use tokio::time::Instant;
use xb_protocol::window::Window;

const INTERVALS: u32 = 12;
const MAX_SAMPLE: Duration = Duration::from_secs(2);

pub(super) struct Feedback {
    period: Duration,
    ceiling: usize,
    pub(super) limit: usize,
    minimum: Duration,
    latest: Duration,
    changed_at: Option<Instant>,
    trial: Option<Trial>,
    clear_run: u8,
    group: Option<Group>,
}

struct Trial {
    target_age: Duration,
    max_gap: Duration,
}

struct Group {
    start: Instant,
    last: Instant,
    elapsed: Duration,
    low: Duration,
    slow: u32,
    peak_gap: Duration,
    count: u32,
}

impl Feedback {
    pub(super) fn new(config: Window) -> Self {
        Self {
            period: Duration::from_millis(config.period_ms.into()),
            ceiling: config.depth.into(),
            limit: config.depth.into(),
            minimum: MAX_SAMPLE,
            latest: Duration::ZERO,
            changed_at: None,
            trial: None,
            clear_run: 0,
            group: None,
        }
    }

    pub(super) fn times(&self) -> (u64, u64) {
        if self.latest.is_zero() {
            return (0, 0);
        }
        (
            self.latest.as_micros() as u64,
            self.minimum.as_micros() as u64,
        )
    }

    fn reopen(&mut self, now: Instant) {
        self.group = None;
        self.trial = None;
        self.clear_run = 0;
        self.limit = self.ceiling;
        self.changed_at = Some(now);
    }

    pub(super) fn observe(&mut self, start: Instant, now: Instant, changed: bool) {
        let age = now.duration_since(start);
        if age.is_zero() || age >= MAX_SAMPLE {
            self.clear_run = 0;
            self.group = None;
            return;
        }
        // Ignore outstanding responses issued before the last adjustment.
        if self.changed_at.is_some_and(|t| start < t) {
            return;
        }
        // Never use slow samples from an earlier path with a suddenly
        // shorter lower bound to justify reducing a healthy window.
        if !self.latest.is_zero() && age + self.period < self.minimum {
            self.reopen(now);
        }
        self.minimum = self.minimum.min(age);
        self.latest = age;
        // When capacity returns, outstanding replies can arrive in bursts.
        // An Idle between them breaks the cadence estimator. Use consecutive
        // short receipt ages (including Idle) to reopen without waiting for
        // a full group of changes. A single fast heartbeat is insufficient.
        if self.limit < self.ceiling && age <= self.minimum + self.period {
            self.clear_run += 1;
            if self.clear_run >= 3 {
                self.reopen(now);
                return;
            }
        } else {
            self.clear_run = 0;
        }
        // Small heartbeats can establish a useful lower bound, but their
        // deliberate spacing says nothing about sustained delivery rate.
        if !changed {
            self.group = None;
            return;
        }
        if self
            .group
            .as_ref()
            .is_some_and(|g| now.duration_since(g.last) > self.minimum + self.period * 8)
        {
            self.group = None;
        }
        let Some(group) = &mut self.group else {
            self.group = Some(Group {
                start: now,
                last: now,
                elapsed: Duration::ZERO,
                low: age,
                slow: 0,
                peak_gap: Duration::ZERO,
                count: 0,
            });
            return;
        };
        let interval = now.duration_since(group.last);
        group.peak_gap = group.peak_gap.max(interval);
        group.slow += u32::from(interval > self.period + self.period / 10);
        group.last = now;
        group.elapsed += age;
        group.low = group.low.min(age);
        group.count += 1;
        // A path change can raise ACK age even without a bottleneck.
        // Check four gaps between newly issued responses. A concurrent
        // drop in propagation delay can hide a loss of throughput. Require
        // both lower age and a comparable rate, or reopen and remeasure.
        if group.count == 4
            && let Some(trial) = self.trial.take()
            && (group.elapsed / group.count >= trial.target_age
                || now.duration_since(group.start) / group.count > trial.max_gap)
        {
            self.minimum = group.low;
            self.reopen(now);
            return;
        }
        if group.count < INTERVALS {
            return;
        }
        let gap = (now.duration_since(group.start) / INTERVALS).max(self.period);
        let mean = group.elapsed / INTERVALS;
        // An ACK train can contain many slightly late intervals followed
        // by a large gap awaiting another round of credits on a long path.
        // Only trial a reduction for a sustained, fairly even slowdown.
        let sustained = group.slow * 4 >= INTERVALS * 3 && group.peak_gap <= gap * 2;
        self.group = None;

        // Reserve one response being serviced plus enough to cover the
        // minimum return path at the *delivered* cadence. A short margin
        // allows for scheduling and the capture after a credit comes back.
        let covered = (self.minimum + self.period / 4)
            .as_nanos()
            .div_ceil(gap.as_nanos());
        let needed = (1 + covered as usize).clamp(2, self.ceiling);
        let old = self.limit;
        if mean <= self.minimum + self.period {
            // A cleared queue should recover full throughput quickly.
            self.limit = self.ceiling;
        } else if needed > old {
            self.limit = old + 1;
        } else if needed < old && sustained && mean > self.minimum + gap + gap / 2 {
            // Expect at least a third of the removable service time back.
            let removable = (gap * (old - needed) as u32).min(mean - self.minimum);
            self.trial = Some(Trial {
                target_age: mean - removable / 3,
                max_gap: gap + gap / 4,
            });
            self.limit = needed;
        }
        if self.limit != old {
            self.clear_run = 0;
            self.changed_at = Some(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(depth: u8, base: u64) -> (Feedback, Instant) {
        let now = Instant::now();
        let mut f = Feedback::new(Window {
            depth,
            period_ms: 16,
        });
        f.observe(now - Duration::from_millis(base), now, false);
        (f, now)
    }

    fn series(f: &mut Feedback, mut now: Instant, age: u64, gap: u64) -> Instant {
        now += Duration::from_millis(age);
        for _ in 0..=INTERVALS {
            now += Duration::from_millis(gap);
            f.observe(now - Duration::from_millis(age), now, true);
        }
        now
    }

    #[test]
    fn backlogged_path_recovers_without_changing_credits() {
        let (mut f, now) = sample(8, 62);
        let end = series(&mut f, now, 192, 25);
        assert_eq!(f.limit, 4);
        let end = series(&mut f, end, 94, 25);
        assert_eq!(f.limit, 4);
        let end = series(&mut f, end, 195, 50);
        assert_eq!(f.limit, 3);
        series(&mut f, end, 65, 16);
        assert_eq!(f.limit, 8);
    }

    #[test]
    fn a_recovered_link_reopens_even_when_delivery_includes_idle() {
        let (mut f, now) = sample(8, 62);
        let end = series(&mut f, now, 395, 50);
        assert_eq!(f.limit, 3);
        let mut at = series(&mut f, end, 151, 50) + Duration::from_millis(120);
        assert_eq!(f.limit, 3);
        for (age, changed) in [(70, true), (94, true), (72, true), (64, false)] {
            at += Duration::from_millis(26);
            f.observe(at - Duration::from_millis(age), at, changed);
            assert_eq!(f.limit, 3);
        }
        at += Duration::from_millis(26);
        f.observe(at - Duration::from_millis(72), at, true);
        assert_eq!(f.limit, 8);
    }

    #[test]
    fn no_contraction_on_heartbeats_sparse_changes_or_isolated_stalls() {
        let (mut f, mut now) = sample(6, 2);
        for i in 0..100 {
            now += Duration::from_millis(600);
            f.observe(now - Duration::from_millis(240), now, i >= 40);
        }
        f.observe(now - MAX_SAMPLE, now, true);
        assert_eq!(f.limit, 6);
        series(&mut f, now, 4, 16);
        assert_eq!(f.limit, 6);
    }

    #[test]
    fn a_longer_return_path_with_full_rate_is_not_congestion() {
        let (mut f, now) = sample(8, 2);
        let end = series(&mut f, now, 65, 16);
        assert_eq!(f.limit, 8);
        series(&mut f, end, 68, 16);
        assert_eq!(f.limit, 8);
    }

    #[test]
    fn slow_confirmations_without_a_queue_benefit_restore_the_ceiling() {
        let (mut f, now) = sample(8, 3);
        let end = series(&mut f, now, 189, 24);
        assert_eq!(f.limit, 2);
        let end = series(&mut f, end, 188, 96);
        assert_eq!(f.limit, 8);
        let end = series(&mut f, end, 191, 24);
        assert_eq!(f.limit, 8);
        series(&mut f, end, 5, 16);
        assert_eq!(f.limit, 8);
    }

    #[test]
    fn a_path_shortening_during_a_trial_cannot_mask_a_rate_loss() {
        let (mut f, now) = sample(8, 2);
        let end = series(&mut f, now, 188, 24);
        assert_eq!(f.limit, 2);
        // Propagation drops at the same time as the trial starts. The
        // receipts are earlier, but a two-slot stream now runs at 29 Hz.
        let end = series(&mut f, end, 66, 34);
        assert_eq!(f.limit, 8);
        series(&mut f, end, 66, 16);
        assert_eq!(f.limit, 8);
    }

    #[test]
    fn a_train_of_prompt_replies_and_credit_gaps_is_not_a_saturated_link() {
        let (mut f, mut now) = sample(8, 2);
        now += Duration::from_millis(188);
        for gap in [16, 18, 15, 19, 16, 18, 17, 18, 67, 16, 18, 16, 19] {
            now += Duration::from_millis(gap);
            f.observe(now - Duration::from_millis(188), now, true);
        }
        assert_eq!(f.limit, 8);
    }

    #[test]
    fn jitter_in_a_credit_limited_train_does_not_justify_a_trial() {
        let (mut f, mut now) = sample(8, 2);
        now += Duration::from_millis(190);
        // A return-path step from a few ms to ~188 ms. Nine of the twelve
        // intervals exceed the 16 ms target by 10%, yet these are bursts
        // separated by waits for the next round of credits.
        for gap in [16, 19, 21, 22, 62, 27, 13, 12, 21, 10, 20, 22, 66] {
            now += Duration::from_millis(gap);
            f.observe(now - Duration::from_millis(188), now, true);
        }
        assert_eq!(f.limit, 8);
    }

    #[test]
    fn backlogged_delivery_can_vary_and_still_trigger_a_trial() {
        let (mut f, mut now) = sample(8, 62);
        now += Duration::from_millis(198);
        for gap in [25, 27, 25, 22, 27, 30, 20, 27, 23, 19, 30, 29, 21] {
            now += Duration::from_millis(gap);
            f.observe(now - Duration::from_millis(195), now, true);
        }
        assert_eq!(f.limit, 4);
    }

    #[test]
    fn low_delay_slow_link_keeps_two_and_respects_smaller_ceiling() {
        for depth in 2..=8 {
            let (mut f, now) = sample(depth, 2);
            let end = series(&mut f, now, 155, 26);
            assert_eq!(f.limit, 2);
            if depth > 2 {
                f.observe(end - Duration::from_millis(110), end, true);
                assert!(f.group.is_none());
            }
            series(&mut f, end, 5, 16);
            assert_eq!(f.limit, depth as usize);
        }
    }
}
