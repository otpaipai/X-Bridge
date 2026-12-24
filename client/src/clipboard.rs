//! Explicit text exchange on a separately authenticated connection.
use crate::{files::Pending, live::View};
use anyhow::{Result, bail, ensure};
use std::path::PathBuf;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use xb_protocol::{
    control::{Channel, Id, Ticket},
    exchange::{Clipboard, TEXT_LIMIT, text},
};
use xb_transport::{ClientEndpoint, Wire, transfer};

pub async fn exchange(
    endpoint: &ClientEndpoint,
    ticket: &Ticket,
    request: Clipboard,
) -> Result<Clipboard> {
    let reading = matches!(request, Clipboard::Read);
    ensure!(
        reading || matches!(request, Clipboard::Write(_)),
        "clipboard direction"
    );
    let msg = request.encode(ticket.epoch)?;
    let mut channel = transfer::bind(endpoint, ticket, Channel::Clipboard).await?;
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

pub enum Action {
    Set(PathBuf),
    Get(PathBuf),
}

pub async fn command(
    endpoint: &ClientEndpoint,
    wire: &mut Wire,
    id: Id,
    action: Action,
) -> Result<()> {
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
