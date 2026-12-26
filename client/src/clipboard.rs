//! Explicit text exchange on a separately authenticated connection.
use crate::connection::Connection;
use crate::{files::Pending, live::View};
use anyhow::{Result, bail, ensure};
use std::{path::PathBuf, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::watch,
};
use xb_protocol::{
    control::{Channel, Id, Ticket},
    exchange::{Clipboard, TEXT_LIMIT, text},
};
use xb_transport::Wire;

pub async fn exchange(
    endpoint: &Connection,
    ticket: &Ticket,
    request: Clipboard,
) -> Result<Clipboard> {
    let reading = matches!(request, Clipboard::Read);
    ensure!(
        reading || matches!(request, Clipboard::Write(_)),
        "clipboard direction"
    );
    let msg = request.encode(ticket.epoch)?;
    let mut channel = endpoint.bind(ticket, Channel::Clipboard).await?;
    channel.send(&msg).await?;
    let reply = Clipboard::decode(channel.read(TEXT_LIMIT).await?, ticket.epoch)?;
    channel.finish().await?;
    match (&reply, reading) {
        (Clipboard::Value(_), true) | (Clipboard::Done, false) => Ok(reply),
        (Clipboard::Unsupported, _) => {
            bail!("no supported clipboard text, invalid size, or selection timeout")
        }
        _ => bail!("unexpected clipboard response"),
    }
}

/// Maintain a background `Clipboard::Watch` subscription while `stop` is false,
/// automatically re-subscribing across idle read timeouts without clobbering
/// the local clipboard on initial attach.
pub async fn watch(
    endpoint: &Connection,
    ticket: &Ticket,
    mut stop: watch::Receiver<bool>,
    mut on_value: impl FnMut(String),
) {
    while !*stop.borrow() {
        let run_once = async {
            let mut channel = endpoint.bind(ticket, Channel::Clipboard).await?;
            channel
                .send(&Clipboard::Watch.encode(ticket.epoch)?)
                .await?;
            loop {
                let packet = channel.read(TEXT_LIMIT).await?;
                if let Clipboard::Value(s) = Clipboard::decode(packet, ticket.epoch)? {
                    on_value(s);
                }
            }
            #[allow(unreachable_code)]
            Ok::<(), anyhow::Error>(())
        };
        let outcome = tokio::select! {
            biased;
            _ = stop.changed() => {
                if *stop.borrow() {
                    break;
                }
                Ok(())
            }
            res = run_once => res,
        };
        if *stop.borrow() {
            break;
        }
        let retry_delay = match outcome {
            Err(ref e) if format!("{e:#}").contains("elapsed") => Duration::from_millis(50),
            Ok(()) => Duration::from_millis(50),
            Err(_) => Duration::from_secs(1),
        };
        tokio::select! {
            biased;
            _ = stop.changed() => {
                if *stop.borrow() {
                    break;
                }
            }
            _ = tokio::time::sleep(retry_delay) => {}
        }
    }
}

pub enum Action {
    Set(PathBuf),
    Get(PathBuf),
}

pub async fn command(endpoint: &Connection, wire: &mut Wire, id: Id, action: Action) -> Result<()> {
    let (message, sent) = match &action {
        Action::Get(path) => {
            ensure!(!path.try_exists()?, "destination already exists");
            (Clipboard::Read, 0)
        }
        Action::Set(path) => {
            ensure!(
                tokio::fs::symlink_metadata(path).await?.is_file(),
                "expected a regular file"
            );
            let mut bytes = Vec::new();
            tokio::fs::File::open(path)
                .await?
                .take(TEXT_LIMIT as u64 + 1)
                .read_to_end(&mut bytes)
                .await?;
            let s = text(&bytes)?.replace("\r\n", "\n");
            let size = s.len();
            (Clipboard::Write(s), size)
        }
    };
    let view = View::attach(wire, id).await?;
    let epoch = view.session.epoch;
    let ticket = view.authorize(wire).await?;
    let response = exchange(endpoint, &ticket, message).await;
    view.detach(wire).await?;
    let bytes = match (action, response?) {
        (Action::Get(path), Clipboard::Value(s)) => {
            let (stage, mut out) = Pending::new(&path)?;
            out.write_all(s.as_bytes()).await?;
            out.sync_all().await?;
            drop(out);
            stage.publish(&path)?;
            s.len()
        }
        (Action::Set(_), Clipboard::Done) => sent,
        _ => unreachable!(),
    };
    crate::output(serde_json::json!({"epoch":epoch,"bytes":bytes}))
}
