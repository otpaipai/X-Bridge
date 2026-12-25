//! Deterministic FIFO experiment for the actual window controller.
//! Run with `cargo run --release -p xb-server --example window_model`.
//! No X server, sockets or sleeps. All internal times are microseconds.
#[path = "../src/live/window/feedback.rs"]
mod feedback;

use clap::Parser;
use feedback::Feedback;
use std::{collections::VecDeque, time::Duration};
use tokio::time::Instant;
use xb_protocol::window::Window;

// Same parent constant as live/window.rs. The link model only emits changes
// after its initial idle receipt. It does not simulate an X11 desktop.
const HEARTBEAT: Duration = Duration::from_millis(128);
const SEC: u64 = 1_000_000;

// The same experiment also builds against the unmodified preview
// controller, which has no pacing deadline. An inherent method on the
// current Feedback takes precedence over this compatibility shim.
#[allow(dead_code)]
trait Preview {
    fn paced_until(&self, _previous: Option<Instant>) -> Option<Instant> {
        None
    }
}
impl Preview for Feedback {}

struct Run {
    family: &'static str,
    scenario: usize,
    base: u64,
    window: Window,
    seed: u64,
    span: u64,
}

impl Run {
    // Cases specify service and jitter in ms. Return all three times in µs.
    // The first nine cases predate the extended and validation sweeps.
    fn link(&self, t: u64, seq: usize, random: &mut impl FnMut(u64) -> u64) -> (u64, u64, u64) {
        let phase = (t / self.span) as usize;
        let mut rtt = self.base;
        let mut jitter = 1;
        let s = self.scenario;
        let ms = if self.family == "original" {
            match s {
                0 => [5, 25, 50, 5, 5][phase],
                1 | 2 => {
                    rtt = [self.base, 62_000, 182_000, 62_000, self.base][phase];
                    if s == 2 {
                        jitter = 6;
                    }
                    5
                }
                7 => {
                    if random(90) == 0 {
                        110
                    } else {
                        5
                    }
                }
                8 => {
                    if matches!(phase, 2 | 3) {
                        rtt = 182_000;
                    }
                    [5, 50, 5, 5, 5][phase]
                }
                _ if phase == 0 || phase == 4 => 5,
                3 => match random(16) {
                    0 => 135,
                    1 | 2 => 80,
                    3..=8 => 47,
                    _ => 17,
                },
                4 => {
                    if random(10) < 3 {
                        93
                    } else {
                        22
                    }
                }
                5 => {
                    rtt = 182_000;
                    35
                }
                6 => {
                    rtt = 182_000;
                    jitter = 5;
                    50
                }
                _ => unreachable!(),
            }
        } else if phase == 0 || phase == 4 {
            5
        } else if phase == 1 && !matches!(s, 23 | 31) {
            if s == 21 { 25 } else { 50 }
        } else {
            match s {
                0..=5 => [[16, 83], [18, 75], [22, 93], [90, 125], [5, 50], [16, 165]][s][seq % 2],
                6 => {
                    if random(10) < 3 {
                        93
                    } else {
                        16
                    }
                }
                7 => [16, 41, 110][random(3) as usize],
                8 => {
                    if random(10) < 3 {
                        96
                    } else {
                        24
                    }
                }
                9..=20 => {
                    let (path, service) = [
                        (182, 50),
                        (122, 50),
                        (182, 25),
                        (182, 16),
                        (122, 16),
                        (142, 5),
                        (122, 5),
                        (92, 5),
                        (252, 5),
                        (182, 5),
                        (182, 15),
                        (182, 50),
                    ][s - 9];
                    rtt = path * 1000;
                    if s >= 18 {
                        jitter = 6;
                    }
                    service
                }
                21 => 50,
                22 => 100,
                23 => {
                    rtt = if phase == 1 { 62_000 } else { 182_000 };
                    jitter = 8;
                    5
                }
                24 => {
                    rtt = 112_000;
                    if phase == 2 { 5 } else { 40 }
                }
                25 => {
                    if seq % 12 == 1 {
                        140
                    } else {
                        17
                    }
                }
                26 => {
                    if seq % 8 == 1 {
                        120
                    } else {
                        20
                    }
                }
                27 => [15, 15, 67][seq % 3],
                28 => {
                    let elapsed = t - 2 * self.span;
                    return (50_000 - 45_000 * elapsed / (2 * self.span), rtt, 1000);
                }
                29 => {
                    rtt = 182_000;
                    if seq % 16 == 15 { 65 } else { 8 }
                }
                30 => {
                    let elapsed = (t - 2 * self.span).min(self.span);
                    rtt += (182_000 - rtt) * elapsed / self.span;
                    5
                }
                31 => {
                    jitter = 10;
                    19
                }
                _ => unreachable!(),
            }
        };
        (ms * 1000, rtt, jitter * 1000)
    }

