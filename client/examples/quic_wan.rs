//! Linux-only pixel observer for tests/quic_wan.py. Uses the GUI's actual
//! receive/credit path and the same monotonic clock as tests/ticker.c.
#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    use anyhow::{Context, ensure};
    use clap::Parser;
    use rustix::time::{ClockId, clock_gettime};
    use std::{
        fs,
        io::{BufWriter, Write},
        path::PathBuf,
    };
    use xb_client::live::{AdvanceEvent, View};
    use xb_protocol::{control::Id, window::Window};
    use xb_transport::ClientEndpoint;

    #[derive(Parser)]
    struct Args {
        #[command(flatten)]
        endpoint: ClientEndpoint,
        #[arg(long)]
        id: Id,
        #[arg(long)]
        output: PathBuf,
    }
    let args = Args::parse();
    let mut wire = args.endpoint.connect().await?;
    let mut view = View::attach(&mut wire, args.id).await?;
    let mut log = BufWriter::new(fs::File::create(args.output.join("visible.csv"))?);
    let stop = args.output.join("stop");
    let window = Window {
        depth: 6,
        period_ms: 16,
    };
    let mut ready = false;
    loop {
        let running = !stop.exists();
        if !running && view.pending() == 0 {
            break;
        }
        let event = view
            .advance_or_preview(&mut wire, running.then_some(window), u64::MAX)
            .await?;
        if event == AdvanceEvent::Idle {
            continue;
        }
        let mut desktop = view.desktop.write().unwrap();
        let (size, pixels) = desktop.composited_bgra().context("no image")?;
        ensure!(
            (size.w, size.h) == (1280, 800),
            "unexpected test desktop size"
        );
        let rgb = |x: usize, y: usize| {
            let i = (y * size.w as usize + x) * 4;
            u32::from_le_bytes(pixels[i..i + 4].try_into().unwrap()) & 0xffffff
        };
        let n = rgb(223, 173);
        let other = rgb(856, 586);
        let ts = clock_gettime(ClockId::Monotonic);
        let us = ts.tv_sec * 1_000_000 + ts.tv_nsec / 1_000;
        writeln!(log, "{us},{event:?},{n},{other}")?;
        if !ready {
            println!("ready {}", if wire.is_quic() { "quic" } else { "tcp" });
            ready = true;
        }
    }
    log.flush()?;
    {
        let mut desktop = view.desktop.write().unwrap();
        let (_, pixels) = desktop.composited_bgra().context("no final image")?;
        fs::write(args.output.join("final.bgra"), pixels)?;
    }
    view.detach(&mut wire).await
}

#[cfg(not(target_os = "linux"))]
fn main() {}
