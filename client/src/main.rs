//! Command line client and headless pixel verifier.
#![forbid(unsafe_code)]
use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use xb_client::{clipboard, files, info, live, output};
use xb_protocol::{
    MAX_BODY, Size, applied,
    control::{Control, Id},
    decode_frame,
};
use xb_raster::Desktop;
use xb_transport::{ClientEndpoint, Wire};

#[derive(Parser)]
#[command(version)]
struct Options {
    #[command(flatten)]
    endpoint: ClientEndpoint,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Exercise a live desktop and optionally save its last image.
    Observe(live::Observe),
    /// Put a UTF-8 text file on the remote desktop clipboard.
    ClipboardSet {
        id: Id,
        source: PathBuf,
    },
    /// Save remote clipboard text into a new UTF-8 file.
    ClipboardGet {
        id: Id,
        #[arg(long)]
        out: PathBuf,
    },
    /// Send one regular file to the session's X-Bridge/Inbox without overwriting.
    Send {
        id: Id,
        source: PathBuf,
    },
    /// List eligible user files in the session's X-Bridge/Outbox.
    Files {
        id: Id,
    },
    /// Fetch one Outbox file into a new local file.
    Receive {
        id: Id,
        name: String,
        #[arg(long)]
        out: PathBuf,
    },
    List,
    Create {
        name: String,
        /// Initial root size, e.g. 2560x1440. Defaults to the service setting.
        #[arg(long,value_parser=xb_protocol::control::parse_size)]
        size: Option<Size>,
    },
    /// Change the size of an existing desktop without restarting its apps.
    Resize {
        id: Id,
        #[arg(num_args=1..,required=true,value_parser=xb_protocol::control::parse_size)]
        sizes: Vec<Size>,
    },
    Info {
        id: Id,
    },
    /// Attach to a recorded session and acknowledge each verified frame.
    Attach {
        id: Id,
        /// Directory of independent NNNNNN.bgra validation images.
        #[arg(long)]
        verify: Option<PathBuf>,
        /// Request a full reset once at this trace position.
        #[arg(long)]
        invalidate: Option<u64>,
        /// Hold the controller lease for a contention test.
        #[arg(long, default_value_t = 0)]
        hold_ms: u64,
    },
    /// Terminate an idle session only if the observed epoch still matches.
    Terminate {
        id: Id,
        #[arg(long)]
        epoch: u64,
    },
}

fn verify_image(d: &Desktop, root: &Path, n: u64) -> Result<()> {
    let path = root.join(format!("{n:06}.bgra"));
    let expected = std::fs::read(&path).with_context(|| path.display().to_string())?;
    let (size, actual) = d.image().context("no framebuffer")?;
    ensure!(expected.len() == actual.len(), "image length mismatch");
    if let Some(i) = actual.iter().zip(&expected).position(|(a, b)| a != b) {
        let index = i / 4;
        bail!(
            "pixel mismatch at frame {n} ({}, {})",
            index % size.w as usize,
            index / size.w as usize
        );
    }
    Ok(())
}