    fn simulate(&self, shift_us: Option<i64>) {
        let mut rng = self.seed
            + if self.family == "validation" {
                71011
            } else {
                9001
            };
        let mut random = |bound| {
            rng = rng
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (rng >> 16) % bound
        };
        let start = Instant::now();
        let at = |us| start + Duration::from_micros(us);
        let mut feedback = Feedback::new(self.window);
        feedback.observe(start, at(self.base), false);
        let mut pending = VecDeque::new();
        let mut tx = self.base;
        let origin = (tx + random(480_000))
            .checked_add_signed(shift_us.unwrap_or_default())
            .expect("phase shift exceeds warmup");
        let (mut finish, mut ack, mut visible) = (0, 0, 0);
        let mut frames = Vec::new();
        while tx < origin + 5 * self.span {
            while let Some(&(issued, arrived)) = pending.front() {
                if arrived > tx && pending.len() < feedback.limit {
                    break;
                }
                pending.pop_front();
                tx = tx.max(arrived);
                feedback.observe(at(issued), at(arrived), true);
                assert!((2..=usize::from(self.window.depth)).contains(&feedback.limit));
                let (age, minimum) = feedback.times();
                assert!(minimum <= age);
            }
            let previous = pending.back().map(|&(issued, _)| at(issued));
            if let Some(deadline) = feedback.paced_until(previous) {
                let target = deadline.duration_since(start).as_micros() as u64;
                if target > tx {
                    tx = target;
                    // Receipts can arrive while the producer is asleep.
                    continue;
                }
            }
            let elapsed = tx.saturating_sub(origin);
            if elapsed >= 5 * self.span {
                break;
            }
            let (service, path, noise) = self.link(elapsed, frames.len(), &mut random);
            finish = finish.max(tx) + service - 500 + random(1001);
            ack = ack.max(finish + path + random(noise * 2 + 1) - noise);
            visible = visible.max(finish + path / 2);
            pending.push_back((tx, ack));
            frames.push((tx, ack - tx, visible));
            tx += u64::from(self.window.period_ms) * 1000;
        }
        // Separate per-reply ages from time spent looking at a held frame.
        // A phase boundary doesn't clear the last visible frame.
        let mut cursor = 0;
        let mut held = Vec::new();
        for phase in 0..5 {
            let begin = origin + phase * self.span + SEC;
            let end = origin + (phase + 1) * self.span;
            let mut ages: Vec<_> = frames
                .iter()
                .filter(|&&(sent, _, _)| (begin..end).contains(&sent))
                .map(|&(_, age, _)| age)
                .collect();
            held.clear();
            let first = frames.partition_point(|&(_, _, shown)| shown < begin);
            let count = frames.partition_point(|&(_, _, shown)| shown < end) - first;
            for now in (begin..end).step_by(1000) {
                while cursor + 1 < frames.len() && frames[cursor + 1].2 <= now {
                    cursor += 1;
                }
                assert!(frames[cursor].2 <= now);
                held.push(now - frames[cursor].0);
            }
            if let Some(delta) = shift_us {
                print!("{delta},");
            }
            println!(
                "{},{},{},{},{},{},{},{},{},{},{},{},{},{}",
                self.family,
                self.window.period_ms,
                self.scenario,
                self.seed,
                self.base,
                self.window.depth,
                phase,
                self.span / SEC - 1,
                ages.len(),
                percentile(&mut ages, 90),
                percentile(&mut ages, 99),
                count,
                percentile(&mut held, 90),
                percentile(&mut held, 99)
            );
        }
    }
}

