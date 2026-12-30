//! Command line client and headless pixel verifier.
#![forbid(unsafe_code)]
use anyhow::{Context, Result, bail, ensure};
use clap::{Parser, Subcommand};
use serde_json::json;
use std::{
    io::{IsTerminal, Write},
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use xb_client::{
    clipboard,
    connection::{self, Connection, MfaChallenge, MfaPrompter},
    files, info, live, output,
    pairing::Pairing,
};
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
    /// Account for a TLS password login. Read one UTF-8 line, never an argument.
    #[arg(long, requires = "password_stdin")]
    user: Option<String>,
    #[arg(long, requires_all=["user","native"], conflicts_with="cert")]
    password_stdin: bool,
    /// Pair this computer during login. Without this option no key is created.
    #[arg(long, requires = "password_stdin", value_name = "DIR")]
    pair_cert_out: Option<PathBuf>,
    /// Forward this connection to a cluster node.
    #[arg(long)]
    route_node: Option<String>,
    /// Select a desktop owner for administrator assistance.
    #[arg(long)]
    target_user: Option<String>,
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Display the authenticated account and permissions.
    #[command(name = "whoami")]
    WhoAmI,
    /// Register a new TLS device over an authenticated connection.
    PairTls {
        #[arg(long)]
        label: String,
        #[arg(long, value_name = "DIR")]
        out: PathBuf,
    },
    /// List sessions with their nodes and owners.
    ClusterList {
        #[arg(long)]
        all_users: bool,
    },
    /// List available desktop environment profiles and cluster nodes.
    Catalog,
    /// List paired TLS device certificates for the authenticated account.
    Devices,
    /// Revoke a paired TLS device certificate by its SHA-256 fingerprint.
    RevokeDevice {
        fingerprint: String,
    },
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
    /// Send one or more files or directories to Inbox. Never overwrite.
    Send {
        id: Id,
        #[arg(required=true,num_args=1..)]
        source: Vec<PathBuf>,
    },
    /// List Outbox files. Use --directory . for files and folders.
    Files {
        id: Id,
        #[arg(long)]
        directory: Option<String>,
        /// Browse remote Inbox instead. Requires bidirectional file access.
        #[arg(long)]
        inbox: bool,
    },
    /// Rename a remote Outbox item without overwriting an existing name.
    Rename {
        id: Id,
        /// Relative path, e.g. results/plot.svg.
        path: String,
        new_name: String,
        /// Work inside Inbox instead of Outbox.
        #[arg(long)]
        inbox: bool,
    },
    /// Move a remote item into an existing folder in the same exchange area.
    Move {
        id: Id,
        path: String,
        /// Relative destination folder. Use . for the root.
        folder: String,
        /// Work inside Inbox instead of Outbox.
        #[arg(long)]
        inbox: bool,
    },
    /// Permanently remove one remote item. Requires --yes.
    Delete {
        id: Id,
        path: String,
        /// Work inside Inbox instead of Outbox.
        #[arg(long)]
        inbox: bool,
        /// Include contents of a nonempty directory.
        #[arg(long)]
        recursive: bool,
        /// Confirm permanent deletion.
        #[arg(long)]
        yes: bool,
    },
    /// Save one file with --out or copy selected files and folders under --into.
    Receive {
        id: Id,
        #[arg(required=true,num_args=1..)]
        name: Vec<String>,
        #[arg(long, required_unless_present = "into", conflicts_with = "into")]
        out: Option<PathBuf>,
        #[arg(long)]
        into: Option<PathBuf>,
        /// Parent folder relative to Outbox. Use / between components.
        #[arg(long, requires = "into", name = "from")]
        from: Option<String>,
    },
    List,
    Create {
        name: String,
        /// Initial root size, e.g. 2560x1440. Defaults to the service setting.
        #[arg(long,value_parser=xb_protocol::control::parse_size)]
        size: Option<Size>,
        /// Desktop environment profile ID from the server catalog.
        #[arg(long, value_name = "ID")]
        desktop_profile: Option<String>,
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

fn password(input: impl std::io::BufRead) -> Result<String> {
    use std::io::BufRead;
    let max = xb_protocol::control::MAX_PASSWORD;
    let mut line = String::new();
    input.take(max as u64 + 3).read_line(&mut line)?;
    if line.ends_with('\n') {
        line.pop();
        if line.ends_with('\r') {
            line.pop();
        }
    }
    ensure!(
        !line.is_empty() && line.len() <= max && !line.as_bytes().contains(&0),
        "invalid password length or character"
    );
    Ok(line)
}

fn env_otp_fallback(stdin_is_tty: bool, env_value: Option<String>) -> Option<String> {
    if stdin_is_tty {
        None
    } else {
        env_value.map(|v| v.trim_end_matches(['\r', '\n']).to_owned())
    }
}

fn write_challenge_prompt(out: &mut impl Write, challenge: &MfaChallenge) -> Result<()> {
    if !challenge.header.trim().is_empty() {
        writeln!(out, "{}", challenge.header.trim())?;
    }
    if !challenge.info.trim().is_empty() {
        writeln!(out, "{}", challenge.info.trim_end_matches('\n'))?;
    }
    let prompt = if challenge.prompt.trim().is_empty() {
        "Verification code: "
    } else {
        challenge.prompt.as_str()
    };
    write!(out, "{prompt}")?;
    if !prompt.ends_with([' ', '\t']) {
        write!(out, " ")?;
    }
    out.flush()?;
    Ok(())
}

fn read_challenge_line(mut input: impl std::io::BufRead) -> Result<Option<String>> {
    use std::io::{BufRead, Read};
    let max = xb_protocol::control::MAX_CHALLENGE_RESPONSE;
    let mut line = String::new();
    let read = input.by_ref().take(max as u64 + 3).read_line(&mut line)?;
    if read == 0 {
        return Ok(None);
    }
    if line.ends_with('\n') {
        line.pop();
        if line.ends_with('\r') {
            line.pop();
        }
    }
    ensure!(
        line.len() <= max && !line.as_bytes().contains(&0),
        "invalid authentication challenge response"
    );
    Ok(Some(line))
}

#[cfg(unix)]
struct EchoGuard<F: std::os::fd::AsFd> {
    fd: F,
    original: Option<rustix::termios::Termios>,
}

#[cfg(unix)]
impl<F: std::os::fd::AsFd> EchoGuard<F> {
    fn new(fd: F, echo: bool) -> Self {
        let original = if echo {
            None
        } else {
            rustix::termios::tcgetattr(&fd).ok().and_then(|orig| {
                let mut masked = orig.clone();
                masked.local_modes.remove(rustix::termios::LocalModes::ECHO);
                rustix::termios::tcsetattr(&fd, rustix::termios::OptionalActions::Now, &masked)
                    .ok()
                    .map(|()| orig)
            })
        };
        Self { fd, original }
    }
}

#[cfg(unix)]
impl<F: std::os::fd::AsFd> Drop for EchoGuard<F> {
    fn drop(&mut self) {
        if let Some(orig) = &self.original {
            let _ =
                rustix::termios::tcsetattr(&self.fd, rustix::termios::OptionalActions::Now, orig);
        }
    }
}

fn prompt_terminal(challenge: &MfaChallenge) -> Result<Option<String>> {
    let stdin_is_tty = std::io::stdin().is_terminal();
    if let Some(answer) = env_otp_fallback(stdin_is_tty, std::env::var("XB_OTP_RESPONSE").ok()) {
        return Ok(Some(answer));
    }
    #[cfg(unix)]
    {
        if let Ok(mut tty) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
        {
            write_challenge_prompt(&mut tty, challenge)?;
            let guard = EchoGuard::new(tty.try_clone()?, challenge.echo);
            let answer = read_challenge_line(std::io::BufReader::new(&tty))?;
            let muted = guard.original.is_some();
            drop(guard);
            if muted {
                let _ = writeln!(tty);
            }
            return Ok(answer);
        }
        let mut err = std::io::stderr().lock();
        write_challenge_prompt(&mut err, challenge)?;
        let stdin = std::io::stdin();
        let guard = EchoGuard::new(&stdin, challenge.echo);
        let answer = read_challenge_line(stdin.lock())?;
        let muted = guard.original.is_some();
        drop(guard);
        if muted {
            let _ = writeln!(err);
        }
        Ok(answer)
    }
    #[cfg(not(unix))]
    {
        let mut err = std::io::stderr().lock();
        write_challenge_prompt(&mut err, challenge)?;
        read_challenge_line(std::io::stdin().lock())
    }
}

fn terminal_mfa_prompter() -> MfaPrompter {
    Arc::new(prompt_terminal)
}

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
    let args = Options::parse();
    let mut connection = Connection::from(args.endpoint);
    if let Some(user) = args.user {
        connection.password(user, password(std::io::stdin().lock())?)?;
    }
    connection.set_mfa_prompter(terminal_mfa_prompter());
    if args.route_node.is_some() || args.target_user.is_some() {
        connection.route(args.route_node.unwrap_or_default(), args.target_user);
    }
    let pair = args
        .pair_cert_out
        .as_deref()
        .map(|dir| Pairing::new("X-Bridge", dir, false))
        .transpose()?;
    let mut wire = connection.login(pair.as_ref()).await?;
    match args.action {
        Action::WhoAmI => {
            let state = connection::whoami(&mut wire)
                .await?
                .context("identity not supported")?;
            let transport = if connection.endpoint.ssh.is_some() {
                "ssh"
            } else if wire.is_quic() {
                "quic"
            } else {
                "tcp"
            };
            output(
                json!({"transport":transport,"user":state.user,"authenticated":state.authenticated,
                "is_admin":state.is_admin,"paired_fingerprint":state.paired_fingerprint}),
            )?;
        }
        Action::PairTls { label, out } => {
            let device = Pairing::new(&label, &out, false)?;
            let boot = device.pair(&mut wire).await?;
            output(
                json!({"fingerprint":boot.fingerprint,"tls_port":boot.tls_port,
                "client_fingerprint":device.fingerprint()}),
            )?;
        }
        Action::ClusterList { all_users } => {
            let rows = connection::cluster(&mut wire, all_users).await?;
            output(json!(
                rows.iter()
                    .map(|row| {
                        let mut value = info(&row.info);
                        value["owner"] = json!(row.owner);
                        value["node"] = json!(row.node);
                        value["endpoint"] = json!(row.endpoint);
                        value["viewers"] = json!(row.viewers);
                        value
                    })
                    .collect::<Vec<_>>()
            ))?;
        }
        Action::Catalog => {
            let cat = connection::catalog(&mut wire).await?;
            output(json!({
                "profiles": cat
                    .profiles
                    .iter()
                    .map(|p| json!({"id": p.id, "label": p.label}))
                    .collect::<Vec<_>>(),
                "nodes": cat.nodes,
            }))?;
        }
        Action::Devices => {
            let Control::Devices(items) = wire.request(Control::ListDevices).await? else {
                bail!("expected device list")
            };
            output(json!(
                items
                    .iter()
                    .map(|d| json!({"fingerprint": d.fingerprint, "label": d.label}))
                    .collect::<Vec<_>>()
            ))?;
        }
        Action::RevokeDevice { fingerprint } => {
            let Control::DeviceRevoked(revoked) =
                wire.request(Control::RevokeDevice(fingerprint)).await?
            else {
                bail!("expected device revocation confirmation")
            };
            output(json!({"revoked": revoked}))?;
        }
        Action::Observe(observation) => live::observe(&mut wire, &connection, observation).await?,
        Action::ClipboardSet { id, source } => {
            clipboard::command(&connection, &mut wire, id, clipboard::Action::Set(source)).await?
        }
        Action::ClipboardGet { id, out } => {
            clipboard::command(&connection, &mut wire, id, clipboard::Action::Get(out)).await?
        }
        Action::Send { id, mut source } => {
            let request = if source.len() == 1 && std::fs::symlink_metadata(&source[0])?.is_file() {
                files::Request::Send(source.remove(0))
            } else {
                files::Request::SendMany(source)
            };
            files::command(&connection, &mut wire, id, request).await?
        }
        Action::Rename {
            id,
            path,
            new_name,
            inbox,
        } => {
            xb_protocol::exchange::check_name(&new_name)?;
            let request = files::Request::Edit(
                files::Selected::parse(inbox, &path)?,
                files::Change::Rename(new_name),
            );
            files::command(&connection, &mut wire, id, request).await?
        }
        Action::Move {
            id,
            path,
            folder,
            inbox,
        } => {
            let request = files::Request::Edit(
                files::Selected::parse(inbox, &path)?,
                files::Change::Move(files::folder_components(&folder)?),
            );
            files::command(&connection, &mut wire, id, request).await?
        }
        Action::Delete {
            id,
            path,
            inbox,
            recursive,
            yes,
        } => {
            ensure!(yes, "permanent deletion requires --yes");
            let request = files::Request::Edit(
                files::Selected::parse(inbox, &path)?,
                files::Change::Delete { recursive },
            );
            files::command(&connection, &mut wire, id, request).await?
        }
        Action::Files {
            id,
            directory,
            inbox,
        } => {
            let request = if inbox {
                files::Request::Manage(
                    files::Area::Inbox,
                    files::folder_components(directory.as_deref().unwrap_or("."))?,
                    None,
                )
            } else if let Some(folder) = directory {
                files::Request::Browse(files::folder_components(&folder)?)
            } else {
                files::Request::List
            };
            files::command(&connection, &mut wire, id, request).await?
        }
        Action::Receive {
            id,
            mut name,
            out,
            into,
            from,
        } => {
            let request = if let Some(destination) = out {
                ensure!(name.len() == 1, "use --into DIRECTORY for multiple items");
                files::Request::Receive {
                    name: name.remove(0),
                    destination,
                }
            } else {
                let folder = files::folder_components(from.as_deref().unwrap_or("."))?;
                files::Request::Fetch(files::Selection {
                    folder,
                    names: name,
                    destination: into.context("missing destination directory")?,
                })
            };
            files::command(&connection, &mut wire, id, request).await?
        }
        Action::List => {
            let Control::Sessions(items) = wire.request(Control::List).await? else {
                bail!("expected session list")
            };
            output(json!(items.iter().map(info).collect::<Vec<_>>()))?;
        }
        Action::Create {
            name,
            size,
            desktop_profile,
        } => {
            let s = connection::create_desktop(&mut wire, name, size, desktop_profile).await?;
            output(info(&s))?;
        }
        Action::Resize { id, sizes } => {
            let details = connection::desktop_info(&mut wire, id).await?;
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
            let current = view.session.size;
            view.detach(&mut wire).await?;
            if let Some(request) = sizes.get(applied) {
                let hint = details
                    .map(|d| format!("maximum {}x{}", d.capacity.w, d.capacity.h))
                    .unwrap_or_else(|| "check the server canvas limits".into());
                bail!(
                    "desktop size unavailable. Requested {}x{}, current {}x{}, {hint}. For a larger canvas create a session at the target size",
                    request.w,
                    request.h,
                    current.w,
                    current.h
                );
            }
            output(summary)?;
        }
        Action::Info { id } => {
            let Control::Details(s) = wire.request(Control::Get(id)).await? else {
                bail!("expected details")
            };
            ensure!(s.id == id);
            let mut row = info(&s);
            if s.live
                && let Some(d) = connection::desktop_info(&mut wire, id).await?
            {
                row["node"] = json!(d.node);
                row["display"] = json!(format!(":{}", d.display));
                row["max_width"] = json!(d.capacity.w);
                row["max_height"] = json!(d.capacity.h);
                row["inbox"] = json!(format!("{}/Inbox", d.exchange));
                row["outbox"] = json!(format!("{}/Outbox", d.exchange));
                row["xauthority"] = json!(d.authority);
            }
            output(row)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_transport_is_explicit_and_shares_tls_login_options() {
        for (option, address, quic) in [
            ("--tls", "lab:14500", false),
            ("--tls", "tcp://lab:14500", false),
            ("--auto", "lab:14500", false),
            ("--tls", "auto://lab:14500", false),
            ("--tls", "quic://lab:14500", true),
            ("--quic", "lab:14500", true),
        ] {
            let parsed = Options::try_parse_from([
                "xb-client",
                option,
                address,
                "--tofu",
                "--password-stdin",
                "--user",
                "user",
                "whoami",
            ])
            .unwrap();
            assert_eq!(parsed.endpoint.native_address(), Some("lab:14500"));
            assert_eq!(parsed.endpoint.uses_quic(), quic);
            assert_eq!(
                parsed.endpoint.uses_auto(),
                option == "--auto" || address.starts_with("auto://")
            );
        }
        assert!(Options::try_parse_from(["xb-client", "--ssh", "lab", "list"]).is_ok());
        for other in ["--ssh", "--tls", "--auto"] {
            assert!(
                Options::try_parse_from(["xb-client", other, "lab", "--quic", "lab", "list"])
                    .is_err()
            );
        }
        assert!(Options::try_parse_from(["xb-client", "list"]).is_err());
    }

    #[test]
    fn one_line_preserves_spaces_rejects_truncation_and_never_reads_a_second_line() {
        assert_eq!(password(&b"  test  \r\nignored"[..]).unwrap(), "  test  ");
        assert_eq!(password(&b"ok"[..]).unwrap(), "ok");
        for line in [&b"\n"[..], &b"a\0b"[..], &[b'a'; 257][..]] {
            assert!(password(line).is_err());
        }
    }

    #[test]
    fn env_otp_fallback_only_applies_when_stdin_is_not_tty_and_eof_cancels() {
        assert_eq!(env_otp_fallback(true, Some("123456".into())), None);
        assert_eq!(
            env_otp_fallback(false, Some("123456\r\n".into())),
            Some("123456".into())
        );
        assert_eq!(env_otp_fallback(false, None), None);
        assert_eq!(read_challenge_line(&b""[..]).unwrap(), None);
        assert_eq!(
            read_challenge_line(&b"\n"[..]).unwrap(),
            Some(String::new())
        );
        assert_eq!(
            read_challenge_line(&b"654321\r\nignored"[..]).unwrap(),
            Some("654321".into())
        );
        assert!(read_challenge_line(&b"a\0b\n"[..]).is_err());
    }

    #[test]
    fn credentials_must_come_from_stdin_and_pairing_is_opt_in() {
        let parse = |rest: &[&str]| {
            Options::try_parse_from(
                ["xb-client", "--tls", "localhost:14500"]
                    .into_iter()
                    .chain(rest.iter().copied()),
            )
        };
        let args = parse(&["--user", "me", "--password-stdin", "whoami"]).unwrap();
        assert!(args.pair_cert_out.is_none());
        assert!(parse(&["--user", "me", "whoami"]).is_err());
        assert!(parse(&["--password-stdin", "whoami"]).is_err());
        assert!(parse(&["--pair-cert-out", "test", "whoami"]).is_err());
        assert!(parse(&["--user", "me", "--password", "example", "whoami"]).is_err());
        assert!(
            parse(&[
                "--route-node",
                "n2",
                "--target-user",
                "joe",
                "observe",
                "0123456789abcdef0123456789abcdef",
                "--shadow",
                "view"
            ])
            .is_ok()
        );
        assert!(matches!(
            parse(&["catalog"]).unwrap().action,
            Action::Catalog
        ));
        let created = parse(&[
            "create",
            "eda-work",
            "--size",
            "1920x1080",
            "--desktop-profile",
            "light-eda",
        ])
        .unwrap();
        assert!(matches!(
            created.action,
            Action::Create {
                ref name,
                size: Some(Size { w: 1920, h: 1080 }),
                desktop_profile: Some(ref prof),
            } if name == "eda-work" && prof == "light-eda"
        ));
        assert!(matches!(
            parse(&["devices"]).unwrap().action,
            Action::Devices
        ));
        assert!(matches!(
            parse(&["revoke-device", "0123456789abcdef"]).unwrap().action,
            Action::RevokeDevice { ref fingerprint } if fingerprint == "0123456789abcdef"
        ));
        assert!(parse(&["revoke-device"]).is_err());
    }
}
