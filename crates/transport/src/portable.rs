//! Embedded SSH for portable clients. A small trusted JSON file maps local
//! aliases to explicit server public keys. No first-use prompt, shell or agent.
use crate::{ByteStream, Wire};
use anyhow::{Context, Result, bail, ensure};
use russh::{
    ChannelMsg, client,
    keys::{self, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate},
};
use serde::Deserialize;
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::net::TcpStream;

pub(super) type Connection = client::Handle<Verifier>;
pub(super) struct Verifier(PublicKey);

impl client::Handler for Verifier {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        presented: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        Ok(
            matches!(presented, PublicKeyOrCertificate::PublicKey { key, .. }
            if key.key_data() == self.0.key_data()),
        )
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Site {
    alias: String,
    host: String,
    port: u16,
    user: String,
    identity: PathBuf,
    host_key: PathBuf,
}

fn sites(path: &Path) -> Result<Vec<Site>> {
    let dir = path.parent().context("missing SSH profile directory")?;
    let meta = fs::metadata(path)?;
    ensure!(
        meta.is_file() && meta.len() <= 256 * 1024,
        "expected a small SSH profile"
    );
    let mut sites: Vec<Site> = serde_json::from_slice(&fs::read(path)?)?;
    ensure!((1..=256).contains(&sites.len()), "invalid SSH profile size");
    let mut aliases = BTreeSet::new();
    for site in &mut sites {
        ensure!(aliases.insert(&site.alias), "duplicate SSH alias");
        for name in [&site.alias, &site.host, &site.user] {
            ensure!(
                (1..=255).contains(&name.len())
                    && !name.chars().any(|c| c.is_control() || c.is_whitespace()),
                "invalid SSH host, alias or account"
            );
        }
        ensure!(site.port > 0, "invalid SSH port");
        site.identity = dir.join(&site.identity);
        site.host_key = dir.join(&site.host_key);
    }
    Ok(sites)
}

async fn connect(site: &Site, stream: impl ByteStream + 'static) -> Result<Connection> {
    let key = keys::load_public_key(&site.host_key).context("read pinned SSH host public key")?;
    let mut cfg = client::Config::default();
    cfg.max_channels = 4;
    cfg.inactivity_timeout = Some(Duration::from_secs(60));
    let mut handle = client::connect_stream(Arc::new(cfg), stream, Verifier(key))
        .await
        .context("SSH handshake or host key verification failed")?;
    // Do not use a user credential before verifying this specific hop.
    let identity =
        keys::load_secret_key(&site.identity, None).context("read OpenSSH Ed25519 identity")?;
    ensure!(
        matches!(identity.algorithm(), keys::Algorithm::Ed25519),
        "portable SSH requires an Ed25519 identity"
    );
    let auth = handle
        .authenticate_publickey(
            site.user.clone(),
            PrivateKeyWithHashAlg::new(Arc::new(identity), None),
        )
        .await?;
    ensure!(auth.success(), "SSH public key authentication rejected");
    Ok(handle)
}

async fn tcp(site: &Site) -> Result<TcpStream> {
    let stream = TcpStream::connect((site.host.as_str(), site.port)).await?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

pub(super) async fn open(path: &Path, alias: &str, via: Option<&str>) -> Result<Wire> {
    let sites = sites(path).context("load portable SSH profile")?;
    let find = |name: &str| {
        sites
            .iter()
            .find(|s| s.alias == name)
            .context("unknown SSH alias")
    };
    let target = find(alias)?;
    let mut hops = Vec::new();
    let stream: Box<dyn ByteStream> = if let Some(name) = via {
        ensure!(name != alias, "SSH target cannot be its own jump");
        let jump = find(name)?;
        let socket = tcp(jump).await.context("SSH jump connection failed")?;
        let first = connect(jump, socket).await.context("SSH jump")?;
        let channel = first
            .channel_open_direct_tcpip(&target.host, u32::from(target.port), "127.0.0.1", 0)
            .await
            .context("jump could not reach SSH target")?;
        hops.push(first);
        Box::new(channel.into_stream())
    } else {
        Box::new(tcp(target).await.context("SSH target connection failed")?)
    };
    let last = connect(target, stream).await.context("SSH target")?;
    let mut session = last.channel_open_session().await?;
    session.request_subsystem(true, "xbridge").await?;
    // OpenSSH can grant channel credit before acknowledging the subsystem.
    // Neither a window update nor application bytes imply acceptance.
    loop {
        match session.wait().await {
            Some(ChannelMsg::Success) => break,
            Some(ChannelMsg::WindowAdjusted { .. }) => continue,
            _ => bail!("SSH target rejected xbridge subsystem"),
        }
    }
    hops.push(last);
    let mut wire = Wire::new(session.into_stream());
    wire.hops = hops;
    Ok(wire)
}
