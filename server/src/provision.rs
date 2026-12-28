//! Optional bootstrap for a small installation. The signing key is passed to
//! OpenSSL on stdin and never published. Existing PKIs can bypass this command.
use anyhow::{Context, Result, ensure};
use clap::Args;
use rustix::fs::{MemfdFlags, RenameFlags, memfd_create, renameat_with};
use std::{
    fs::{self, File},
    io::Seek,
    net::IpAddr,
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, PermissionsExt},
        io::AsRawFd,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use xb_transport::TlsGate;

#[derive(Args)]
pub struct Options {
    /// New absolute directory under a private (0700) parent owned by this user.
    #[arg(long)]
    output: PathBuf,
    /// Exact DNS name or IP used by the viewer, without brackets or port. Repeat as needed.
    #[arg(long, required = true)]
    host: Vec<String>,
    /// Lifetime of the leaf certificates in days.
    #[arg(long, default_value_t = 90, value_parser = clap::value_parser!(u16).range(1..=365))]
    days: u16,
    /// Issue a separate credential for each device.
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u16).range(1..=16))]
    clients: u16,
}

fn san(host: &str) -> Result<String> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(format!("IP:{ip}"));
    }
    // Only literal names go into the extension file. In particular, do not
    // accept configuration syntax, wildcard names, URLs or malformed IPs.
    ensure!(
        host.len() <= 253
            && host.bytes().any(|b| b.is_ascii_alphabetic())
            && host.split('.').all(|part| (1..=63).contains(&part.len())
                && !part.starts_with('-')
                && !part.ends_with('-')
                && part.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')),
        "expected a literal IP address or ASCII DNS name without port"
    );
    Ok(format!("DNS:{host}"))
}

struct Stage {
    parent: File,
    path: PathBuf,
    published: bool,
}
impl Stage {
    fn new(output: &Path) -> Result<Self> {
        ensure!(output.is_absolute(), "use an absolute output path");
        let parent = output.parent().context("expected a new directory name")?;
        let name = output.file_name().context("missing directory name")?;
        ensure!(
            parent.join(name).as_os_str() == output.as_os_str(),
            "invalid output path"
        );
        let parent = File::from(
            rustix::fs::open(
                parent,
                rustix::fs::OFlags::DIRECTORY
                    | rustix::fs::OFlags::CLOEXEC
                    | rustix::fs::OFlags::NOFOLLOW
                    | rustix::fs::OFlags::RDONLY,
                rustix::fs::Mode::empty(),
            )
            .context("open private parent directory")?,
        );
        let meta = parent.metadata()?;
        ensure!(
            meta.uid() == super::uid() && meta.mode() & 0o077 == 0,
            "parent must be private (0700) and owned by this user"
        );
        // Anchor all operations to the same open directory, including cleanup.
        let base = PathBuf::from(format!("/proc/self/fd/{}", parent.as_raw_fd()));
        ensure!(!base.join(name).try_exists()?, "output already exists");
        let id = getrandom::u64().map_err(|_| anyhow::anyhow!("random source unavailable"))?;
        let path = base.join(format!(".xb-certs-{id:016x}"));
        private(&path)?;
        Ok(Self {
            parent,
            path,
            published: false,
        })
    }

