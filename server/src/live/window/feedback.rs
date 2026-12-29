//! Optional, per-window admission control. Only local timestamps and
//! ordered application receipts are used. The receiver's credit contract
//! and the independent byte limit stay in force.
use super::HEARTBEAT;
use std::time::Duration;
use tokio::time::Instant;
use xb_protocol::window::{MAX_DEPTH, Window};

const INTERVALS: u32 = 12;
const CHECK: u32 = 4;
const MAX_SAMPLE: Duration = Duration::from_secs(2);

pub(super) struct Feedback {
    period: Duration,
    ceiling: usize,
    pub(super) limit: usize,
    minimum: Duration,
    smoothed: Duration,
    latest: Duration,
    last_delivery_bps: u64,
    max_delivery_bps: u64,
    changed_at: Option<Instant>,
    state: State,
    clear_run: u8,
    group: Option<Group>,
    // Lowest receipt age in the previous uninterrupted group, when it
    // showed a longer path with spare capacity.
    train: Option<Duration>,
}

enum State {
    Monitoring,
    // First flight after a successful probe. Distribute fresh credits
    // over one measured return time to avoid a self-repeating burst.
    Opening,
    // A smaller limit has to improve age without hurting delivery rate.
    Checking {
        target_age: Duration,
        max_gap: Duration,
    },
    // Record the age under the confirmed limit separately from the path
    // minimum. Don't repeat a failed probe at the same age.
    Reduced {
        floor: Duration,
        tested: bool,
    },
    // Delay one capture after a short gap. On a busy serializer that
    // time comes off the queue, whereas propagation time won't change.
    Spacing {
        floor: Duration,
        low: Duration,
        high: Duration,
        until: Instant,
    },
    // One extra slot, for at most one round of newly issued replies.
    Probing {
        floor: Duration,
        low: Duration,
        high: Duration,
        left: usize,
    },
}

struct Group {
    start: Instant,
    last: Instant,
    age_sum: Duration,
    recent_bound: Duration,
    low: Duration,
    high: Duration,
    slow: u32,
    prompt: u32,
    peak_gap: Duration,
    count: u32,
}

impl Group {
    fn new(now: Instant, age: Duration) -> Self {
        Self {
            start: now,
            last: now,
            age_sum: Duration::ZERO,
            recent_bound: MAX_SAMPLE,
            low: age,
            high: age,
            slow: 0,
            prompt: 0,
            peak_gap: Duration::ZERO,
            count: 0,
        }
    }

    fn push(&mut self, now: Instant, age: Duration, period: Duration, limit: usize) {
        let interval = now.duration_since(self.last);
        self.peak_gap = self.peak_gap.max(interval);
        self.slow += u32::from(interval > period + period / 10);
        self.prompt += u32::from(interval <= period * 2);
        self.last = now;
        self.age_sum += age;
        self.low = self.low.min(age);
        self.high = self.high.max(age);
        self.count += 1;
        if self.count > INTERVALS - CHECK {
            // An evenly backlogged window of N slots takes N delivery
            // intervals per round. A fast gap can disprove sustained
            // queueing even when all N replies have similar ages.
            self.recent_bound = self.recent_bound.min(age).min(interval * limit as u32);
        }
    }

    fn mean_gap(&self) -> Duration {
        self.last.duration_since(self.start) / self.count
    }
}

impl Feedback {
    pub(super) fn new(config: Window) -> Self {
        Self {
            period: Duration::from_millis(config.period_ms.into()),
            ceiling: config.depth.into(),
            limit: config.depth.into(),
            minimum: MAX_SAMPLE,
            smoothed: Duration::ZERO,
            latest: Duration::ZERO,
            last_delivery_bps: 0,
            max_delivery_bps: 0,
            changed_at: None,
            state: State::Monitoring,
            clear_run: 0,
            group: None,
            train: None,
        }
    }

    #[cfg(test)]
    pub(super) fn baseline_rtt(&self) -> Option<Duration> {
        (!self.latest.is_zero()).then_some(self.minimum)
    }

    #[cfg(test)]
    pub(super) fn smoothed_rtt(&self) -> Option<Duration> {
        (!self.smoothed.is_zero()).then_some(self.smoothed)
    }

    #[cfg(test)]
    pub(super) fn rtt_inflation(&self) -> f64 {
        if self.latest.is_zero() || self.minimum.is_zero() {
            1.0
        } else {
            self.smoothed.as_secs_f64() / self.minimum.as_secs_f64()
        }
    }

    #[cfg(test)]
    pub(super) fn delivery_rate_bps(&self) -> (u64, u64) {
        (self.last_delivery_bps, self.max_delivery_bps)
    }

