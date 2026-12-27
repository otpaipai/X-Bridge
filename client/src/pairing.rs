//! Only an explicit pairing request can create a private key. The server
//! receives the public DER certificate and never selects a local file name.
use anyhow::{Context, Result, ensure};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};
use xb_protocol::control::{Control, DevicePair, TlsBootstrap};
use xb_transport::{
    Wire,
    cert::{
        GeneratedIdentity, encode_pem_cert, fingerprint_sha256, generate_client_identity,
        normalize_fingerprint,
    },
};

#[derive(Debug)]
pub struct PairingUnavailable;

impl std::fmt::Display for PairingUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("device pairing unavailable. Retry without pairing or ask the administrator to check the gateway public certificate and authorized directories")
    }
}

pub(crate) fn pairing_error(e: anyhow::Error) -> anyhow::Error {
    if xb_transport::as_denial(&e) == Some(xb_protocol::control::Denial::Unavailable) {
        e.context(PairingUnavailable)
    } else {
        e
    }
}

pub struct Pairing {
    label: String,
    identity: GeneratedIdentity,
    dir: PathBuf,
}

impl Pairing {
    pub fn new(label: &str, dir: &Path, automatic: bool) -> Result<Self> {
        let identity = generate_client_identity(label, 365)?;
        let dir = if automatic {
            dir.join(identity.fingerprint.trim_start_matches("sha256:"))
        } else {
            dir.to_owned()
        };
        for name in ["client.pem", "client.key", "server.pem", "server.sha256"] {
            ensure!(
                !dir.join(name).try_exists()?,
                "pairing file already exists: {name}"
            );
        }
        Ok(Self {
            label: label.into(),
            identity,
            dir,
        })
    }

    pub fn directory(&self) -> &Path {
        &self.dir
    }

    pub fn id(&self) -> &str {
        self.identity.fingerprint.trim_start_matches("sha256:")
    }

    pub fn fingerprint(&self) -> &str {
        &self.identity.fingerprint
    }

    pub(crate) fn request(&self) -> DevicePair {
        DevicePair {
            label: self.label.clone(),
            cert_der: self.identity.cert_der.clone(),
        }
    }

    pub async fn pair(&self, wire: &mut Wire) -> Result<TlsBootstrap> {
        let Control::Paired(mut boot) = wire
            .request(Control::PairDevice(self.request()))
            .await
            .map_err(pairing_error)?
        else {
            anyhow::bail!("expected TLS bootstrap");
        };
        ensure!(boot.tls_port != 0, "TLS listener unavailable");
        boot.fingerprint = normalize_fingerprint(&boot.fingerprint)?;
        self.save(&boot.fingerprint, &boot.server_cert_der)?;
        Ok(boot)
    }

    pub(crate) fn save(&self, fp: &str, server: &[u8]) -> Result<()> {
        ensure!(
            !server.is_empty() && fingerprint_sha256(server) == fp,
            "inconsistent TLS bootstrap"
        );
        let server_pem = encode_pem_cert(server)?;
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
            builder.mode(0o700);
            options.mode(0o600);
        }
        builder
            .create(&self.dir)
            .context("create device directory")?;
        let mut created = Vec::new();
        let mut write = || -> Result<()> {
            // Publish the key last. Never truncate a preexisting file, even
            // if a second launcher paired concurrently.
            for (name, data) in [
                ("server.pem", server_pem.as_str()),
                ("server.sha256", &format!("{fp}\n")),
                ("client.pem", &self.identity.cert_pem),
                ("client.key", &self.identity.key_pem),
            ] {
                let path = self.dir.join(name);
                let mut f = options
                    .open(&path)
                    .with_context(|| format!("create {name}"))?;
                created.push(path);
                f.write_all(data.as_bytes())?;
                f.sync_all()?;
            }
            Ok(())
        };
        if let Err(err) = write() {
            for path in created {
                let _ = fs::remove_file(path);
            }
            return Err(err);
        }
        Ok(())
    }
}