    fn publish(mut self, output: &Path) -> Result<()> {
        renameat_with(
            &self.parent,
            self.path.file_name().unwrap(),
            &self.parent,
            output.file_name().unwrap(),
            RenameFlags::NOREPLACE,
        )
        .context("publish new directory")?;
        self.published = true;
        Ok(())
    }
}
impl Drop for Stage {
    fn drop(&mut self) {
        if !self.published {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn private(path: &Path) -> Result<()> {
    fs::DirBuilder::new().mode(0o700).create(path)?;
    Ok(())
}

fn openssl(
    dir: &Path,
    args: &[&str],
    input: Option<&mut File>,
    output: Option<&File>,
) -> Result<()> {
    let mut cmd = Command::new("/usr/bin/openssl");
    cmd.env_clear().current_dir(dir).args(args);
    if let Some(file) = input {
        file.rewind()?;
        cmd.stdin(file.try_clone()?);
    } else {
        cmd.stdin(Stdio::null());
    }
    if let Some(file) = output {
        cmd.stdout(file.try_clone()?);
    } else {
        cmd.stdout(Stdio::null());
    }
    let result = cmd
        .output()
        .context("requires /usr/bin/openssl (OpenSSL 1.1.1 or 3.x)")?;
    ensure!(
        result.status.success(),
        "OpenSSL {} failed: {}",
        args[0],
        String::from_utf8_lossy(&result.stderr).trim()
    );
    Ok(())
}

// Generate the same PKCS#8 key on EL8 and newer hosts. Keeping key
// generation separate from req avoids version-specific encryption flags.
fn generate_key(dir: &Path, out: &File) -> Result<()> {
    openssl(
        dir,
        &[
            "genpkey",
            "-algorithm",
            "EC",
            "-pkeyopt",
            "ec_paramgen_curve:P-256",
        ],
        None,
        Some(out),
    )
}

fn issue(
    dir: &Path,
    ca: &mut File,
    folder: &str,
    serial: u16,
    days: &str,
    names: Option<&str>,
) -> Result<()> {
    let (role, purpose) = if names.is_some() {
        ("server", "serverAuth")
    } else {
        ("client", "clientAuth")
    };
    let key = format!("{folder}/{role}.key");
    let cert = format!("{folder}/{role}.pem");
    let mut ext = format!(
        "basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\nextendedKeyUsage={purpose}\n"
    );
    if let Some(names) = names {
        ext.push_str(&format!("subjectAltName={names}\n"));
    }
    fs::write(dir.join("extensions"), ext)?;
    {
        use std::os::unix::fs::OpenOptionsExt;
        let file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join(&key))?;
        generate_key(dir, &file)?;
    }
    openssl(
        dir,
        &[
            "req",
            "-new",
            "-key",
            &key,
            "-out",
            "request.csr",
            "-subj",
            &format!("/CN=X-Bridge-{folder}"),
        ],
        None,
        None,
    )?;
    fs::set_permissions(dir.join(&key), fs::Permissions::from_mode(0o600))?;
    openssl(
        dir,
        &[
            "x509",
            "-req",
            "-in",
            "request.csr",
            "-CA",
            "server/ca.pem",
            "-CAkey",
            "/dev/stdin",
            "-set_serial",
            &serial.to_string(),
            "-days",
            days,
            "-extfile",
            "extensions",
            "-out",
            &cert,
        ],
        Some(ca),
        None,
    )?;
    Ok(())
}

pub fn create(args: Options) -> Result<()> {
    ensure!(args.host.len() <= 16, "at most 16 host names");
    let names = args
        .host
        .iter()
        .map(|h| san(h))
        .collect::<Result<Vec<_>>>()?
        .join(",");
    let stage = Stage::new(&args.output)?;
    let dir = &stage.path;
    let server = dir.join("server");
    private(&server)?;
    let mut ca = File::from(memfd_create("xb-ephemeral-ca", MemfdFlags::CLOEXEC)?);
    generate_key(dir, &ca)?;
    // EL8's openssl.cnf already enables v3_ca. Adding the same fields
    // with -addext can encode duplicate extensions rejected by rustls.
    fs::write(
        dir.join("extensions"),
        "[req]\ndistinguished_name=dn\nx509_extensions=ca\n[dn]\n[ca]\n\
         basicConstraints=critical,CA:TRUE,pathlen:0\n\
         keyUsage=critical,keyCertSign,cRLSign\nsubjectKeyIdentifier=hash\n",
    )?;
    openssl(
        dir,
        &[
            "req",
            "-new",
            "-x509",
            "-key",
            "/dev/stdin",
            "-subj",
            "/CN=X-Bridge local CA",
            "-days",
            &(args.days + 1).to_string(),
            "-config",
            "extensions",
            "-sha256",
            "-out",
            "server/ca.pem",
        ],
        Some(&mut ca),
        None,
    )?;
    let days = args.days.to_string();
    issue(dir, &mut ca, "server", 1, &days, Some(&names))?;
    let mut allowed = Vec::new();
    for i in 1..=args.clients {
        let name = if i == 1 {
            "client".to_owned()
        } else {
            format!("client-{i}")
        };
        let client = dir.join(&name);
        private(&client)?;
        issue(dir, &mut ca, &name, i + 1, &days, None)?;
        fs::copy(server.join("ca.pem"), client.join("ca.pem"))?;
        let pin = server.join(format!("{name}.pem"));
        fs::copy(client.join("client.pem"), &pin)?;
        allowed.push((pin, ()));
    }
    drop(ca);
    for file in ["extensions", "request.csr"] {
        fs::remove_file(dir.join(file))?;
    }
    TlsGate::new(
        &server.join("ca.pem"),
        &server.join("server.pem"),
        &server.join("server.key"),
        allowed,
    )?;
    stage.publish(&args.output)?;
    println!(
        "Created server and {} device credential(s) valid for {} days in {}.",
        args.clients,
        args.days,
        args.output.display()
    );
    println!(
        "Transfer each client directory privately to its device. Keep server/ on the server. The signing key was discarded."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn hosts_are_literal_names_only() {
        for host in [
            "",
            "x,y",
            "x\nCA=TRUE",
            "x$ENV",
            "bad..test",
            ".test",
            "x.",
            "bad-",
            "-x",
            "255.999.2.1",
            "[::1]",
            "host:14500",
            "*.foo",
            "本机",
            "a_b",
            "foo/bar",
            "user@host",
        ] {
            assert!(san(host).is_err(), "{host:?}");
        }
        assert!(san(&"a".repeat(64)).is_err());
        assert!(san(&vec!["a".repeat(63); 4].join(".")).is_err());
        assert_eq!(san("lab-2.example").unwrap(), "DNS:lab-2.example");
        assert_eq!(san("127.0.0.1").unwrap(), "IP:127.0.0.1");
        assert_eq!(san("0:0:0:0:0:0:0:1").unwrap(), "IP:::1");
    }
}