fn percentile(data: &mut [u64], p: usize) -> u64 {
    let index = (data.len() * p - 1) / 100;
    *data.select_nth_unstable(index).1
}

#[derive(Parser)]
struct Options {
    /// Add the same offset to each run's seed, for independent repetitions.
    #[arg(long, default_value_t = 0)]
    seed_offset: u32,
    /// Recheck sensitive configurations with nearby clocks and new seeds.
    #[arg(long, conflicts_with = "seed_offset")]
    follow_up: bool,
}

fn follow_up() {
    // Six cases from the period-only probe, two variable-rate failures
    // from the next revision and eight outliers from the final sweep.
    for (family, period_ms, scenario, base, depth, seed) in [
        ("validation", 16, 11, 60_000, 8, 139),
        ("extended", 16, 11, 62_000, 8, 1),
        ("validation", 33, 7, 60_000, 8, 136),
        ("validation", 8, 21, 60_000, 5, 132),
        ("validation", 8, 29, 3_000, 7, 4_000_118),
        ("validation", 16, 11, 60_000, 5, 170),
        ("validation", 33, 7, 26_000, 6, 123),
        ("validation", 8, 7, 60_000, 6, 1_000_174),
        ("validation", 8, 6, 60_000, 7, 1_000_113),
        ("validation", 8, 7, 60_000, 5, 8_000_127),
        ("validation", 8, 6, 60_000, 6, 32_000_156),
        ("validation", 8, 7, 60_000, 6, 121),
        ("validation", 8, 14, 60_000, 4, 1_000_173),
        ("validation", 8, 18, 3_000, 4, 8_000_119),
        ("validation", 8, 21, 60_000, 5, 1_000_122),
        ("validation", 16, 29, 3_000, 4, 4_000_116),
    ] {
        let mut run = Run {
            family,
            scenario,
            base,
            window: Window { depth, period_ms },
            seed,
            span: if family == "validation" { 7 } else { 6 } * SEC,
        };
        run.simulate(Some(0));
        for step in 1..=40 {
            run.simulate(Some(-step * 25));
            run.simulate(Some(step * 25));
        }
        for seed in 16_000_000..16_004_096 {
            run.seed = seed;
            run.simulate(Some(0));
        }
    }
}

fn main() {
    let options = Options::parse();
    if options.follow_up {
        print!("shift_us,");
    }
    println!(
        "family,period_ms,scenario,seed,base_us,depth,phase,seconds,sent,ack90_us,ack99_us,shown,held90_us,held99_us"
    );
    if options.follow_up {
        return follow_up();
    }
    let offset = u64::from(options.seed_offset);
    for (family, count, seeds) in [("original", 9, 50), ("extended", 32, 24)] {
        for scenario in 0..count {
            for base in [2_000, 62_000] {
                for depth in [4, 6, 8] {
                    let window = Window {
                        depth,
                        period_ms: 16,
                    };
                    for seed in offset..offset + seeds {
                        Run {
                            family,
                            scenario,
                            base,
                            window,
                            seed,
                            span: 6 * SEC,
                        }
                        .simulate(None);
                    }
                }
            }
        }
    }
    for period_ms in [8, 16, 33, 100] {
        for scenario in [
            0, 2, 6, 7, 9, 10, 11, 12, 14, 15, 16, 17, 18, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29,
            30, 31,
        ] {
            for base in [3_000, 26_000, 60_000] {
                for depth in 3..=8 {
                    let window = Window { depth, period_ms };
                    for seed in offset + 113..offset + 177 {
                        Run {
                            family: "validation",
                            scenario,
                            base,
                            window,
                            seed,
                            span: 7 * SEC,
                        }
                        .simulate(None);
                    }
                }
            }
        }
    }
}