    pub(super) fn paced_until(&self, previous: Option<Instant>) -> Option<Instant> {
        let spacing = match self.state {
            State::Spacing { until, .. } => return Some(until),
            // A blocked producer can be close to the *next* clock tick.
            // Wait at least one period to avoid Idle. Test the cadence
            // needed to fill the negotiated window, so the probe itself
            // doesn't create a burst on a partially recovered link.
            State::Probing { low, .. } => (low / self.ceiling as u32).max(self.period),
            State::Opening => self.minimum / self.ceiling as u32,
            _ => return None,
        };
        previous.map(|at| at + spacing.min(HEARTBEAT))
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

    fn break_train(&mut self) {
        self.group = None;
        self.train = None;
    }

    fn adjust(&mut self, now: Instant, limit: usize, state: State) {
        self.break_train();
        self.clear_run = 0;
        self.limit = limit;
        self.state = state;
        self.changed_at = Some(now);
    }

    fn reopen(&mut self, now: Instant) {
        self.adjust(now, self.ceiling, State::Monitoring);
    }

    fn end_probe(&mut self, now: Instant, floor: Duration, tested: bool) {
        // The spacing check still runs under the original limit.
        let extra = usize::from(matches!(self.state, State::Probing { .. }));
        self.adjust(now, self.limit - extra, State::Reduced { floor, tested });
    }

    fn probe(&mut self, now: Instant, start: Instant, age: Duration, changed: bool) {
        match self.state {
            State::Spacing {
                floor,
                low,
                high,
                until,
            } => {
                if !changed || start < until {
                    // An empty sample or one already being prepared at
                    // the deadline cannot measure the cost of the delay.
                    self.end_probe(now, floor, false);
                } else if age + self.period / 2 < low || age > high + self.period / 2 {
                    self.end_probe(now, low, true);
                } else {
                    let limit = self.limit + 1;
                    self.adjust(
                        now,
                        limit,
                        State::Probing {
                            floor,
                            low: low.min(age),
                            high,
                            left: limit,
                        },
                    );
                }
            }
            State::Probing {
                floor,
                ref mut low,
                high,
                ref mut left,
            } => {
                // A periodic serializer can mimic an ACK train. Opening one
                // more slot then raises queueing time or breaks the pattern.
                if age > high + self.period / 2 || (changed && age + self.period < high) {
                    let observed = *low;
                    self.end_probe(now, observed, true);
                } else if !changed {
                    // No extra queue was observed. Keep the original reference
                    // and require another uninterrupted train.
                    self.end_probe(now, floor, false);
                } else {
                    *low = age.min(*low);
                    *left -= 1;
                    if *left == 0 {
                        self.minimum = *low;
                        self.smoothed = *low;
                        self.adjust(now, self.ceiling, State::Opening);
                    }
                }
            }
            _ => unreachable!("no probe in progress"),
        }
    }

    // Retained for examples/window_model.rs and unit tests.
    #[allow(dead_code)]
    pub(super) fn observe(&mut self, start: Instant, now: Instant, changed: bool) {
        self.observe_bytes(start, now, 0, changed);
    }

    pub(super) fn observe_bytes(
        &mut self,
        start: Instant,
        now: Instant,
        bytes: usize,
        changed: bool,
    ) {
        // Ignore outstanding responses issued before the last adjustment.
        if self.changed_at.is_some_and(|t| start < t) {
            return;
        }
        // The first fresh receipt ends the one-round pacing above.
        if matches!(self.state, State::Opening) {
            self.state = State::Monitoring;
        }
        let age = now.duration_since(start);
        if age.is_zero() || age >= MAX_SAMPLE {
            self.clear_run = 0;
            self.break_train();
            if let State::Probing { low, .. } | State::Spacing { low, .. } = self.state {
                self.end_probe(now, low, true);
            }
            return;
        }
        // Never use slow samples from an earlier path with a suddenly
        // shorter lower bound to justify reducing a healthy window.
        let path_shortened = !self.latest.is_zero() && age + self.period < self.minimum;
        if path_shortened {
            self.reopen(now);
        }
        let first = self.latest.is_zero();
        self.minimum = self.minimum.min(age);
        self.latest = age;
        if first || path_shortened {
            self.smoothed = age;
        } else {
            self.smoothed = (self.smoothed * 3 + age) / 4;
        }
        if bytes > 0 && age >= Duration::from_micros(250) {
            let bps = (bytes as u128 * 1_000_000_000 / age.as_nanos().max(1))
                .min(u128::from(u64::MAX)) as u64;
            self.last_delivery_bps = bps;
            self.max_delivery_bps = self.max_delivery_bps.max(bps);
        }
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
        if matches!(self.state, State::Spacing { .. } | State::Probing { .. }) {
            self.probe(now, start, age, changed);
            return;
        }
        // Small heartbeats can establish a useful lower bound, but their
        // deliberate spacing says nothing about sustained delivery rate.
        if !changed {
            self.break_train();
            return;
        }
        self.changed(now, age);
    }

    fn changed(&mut self, now: Instant, age: Duration) {
        let horizon = self.period * u32::from(MAX_DEPTH);
        let Some(group) = &mut self.group else {
            self.group = Some(Group::new(now, age));
            return;
        };
        let interval = now.duration_since(group.last);
        // Preserve the cadence cutoff while evaluating a reduction and
        // whenever another reduction is possible. At a confirmed limit
        // of two it can split every pair on a longer return path.
        if interval > self.minimum + horizon
            && !(self.limit == 2
                && matches!(self.state, State::Reduced { .. })
                && group.prompt > 0
                && interval <= group.low + self.period
                && group.high.max(age) - group.low.min(age) < self.period)
        {
            self.train = None;
            *group = Group::new(now, age);
            return;
        }
        group.push(now, age, self.period, self.limit);
        if group.count == CHECK
            && let State::Checking {
                target_age,
                max_gap,
            } = self.state
        {
            if group.age_sum / CHECK >= target_age || group.mean_gap() > max_gap {
                self.minimum = group.low;
                self.smoothed = group.low;
                self.reopen(now);
                return;
            }
            self.state = State::Reduced {
                floor: group.low,
                tested: false,
            };
        }
        // With only two slots, two rounds already include two long
        // pauses. For larger limits require a full group first, so that
        // a brief lull between slow replies cannot start a probe.
        // Delay only a member of a closely spaced pair. A long pause
        // before the sample may already have emptied the queue.
        let spaced = group.count >= (2 * self.limit as u32).min(INTERVALS)
            && interval <= self.period * 2
            && (self.limit == 2 || self.train.is_some());
        if group.count < INTERVALS && !spaced {
            return;
        }
        let gap = group.mean_gap().max(self.period);
        // On short paths jitter and a full queue can mimic the same
        // pattern. Only infer a long path beyond a full idle heartbeat.
        let longer =
            group.low > HEARTBEAT.max(horizon) && group.low > self.minimum + self.period * 2;
        let stable = group.high - group.low < self.period / 2;
        if let State::Reduced { floor, tested } = self.state {
            // Two slow, evenly spaced replies are also consistent with
            // a full queue. Require prompt replies within a train even at
            // two slots. A long gap can reveal a change masked by old queues.
            let step = group.low > floor + self.period;
            let burst = !tested && group.peak_gap > gap * 2;
            let evidence = longer && stable && group.prompt >= 2 && (step || burst);
            let repeated = self
                .train
                .is_some_and(|age| group.low.abs_diff(age) < self.period / 2);
            if group.count == INTERVALS {
                self.train = evidence.then_some(group.low);
            }
            if spaced && evidence && (self.limit == 2 || repeated) {
                let state = State::Spacing {
                    floor,
                    low: group.low,
                    high: group.high,
                    until: now + self.period,
                };
                self.adjust(now, self.limit, state);
                return;
            }
        }
        if group.count < INTERVALS {
            return;
        }
        let group = self.group.take().expect("completed group");
        self.consider(now, group, gap);
    }

    fn consider(&mut self, now: Instant, group: Group, gap: Duration) {
        // Only trial a reduction for a sustained, fairly even slowdown.
        let sustained = group.slow * 4 >= INTERVALS * 3 && group.peak_gap <= gap * 2;
        let mean = group.age_sum / INTERVALS;
        // Reserve one response being serviced plus enough to cover the
        // minimum return path at the *delivered* cadence.
        let covered = (self.minimum + self.period / 4)
            .as_nanos()
            .div_ceil(gap.as_nanos());
        let needed = (1 + covered as usize).clamp(2, self.ceiling);
        let old = self.limit;
        let steep_queue = mean > self.minimum + gap + gap / 2;
        let bbr_inflated = !self.minimum.is_zero()
            && mean * 4 >= self.minimum * 5
            && mean > self.minimum + self.period / 2;
        if mean <= self.minimum + self.period {
            if old < self.ceiling {
                self.reopen(now);
            }
        } else if needed > old {
            self.adjust(now, old + 1, State::Monitoring);
        } else if needed < old && sustained && (steep_queue || bbr_inflated) {
            let next_limit = if steep_queue {
                needed
            } else {
                // Moderate RTT inflation contracts smoothly by one slot at a time.
                old.saturating_sub(1).max(needed)
            };
            let removable = (gap * (old - next_limit) as u32).min(mean - self.minimum);
            // On a second capacity drop the early receipts can still be
            // fast. Raise the reference only when the last four ages
            // and delivery intervals both support it. Still require an
            // improvement over the group and check the delivery rate.
            let before = if old < self.ceiling {
                mean.max(group.recent_bound)
            } else {
                mean
            };
            self.adjust(
                now,
                next_limit,
                State::Checking {
                    target_age: (before - removable / 3).min(mean),
                    max_gap: gap + gap / 4,
                },
            );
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

    // Follow the same one-off sampling deadline as the producer. A
    // reply already in flight when it was armed keeps its issue time.
    fn changed(f: &mut Feedback, at: &mut Instant, age: u64) {
        let age = Duration::from_millis(age);
        if let Some(until) = f.paced_until(None)
            && f.changed_at.is_some_and(|t| *at - age >= t)
        {
            *at = (*at).max(until + age);
        }
        f.observe(*at - age, *at, true);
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
    fn a_full_alternating_queue_can_still_contract() {
        // A 4-slot serializer alternates 22/93 ms. Every group of four
        // replies has the same 230 ms age even though a slot is removable.
        let (mut f, start) = sample(4, 98);
        let mut now = start + Duration::from_millis(230);
        for gap in [22, 93].into_iter().cycle().take(13) {
            now += Duration::from_millis(gap);
            f.observe(now - Duration::from_millis(230), now, true);
        }
        assert_eq!(f.limit, 3);
        now += Duration::from_millis(230);
        for (gap, age) in [(93, 208), (22, 137)].into_iter().cycle().take(26) {
            now += Duration::from_millis(gap);
            f.observe(now - Duration::from_millis(age), now, true);
        }
        assert_eq!(f.limit, 3);
    }

    #[test]
    fn a_pause_still_splits_the_group_when_another_reduction_is_possible() {
        let (mut f, start) = sample(6, 60);
        f.period = Duration::from_millis(8);
        let end = series(&mut f, start, 300, 50);
        let mut now = series(&mut f, end, 150, 50) + Duration::from_millis(200);
        assert_eq!(f.limit, 3);
        // Keeping this 158 ms interruption would change the timing of
        // the next trial even though the link could still be saturated.
        for gap in [16, 16, 158].into_iter().cycle().take(21) {
            now += Duration::from_millis(gap);
            f.observe(now - Duration::from_millis(190), now, true);
        }
        assert_eq!(f.limit, 3);
        assert_eq!(f.group.as_ref().unwrap().count, 0);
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
    fn two_slow_replies_do_not_establish_a_second_capacity_drop() {
        // Rounded replay of the variable-rate run with a 33 ms period.
        // The last four ages span 168..248 ms. Their average is high
        // enough to make a reduction to two look better than it is.
        let (mut f, origin) = sample(8, 60);
        f.period = Duration::from_millis(33);
        f.limit = 3;
        f.state = State::Reduced {
            floor: Duration::from_millis(150),
            tested: false,
        };
        for (received, age) in [
            (494, 108),
            (511, 92),
            (622, 169),
            (663, 169),
            (704, 178),
            (721, 100),
            (833, 170),
            (941, 237),
            (1053, 315),
            (1069, 236),
            (1110, 168),
            (1224, 171),
            (1334, 248),
        ] {
            let at = origin + Duration::from_millis(received);
            f.observe(at - Duration::from_millis(age), at, true);
        }
        assert_eq!(f.limit, 2);
        for (received, age) in [
            (1614, 171),
            (1723, 240),
            (1833, 219),
            (1850, 127),
            (1934, 101),
        ] {
            let at = origin + Duration::from_millis(received);
            f.observe(at - Duration::from_millis(age), at, true);
        }
        assert_eq!(f.limit, 8);
    }

    #[test]
    fn alternating_delivery_gaps_can_keep_four_ages_high_without_a_capacity_drop() {
        // Three in flight, alternating short and long service times.
        // The last four replies all took about 261 ms, but a 41 ms gap
        // between successive replies breaks the apparent steady queue.
        let (mut f, origin) = sample(6, 26);
        f.period = Duration::from_millis(33);
        f.limit = 3;
        f.state = State::Reduced {
            floor: Duration::from_millis(150),
            tested: false,
        };
        let mut at = origin + Duration::from_secs(1);
        for (gap, age) in [
            (0, 46),
            (123, 136),
            (40, 143),
            (110, 220),
            (41, 191),
            (40, 192),
            (111, 192),
            (109, 259),
            (41, 261),
            (111, 261),
            (109, 262),
            (41, 261),
            (111, 261),
        ] {
            at += Duration::from_millis(gap);
            f.observe(at - Duration::from_millis(age), at, true);
        }
        assert_eq!(f.limit, 2);
        // Two slots barely improve on the entire group's average.
        for (gap, age) in [(191, 152), (111, 221), (111, 222), (108, 219), (16, 124)] {
            at += Duration::from_millis(gap);
            f.observe(at - Duration::from_millis(age), at, true);
        }
        assert_eq!(f.limit, 6);
    }

    #[test]
    fn do_not_misread_the_leading_edge_of_a_second_bandwidth_drop() {
        let (mut f, now) = sample(8, 62);
        // First bottleneck holds four slots at 8 Mbps.
        let mut end = series(&mut f, now, 192, 25);
        end = series(&mut f, end, 95, 25);
        assert_eq!(f.limit, 4);
        // A second rate switch during one 12-gap group. The first fast
        // ACKs belong to the previous capacity, the tail to the new one.
        end += Duration::from_millis(200);
        for (age, gap) in [
            (96, 25),
            (94, 24),
            (97, 26),
            (125, 53),
            (151, 50),
            (174, 48),
            (197, 48),
            (191, 49),
            (191, 50),
            (193, 49),
            (193, 49),
            (193, 49),
            (193, 49),
        ] {
            end += Duration::from_millis(gap);
            f.observe(end - Duration::from_millis(age), end, true);
        }
        assert_eq!(f.limit, 3);
        // A real improvement from ~193 to 157 ms with little loss of
        // throughput. Compare to the rate just before reducing the limit.
        end += Duration::from_millis(190);
        for _ in 0..5 {
            end += Duration::from_millis(54);
            f.observe(end - Duration::from_millis(157), end, true);
        }
        assert_eq!(f.limit, 3);
        series(&mut f, end, 65, 16);
        assert_eq!(f.limit, 8);
    }

    #[test]
    fn bandwidth_recovery_on_a_longer_path_releases_unused_credits() {
        for base in [2, 62] {
            let (mut f, now) = sample(8, base);
            let end = series(&mut f, now, 395, 50);
            let old = f.limit;
            assert!((2..=3).contains(&old));
            let mut end = series(&mut f, end, 50 * old as u64, 50);
            assert_eq!(f.limit, old);
            // Capacity returns but propagation rises to 180 ms, so an
            // otherwise healthy viewer can only send ACKs in pairs/triples.
            end += Duration::from_millis(200);
            // A pair can probe early. A triple needs a complete group
            // and two fresh rounds before probing with four slots.
            let deadline = end + Duration::from_secs(2);
            for i in 0.. {
                let gap = if i % old == 0 {
                    188 - 16 * (old as u64 - 1)
                } else {
                    16
                };
                end += Duration::from_millis(gap);
                if end > deadline {
                    break;
                }
                changed(&mut f, &mut end, 188);
            }
            assert_eq!(f.limit, 8);
        }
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

    fn reduced_pair() -> (Feedback, Instant) {
        let (mut f, start) = sample(8, 2);
        let end = series(&mut f, start, 395, 50);
        let end = series(&mut f, end, 100, 50);
        assert_eq!(f.limit, 2);
        (f, end)
    }

    fn pair_train(f: &mut Feedback, end: Instant, age: u64, short: u64, n: u32) -> Instant {
        let mut at = end + Duration::from_millis(age);
        for i in 0..=n {
            at += Duration::from_millis(if i % 2 == 1 { short } else { age - short });
            changed(f, &mut at, age);
        }
        at
    }

    fn try_pair(f: &mut Feedback, end: Instant, age: u64) -> Instant {
        let at = pair_train(f, end, age, 16, 5);
        assert_eq!(f.limit, 2);
        let start = f.paced_until(None).expect("spacing check");
        assert_eq!(start, at + f.period);
        let now = start + Duration::from_millis(age);
        f.observe(start, now, true);
        assert_eq!(f.limit, 3);
        assert!(f.paced_until(None).is_none());
        now
    }

    #[test]
    fn delaying_a_queued_change_avoids_an_extra_slot() {
        let (mut f, end) = reduced_pair();
        let at = pair_train(&mut f, end, 181, 16, 5);
        let start = f.paced_until(None).unwrap();
        assert_eq!(start, at + f.period);
        assert_eq!(f.limit, 2);
        // Alternating 165 and 16 ms services always take 181 ms in
        // total. The delayed change is delivered at the same instant.
        let now = at + Duration::from_millis(181);
        f.observe(start, now, true);
        assert_eq!(f.limit, 2);
        assert!(f.paced_until(None).is_none());
        assert_eq!(f.times(), (165_000, 2_000));
        pair_train(&mut f, now, 181, 16, 64);
        assert_eq!(f.limit, 2);
        assert!(matches!(f.state, State::Reduced { tested: true, .. }));
    }

    #[test]
    fn spacing_needs_a_fresh_change_and_ignores_an_older_reply() {
        for (delay, age, change) in [
            (15, 188, true),
            (16, 188, false),
            (16, 0, true),
            (16, 2000, true),
            (16, 210, true),
        ] {
            let (mut f, end) = reduced_pair();
            let at = pair_train(&mut f, end, 188, 16, 5);
            let due = f.paced_until(None).unwrap();
            f.observe(at - f.period, at + Duration::from_millis(5), true);
            assert_eq!(f.paced_until(None), Some(due));
            let start = at + Duration::from_millis(delay);
            f.observe(start, start + Duration::from_millis(age), change);
            assert_eq!(f.limit, 2);
            assert!(f.paced_until(None).is_none());
            assert_eq!(f.times().1, 2000);
        }
    }

    #[test]
    fn spacing_also_checks_larger_reduced_windows() {
        let (mut f, start) = sample(8, 98);
        let end = series(&mut f, start, 397, 50);
        let mut at = series(&mut f, end, 200, 50) + Duration::from_millis(400);
        assert_eq!(f.limit, 4);
        for gap in [165, 16].into_iter().cycle().take(36) {
            at += Duration::from_millis(gap);
            f.observe(at - Duration::from_millis(362), at, true);
            if f.paced_until(None).is_some() {
                break;
            }
        }
        let due = f.paced_until(None).unwrap();
        f.observe(due, at + Duration::from_millis(362), true);
        assert_eq!(f.limit, 4);
        assert!(matches!(f.state, State::Reduced { tested: true, .. }));
    }

    #[test]
    fn alternating_serialization_is_not_evidence_of_a_longer_path() {
        // A 2-slot queue can have almost constant age even though the
        // inter-arrival times alternate. Do not inflate the path minimum.
        for (short, long) in [(22, 93), (16, 84), (22, 78)] {
            let (mut f, end) = reduced_pair();
            pair_train(&mut f, end, short + long, short, 60);
            assert_eq!(f.limit, 2);
            assert_eq!(f.times().1, 2000);
        }
    }

    #[test]
    fn a_probe_does_not_build_a_queue_on_a_partially_recovered_link() {
        let (mut f, end) = reduced_pair();
        let at = try_pair(&mut f, end, 207);
        // 182 ms of propagation, 25 ms of service. A 16 ms tick would
        // add 9 ms of queueing per reply and abort a useful probe.
        let mut issued = at;
        let mut finish = at;
        let mut receipts = Vec::new();
        for _ in 0..3 {
            issued = f.paced_until(Some(issued)).unwrap();
            finish = finish.max(issued) + Duration::from_millis(25);
            receipts.push((issued, finish + Duration::from_millis(182)));
        }
        for (start, now) in receipts {
            f.observe(start, now, true);
        }
        assert_eq!(f.limit, 8);
        assert_eq!(f.times(), (207_000, 207_000));
    }

    #[test]
    fn probe_and_reopening_use_the_last_issue_time_for_one_round() {
        let (mut f, end) = reduced_pair();
        let at = try_pair(&mut f, end, 192);
        let last = at - Duration::from_millis(6);
        // Reusing an old tick six ms after the last issue would issue
        // the extra slot before the next 16 ms application change.
        let spacing = Duration::from_millis(24);
        assert_eq!(f.paced_until(Some(last)), Some(last + spacing));
        let mut opened = at;
        for i in 1..=3 {
            let start = at + spacing * i;
            opened = start + Duration::from_millis(192);
            f.observe(start, opened, true);
        }
        assert_eq!(f.limit, 8);
        // Spread eight slots over 192 ms, until a fresh receipt arrives.
        let deadline = opened + Duration::from_millis(24);
        assert_eq!(f.paced_until(Some(opened)), Some(deadline));
        f.observe(opened - f.period, deadline, true);
        assert_eq!(f.paced_until(Some(opened)), Some(deadline));
        f.observe(opened, opened + Duration::from_millis(192), true);
        assert_eq!(f.paced_until(Some(opened)), None);
    }

    #[test]
    fn opening_never_adds_more_than_a_heartbeat() {
        let (mut f, at) = sample(3, 1200);
        f.adjust(at, 3, State::Opening);
        assert_eq!(f.paced_until(Some(at)), Some(at + HEARTBEAT));
        assert_eq!(f.paced_until(None), None);
    }

    #[test]
    fn a_probe_ignores_older_replies_and_requires_a_full_fresh_round() {
        let (mut f, end) = reduced_pair();
        let at = try_pair(&mut f, end, 188);
        assert_eq!(f.limit, 3);
        // This reply was in flight before the probe. It can neither
        // trigger rollback nor count towards the three new receipts.
        f.observe(
            at - Duration::from_millis(180),
            at + Duration::from_millis(70),
            true,
        );
        for i in 0..3 {
            let start = at + Duration::from_millis(i * 16);
            f.observe(start, start + Duration::from_millis(188), true);
            assert_eq!(f.limit, if i == 2 { 8 } else { 3 });
        }
        assert_eq!(f.times().1, 188000);
    }

    #[test]
    fn extra_queueing_aborts_the_probe_and_suppresses_repeated_attempts() {
        let (mut f, end) = reduced_pair();
        // Two alternating service times can also mimic a 181 ms round trip.
        let at = try_pair(&mut f, end, 181);
        assert_eq!(f.limit, 3);
        let rejected = at + Duration::from_millis(346);
        f.observe(at, rejected, true);
        assert_eq!(f.limit, 2);
        let mut now = rejected + Duration::from_millis(181);
        for i in 0..64 {
            now += Duration::from_millis(if i % 2 == 1 { 16 } else { 165 });
            f.observe(now - Duration::from_millis(181), now, true);
            assert_eq!(f.limit, 2);
            assert_eq!(f.times().1, 2000);
        }
        // A subsequent, distinct path change can still be probed.
        pair_train(&mut f, now, 240, 16, 40);
        assert_eq!(f.limit, 8);
    }

    #[test]
    fn idle_or_invalid_samples_cannot_complete_a_probe() {
        for (age, changed) in [(188, false), (0, true), (2000, true), (85, true)] {
            let (mut f, end) = reduced_pair();
            let at = try_pair(&mut f, end, 188);
            assert_eq!(f.limit, 3);
            f.observe(at, at + Duration::from_millis(age), changed);
            assert_eq!(f.limit, 2);
            assert_eq!(f.times().1, 2000);
        }
    }

    #[test]
    fn steady_serialization_after_a_second_drop_does_not_warrant_a_probe() {
        // Two slow service times can add up to a very stable receipt age.
        // A speculative third slot here would inflate the tail by one frame.
        for (age, short) in [(200, 100), (215, 90)] {
            let (mut f, end) = reduced_pair();
            pair_train(&mut f, end, age, short, 48);
            assert_eq!(f.limit, 2);
            assert_eq!(f.times().1, 2000);
        }
    }

    #[test]
    fn an_idle_interruption_allows_a_later_fresh_train() {
        let (mut f, end) = reduced_pair();
        let at = try_pair(&mut f, end, 192);
        assert_eq!(f.limit, 3);
        // After adding a slot, it may be sampled just before the next draw.
        // Its small Idle is inconclusive, and must not count as a change.
        let at = at + Duration::from_millis(192);
        f.observe(at - Duration::from_millis(192), at, true);
        let at = at + Duration::from_millis(8);
        f.observe(at - Duration::from_millis(183), at, false);
        assert_eq!(f.limit, 2);
        assert_eq!(f.times().1, 2000);
        pair_train(&mut f, at, 192, 16, 24);
        assert_eq!(f.limit, 8);
    }

    #[test]
    fn a_long_credit_gap_can_hide_a_path_change_at_the_same_age() {
        // Establish a four-slot equilibrium with a higher path minimum.
        let (mut f, start) = sample(8, 140);
        let end = series(&mut f, start, 395, 50);
        let mut at = series(&mut f, end, 192, 48);
        assert_eq!(f.limit, 4);
        at += Duration::from_millis(192);
        let mut train = [17, 17, 54, 108].into_iter().cycle();
        for gap in train.by_ref().take(30) {
            at += Duration::from_millis(gap);
            changed(&mut f, &mut at, 192);
        }
        // After the spacing check, the extra slot is still on trial.
        assert_eq!(f.limit, 5);
        for gap in train.take(4) {
            at += Duration::from_millis(gap);
            changed(&mut f, &mut at, 192);
        }
        assert_eq!(f.limit, 8);
    }

    #[test]
    fn the_path_floor_includes_the_new_round() {
        let (mut f, end) = reduced_pair();
        let at = try_pair(&mut f, end, 192);
        assert_eq!(f.limit, 3);
        for (i, age) in [191, 187, 189].into_iter().enumerate() {
            let start = at + Duration::from_millis(i as u64 * 16);
            f.observe(start, start + Duration::from_millis(age), true);
            let (latest, minimum) = f.times();
            assert!(minimum <= latest);
        }
        assert_eq!(f.limit, 8);
        assert_eq!(f.times(), (189000, 187000));
    }

    #[test]
    fn a_single_stable_group_between_stalls_is_inconclusive() {
        // A 65 ms serialized frame among mostly 8 ms frames can leave
        // a brief three-slot pattern (one fast reply per round).
        let (mut f, start) = sample(4, 62);
        let end = series(&mut f, start, 200, 50);
        let mut at = series(&mut f, end, 150, 50) + Duration::from_millis(200);
        assert_eq!(f.limit, 3);
        for gap in [98, 76, 16].into_iter().cycle().take(13) {
            at += Duration::from_millis(gap);
            changed(&mut f, &mut at, 190);
        }
        assert_eq!(f.limit, 3);
        // A new slow reply invalidates the train. The next stable group
        // must earn its own confirmation.
        at += Duration::from_millis(134);
        f.observe(at - Duration::from_millis(247), at, true);
        for gap in [98, 76, 16].into_iter().cycle().take(26) {
            at += Duration::from_millis(gap);
            changed(&mut f, &mut at, 190);
            assert_eq!(f.limit, 3);
        }
        for gap in [98, 76, 16].into_iter().cycle().take(15) {
            at += Duration::from_millis(gap);
            changed(&mut f, &mut at, 190);
        }
        assert_eq!(f.limit, 4);
        assert_eq!(f.times().1, 190000);
    }

    #[test]
    fn a_mixed_transition_group_does_not_hide_a_three_slot_train() {
        let (mut f, start) = sample(8, 62);
        let end = series(&mut f, start, 395, 50);
        let mut at = series(&mut f, end, 150, 50) + Duration::from_millis(210);
        assert_eq!(f.limit, 3);
        // The first group straddles a path switch. Its shortest receipt
        // (~174 ms) is only 15 ms below the new steady age.
        for i in 0..=INTERVALS {
            let age = match i {
                0 => 206,
                1 => 174,
                _ => 189,
            };
            at += Duration::from_millis([110, 17, 67][i as usize % 3]);
            f.observe(at - Duration::from_millis(age), at, true);
        }
        assert_eq!(f.limit, 3);
        // Earn a full group and two more triples before spacing a
        // sample. It must succeed before we try the fourth slot.
        let mut train = [110, 17, 67].into_iter().cycle();
        for gap in train.by_ref().take(27) {
            at += Duration::from_millis(gap);
            changed(&mut f, &mut at, 189);
        }
        assert_eq!(f.limit, 4);
        for gap in train.take(3) {
            at += Duration::from_millis(gap);
            changed(&mut f, &mut at, 189);
        }
        assert_eq!(f.limit, 8);
    }

    #[test]
    fn bbr_baseline_inflation_contracts_smoothly_and_recovers() {
        let (mut f, mut now) = sample(8, 60);
        assert_eq!(f.baseline_rtt(), Some(Duration::from_millis(60)));
        assert_eq!(f.smoothed_rtt(), Some(Duration::from_millis(60)));
        assert!((f.rtt_inflation() - 1.0).abs() < 1e-6);

        // Delivery rate tracking captures peak throughput across sized replies.
        now += Duration::from_millis(60);
        f.observe_bytes(now - Duration::from_millis(60), now, 60_000, false);
        let (last_bps, max_bps) = f.delivery_rate_bps();
        assert_eq!(last_bps, 1_000_000);
        assert_eq!(max_bps, 1_000_000);

        // Moderate sustained queuing delay (90 ms = 1.5x baseline, 30 ms queue)
        // at 25 ms gaps is below the old steep-queue rule (60 + 25 + 12.5 = 97.5 ms),
        // so BBR inflation steps down smoothly from 8 -> 7.
        let end = series(&mut f, now, 90, 25);
        assert_eq!(f.limit, 7);
        assert!(f.rtt_inflation() > 1.4);
        assert_eq!(f.baseline_rtt(), Some(Duration::from_millis(60)));

        // Removing one slot lowers queueing delay (78 ms beats target ~81.7 ms
        // while still above min + period = 76 ms); because 78 ms is still >= 1.25x
        // baseline (75 ms), the next completed group steps smoothly to 6.
        let end = series(&mut f, end, 78, 25);
        assert_eq!(f.limit, 6);
        // Recovery back to baseline RTT reopens cleanly to target depth 8.
        series(&mut f, end, 60, 16);
        assert_eq!(f.limit, 8);
        assert!((f.rtt_inflation() - 1.0).abs() < 0.05);
    }

    #[test]
    fn bbr_tracks_lower_baseline_and_ignores_minor_jitter() {
        let (mut f, mut now) = sample(6, 50);
        assert_eq!(f.baseline_rtt(), Some(Duration::from_millis(50)));
        // A 1.16x RTT bump (58 ms vs 50 ms) is within tolerance and must not contract.
        now = series(&mut f, now, 58, 24);
        assert_eq!(f.limit, 6);
        // A genuinely lower path RTT updates baseline and resets smoothed RTT.
        now += Duration::from_millis(20);
        f.observe(now - Duration::from_millis(20), now, false);
        assert_eq!(f.baseline_rtt(), Some(Duration::from_millis(20)));
        assert_eq!(f.smoothed_rtt(), Some(Duration::from_millis(20)));
        assert!((f.rtt_inflation() - 1.0).abs() < 1e-6);
    }
}
