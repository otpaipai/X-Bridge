//! Exercise the same transport and View as the real client. This example only
//! recognizes test images produced by tests/ticker.c on the same Linux host.
#![forbid(unsafe_code)]
#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
mod linux {
    use anyhow::{Context, Result, ensure};
    use clap::Parser;
    use rustix::time::{ClockId, clock_gettime};
    use std::time::Duration;
    use xb_client::live::View;
    use xb_protocol::control::Id;
    use xb_protocol::window::Window;
    use xb_transport::ClientEndpoint;

    #[derive(Parser)]
    pub struct Config {
        #[command(flatten)]
        endpoint: ClientEndpoint,
        id: Id,
        #[arg(long, value_parser=clap::value_parser!(u64).range(1..=120))]
        seconds: u64,
        #[arg(long, default_value_t=1,value_parser=clap::value_parser!(u8).range(1..=8))]
        window: u8,
    }

    fn now_us() -> u64 {
        let t = clock_gettime(ClockId::Monotonic);
        t.tv_sec as u64 * 1_000_000 + t.tv_nsec as u64 / 1000
    }

    pub async fn run() -> Result<()> {
        let options = Config::parse();
        let mut wire = options.endpoint.connect().await?;
        let mut view = View::attach(&mut wire, options.id).await?;
        ensure!(view.step(&mut wire, &[]).await?, "no baseline");
        let start = now_us();
        let end = start + options.seconds * 1_000_000;
        let window = (options.window > 1).then_some(Window {
            depth: options.window,
            period_ms: 16,
        });
        let mut due = tokio::time::Instant::now();
        let mut last = 0;
        println!("begin_us,applied_us,frame,changed,bytes,elapsed_us");
        while now_us() < end {
            if window.is_none() && tokio::time::Instant::now() < due {
                tokio::time::sleep_until(due).await;
            }
            let period = Duration::from_millis(16);
            if due.elapsed() >= period {
                due = tokio::time::Instant::now();
            }
            due += period;
            let before = view.bytes;
            let begin = now_us();
            let changed = view.advance(&mut wire, window, u64::MAX).await?;
            let now = now_us();
            let image = view.desktop.read().unwrap();
            let (size, pixels) = image.image().context("no image")?;
            ensure!(size.w >= 860 && size.h >= 590, "ticker outside desktop");
            let rgb = |x: usize, y: usize| {
                let n = (x + y * size.w as usize) * 4;
                u32::from_le_bytes([pixels[n], pixels[n + 1], pixels[n + 2], 0])
            };
            let frame = rgb(224, 174);
            ensure!(
                frame > 0 && frame >= last && frame ^ rgb(856, 586) == 0xffffff,
                "incoherent marker {frame} after {last}"
            );
            last = frame;
            println!(
                "{begin},{now},{frame},{},{},{}",
                u8::from(changed),
                view.bytes - before,
                now - start
            );
        }
        while view.pending() > 0 {
            view.advance(&mut wire, None, u64::MAX).await?;
        }
        ensure!(view.resets == 1, "unexpected baseline");
        view.detach(&mut wire).await?;
        wire.finish().await
    }
}

#[cfg(target_os = "linux")]
#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    linux::run().await
}