async fn attach(
    wire: &mut Wire,
    id: Id,
    oracle: Option<&Path>,
    mut invalidate: Option<u64>,
    hold: u64,
) -> Result<()> {
    let Control::Attached(s) = wire.request(Control::Attach(id)).await? else {
        bail!("expected attachment")
    };
    ensure!(
        s.id == id && !s.live && hold <= 10000,
        "bad attachment or hold interval"
    );
    output(json!({"attached":info(&s)}))?;
    if hold != 0 {
        tokio::time::sleep(Duration::from_millis(hold)).await;
    }
    let mut desktop = Desktop::new(s.epoch)?;
    let mut committed = 0u64;
    let mut sent = 0;
    let mut bytes = 0usize;
    let mut resets = 0;
    let start = Instant::now();
    loop {
        let packet = wire.read(MAX_BODY).await?;
        if let Ok(Control::Complete(stamp)) = Control::decode(&packet) {
            ensure!(
                stamp == desktop.stamp() && !desktop.needs_reset() && invalidate.is_none(),
                "incomplete recording"
            );
            ensure!(
                wire.request(Control::Detach(stamp)).await? == Control::Detached(stamp),
                "detach failed"
            );
            output(
                json!({"id":id.to_string(),"epoch":s.epoch,"applied":committed,"received":sent,
                "resets":resets,"verified":oracle.is_some(),"bytes":bytes,
                "elapsed_us":start.elapsed().as_micros() as u64}),
            )?;
            return Ok(());
        }
        let f = decode_frame(&packet)?;
        ensure!(
            f.stamp.epoch == s.epoch && f.stamp.frame == sent + 1 && f.size == s.size,
            "invalid stamp or geometry"
        );
        sent += 1;
        bytes += packet.body.len() + xb_protocol::HEADER;
        if invalidate == Some(committed + 1) {
            invalidate = None;
            desktop.invalidate();
            wire.send(&applied(f.stamp, false)).await?;
            continue;
        }
        if f.base == 0 {
            resets += 1;
        }
        let stamp = match desktop.apply(&f) {
            Ok(stamp) => stamp,
            Err(e) => {
                wire.send(&applied(f.stamp, false)).await?;
                if f.base == 0 {
                    return Err(e.into());
                }
                continue;
            }
        };
        committed += 1;
        if let Some(dir) = oracle {
            verify_image(&desktop, dir, committed)?;
        }
        wire.send(&applied(stamp, true)).await?;
        output(
            json!({"frame":stamp.frame,"index":committed,"base":f.base,"ops":f.ops.len(),
                      "verified":oracle.is_some()}),
        )?;
    }
}

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
    let args = Options::parse();
    let mut wire = args.endpoint.connect().await?;
    match args.action {
        Action::Observe(observation) => {
            live::observe(&mut wire, &args.endpoint, observation).await?
        }
        Action::ClipboardSet { id, source } => {
            clipboard::command(
                &args.endpoint,
                &mut wire,
                id,
                clipboard::Action::Set(source),
            )
            .await?
        }
        Action::ClipboardGet { id, out } => {
            clipboard::command(&args.endpoint, &mut wire, id, clipboard::Action::Get(out)).await?
        }
        Action::Send { id, source } => {
            files::command(&args.endpoint, &mut wire, id, files::Request::Send(source)).await?
        }
        Action::Files { id } => {
            files::command(&args.endpoint, &mut wire, id, files::Request::List).await?
        }
        Action::Receive { id, name, out } => {
            files::command(
                &args.endpoint,
                &mut wire,
                id,
                files::Request::Receive {
                    name,
                    destination: out,
                },
            )
            .await?
        }
        Action::List => {
            let Control::Sessions(items) = wire.request(Control::List).await? else {
                bail!("expected session list")
            };
            output(json!(items.iter().map(info).collect::<Vec<_>>()))?;
        }
        Action::Create { name, size } => {
            let request = match size {
                Some(size) => Control::CreateSized(name, size),
                None => Control::Create(name),
            };
            let Control::Details(s) = wire.request(request).await? else {
                bail!("expected new session")
            };
            output(info(&s))?;
        }
        Action::Resize { id, sizes } => {
            let mut view = live::View::attach(&mut wire, id).await?;
            view.step(&mut wire, &[]).await?;
            let mut applied = 0;
            for size in &sizes {
                if !view.resize(&mut wire, *size).await? {
                    break;
                }
                applied += 1;
            }
            let mut summary = info(&view.session);
            summary["resets"] = json!(view.resets);
            summary["accepted"] = json!(applied);
            view.detach(&mut wire).await?;
            ensure!(applied == sizes.len(), "desktop size unavailable");
            output(summary)?;
        }
        Action::Info { id } => {
            let Control::Details(s) = wire.request(Control::Get(id)).await? else {
                bail!("expected details")
            };
            ensure!(s.id == id);
            output(info(&s))?;
        }
        Action::Attach {
            id,
            verify,
            invalidate,
            hold_ms,
        } => attach(&mut wire, id, verify.as_deref(), invalidate, hold_ms).await?,
        Action::Terminate { id, epoch } => {
            ensure!(wire.request(Control::Terminate(id, epoch)).await? == Control::Terminated(id));
            output(json!({"terminated":id.to_string()}))?;
        }
    }
    wire.finish().await
}
