//! Exercise the client's optional enrollment and reconnect path with a
//! disposable TLS endpoint. No accounts, external servers or PAM required.
use anyhow::{Result, bail};
use std::{fs, path::PathBuf, time::Duration};
use tokio::net::TcpListener;
use xb_client::{
    connection::{Connection, catalog, cluster, create_desktop, host_port, whoami},
    pairing::Pairing,
    profiles::{History, Profile},
    site::{self, Login},
};
use xb_protocol::control::{
    AuthState, Control, Denial, DesktopProfile, LaunchCatalog, TlsBootstrap,
};
use xb_transport::{
    ClientEndpoint, DynamicTlsGate, UntrustedServerCert, Wire,
    cert::{fingerprint_sha256, generate_server_identity, parse_pem_cert},
};

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn temporary_login_explicit_pair_and_reconnect() -> Result<()> {
    let tls = generate_server_identity(&["localhost".into()], 1)?;
    let dir = std::env::temp_dir().join(format!("xb-test-{}", &tls.fingerprint[7..]));
    let mut builder = fs::DirBuilder::new();
    builder.recursive(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir)?;
    let _cleanup = Scratch(dir.clone());
    let cert = dir.join("cert");
    let key = dir.join("key");
    fs::write(&cert, tls.cert_pem)?;
    fs::write(&key, tls.key_pem)?;
    let device = Pairing::new("test", &dir.join("devices"), true)?;
    let expected = device.fingerprint().to_owned();
    let gate = DynamicTlsGate::new(None, &cert, &key, true, move |der| {
        (fingerprint_sha256(der) == expected).then_some(())
    })?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?.to_string();
    let server = async {
        for _ in 0..2 {
            assert!(gate.accept(listener.accept().await?.0).await.is_err());
        }
        for pair in [false, true] {
            let (stream, peer) = gate.accept(listener.accept().await?.0).await?;
            assert!(peer.is_none());
            let mut wire = Wire::new(stream);
            wire.accept_hello().await?;
            let Control::Authenticate(login) = wire.recv().await? else {
                bail!("expected login")
            };
            assert_eq!(login.user, "demo");
            assert!(login.password == " demo ");
            assert_eq!(login.pair.is_some(), pair);
            let paired_fingerprint = login.pair.map(|p| fingerprint_sha256(&p.cert_der));
            wire.control(Control::Identity(AuthState {
                authenticated: true,
                user: login.user,
                is_admin: false,
                paired_fingerprint,
            }))
            .await?;
            if !pair {
                assert_eq!(
                    wire.recv().await?,
                    Control::RouteNode {
                        node: "node2".into(),
                        target_user: Some("guest".into())
                    }
                );
                wire.control(Control::Routed).await?;
                assert_eq!(wire.recv().await?, Control::List);
                wire.control(Control::Sessions(vec![])).await?;
            }
            wire.finish().await?;
        }
        let (stream, peer) = gate.accept(listener.accept().await?.0).await?;
        assert_eq!(peer.unwrap().1, device.fingerprint());
        let mut wire = Wire::new(stream);
        wire.accept_hello().await?;
        assert_eq!(wire.recv().await?, Control::WhoAmI);
        wire.control(Control::Identity(AuthState {
            authenticated: true,
            user: "demo".into(),
            is_admin: false,
            paired_fingerprint: Some(device.fingerprint().into()),
        }))
        .await?;
        wire.finish().await
    };
    let client = async {
        let mut link = Connection::from(ClientEndpoint {
            tls: Some(address),
            ..Default::default()
        });
        link.password("demo".into(), " demo ".into())?;
        for pin in [None, Some(format!("sha256:{}", "0".repeat(64)))] {
            link.endpoint.server_fingerprint.clone_from(&pin);
            let error = link.login(None).await.err().expect("unverified server");
            let presented = error
                .downcast_ref::<UntrustedServerCert>()
                .expect("expected TOFU error");
            assert_eq!(presented.fingerprint, tls.fingerprint);
            assert_eq!(presented.mismatch_expected, pin);
        }
        link.endpoint.server_fingerprint = Some(tls.fingerprint.clone());
        let mut temp = link.clone();
        temp.route("node2".into(), Some("guest".into()));
        let mut wire = temp.login(None).await?;
        assert_eq!(
            wire.request(Control::List).await?,
            Control::Sessions(vec![])
        );
        wire.finish().await?;
        assert!(!dir.join("devices").exists());
        assert!(temp.endpoint.key.is_none());
        link.login(Some(&device)).await?.finish().await?;
        let paired = device.directory();
        assert_eq!(
            fingerprint_sha256(&parse_pem_cert(&fs::read(paired.join("client.pem"))?)?),
            device.fingerprint()
        );
        assert_eq!(
            fs::read_to_string(paired.join("server.sha256"))?.trim(),
            tls.fingerprint
        );
        assert_eq!(
            parse_pem_cert(&fs::read(paired.join("server.pem"))?)?,
            tls.cert_der
        );
        assert!(Pairing::new("second", paired, false).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(paired.join("client.key"))?
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        let mut wire = link.login(None).await?;
        assert!(whoami(&mut wire).await?.unwrap().authenticated);
        wire.finish().await
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::try_join!(server, client)
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn pair_device_and_legacy_listing() -> Result<()> {
    let (a, b) = tokio::io::duplex(4096);
    let mut client = Wire::new(a);
    let mut server = Wire::new(b);
    let tls = generate_server_identity(&["localhost".into()], 1)?;
    let dir = std::env::temp_dir().join(format!("xb-pair-{}", &tls.fingerprint[7..]));
    let device = Pairing::new("laptop", &dir, false)?;
    let _cleanup = Scratch(dir.clone());
    let server = async {
        for valid in [false, true] {
            let Control::PairDevice(pair) = server.recv().await? else {
                bail!("missing pair request")
            };
            assert_eq!(pair.label, "laptop");
            assert_eq!(fingerprint_sha256(&pair.cert_der), device.fingerprint());
            server
                .control(Control::Paired(TlsBootstrap {
                    server_cert_der: tls.cert_der.clone(),
                    tls_port: 14501,
                    fingerprint: if valid {
                        tls.fingerprint.clone()
                    } else {
                        device.fingerprint().into()
                    },
                }))
                .await?;
        }
        assert_eq!(server.recv().await?, Control::WhoAmI);
        server.control(Control::Denied(Denial::Protocol)).await?;
        assert_eq!(
            server.recv().await?,
            Control::ListCluster { all_users: false }
        );
        server.control(Control::Denied(Denial::Protocol)).await?;
        assert_eq!(server.recv().await?, Control::List);
        server.control(Control::Sessions(vec![])).await?;
        assert_eq!(
            server.recv().await?,
            Control::ListCluster { all_users: true }
        );
        server.control(Control::Denied(Denial::Forbidden)).await
    };
    let client = async {
        assert!(device.pair(&mut client).await.is_err());
        assert!(!dir.exists());
        let boot = device.pair(&mut client).await?;
        let mut ssh = Profile::blank(true, "");
        ssh.host = "admin@[::1]:2222".into();
        ssh.user = "admin".into();
        let profile = site::paired_profile(&ssh, boot.tls_port, boot.fingerprint, device.id(), "")?;
        assert_eq!(profile.host, "[::1]:14501");
        assert_eq!(profile.server_fp.as_deref(), Some(tls.fingerprint.as_str()));
        assert!(dir.join("client.key").is_file());
        assert!(whoami(&mut client).await?.is_none());
        assert!(cluster(&mut client, false).await?.is_empty());
        assert!(cluster(&mut client, true).await.is_err());
        Ok(())
    };
    tokio::try_join!(server, client)?;
    Ok(())
}

#[test]
fn history_only_contains_public_device_metadata() -> Result<()> {
    let pin = format!("sha256:{}", "1".repeat(64));
    let data = serde_json::json!({"recent":[
        {"ssh":false,"host":"site","user":"me","device_id":"a".repeat(64),"server_fp":pin,"password":"not-for-storage"},
        {"ssh":true,"host":"site","user":"me","ssh_host_fp":"SHA256:example","remember_device":false},
        {"ssh":false,"host":"bad","device_id":"../invalid"},
        {"ssh":false,"host":"bad","server_fp":"invalid"}
    ]});
    let h = History::decode(&serde_json::to_vec(&data)?, "");
    assert_eq!(h.entries().len(), 2);
    assert!(h.entries()[0].remember_device);
    assert_eq!(
        site::login_kind(&h.entries()[0], None, false),
        Login::Password
    );
    assert!(!h.entries()[1].remember_device);
    let bytes = h.encode()?;
    assert!(!String::from_utf8_lossy(&bytes).contains("not-for-storage"));
    assert_eq!(History::decode(&bytes, "").entries(), h.entries());
    assert_eq!(host_port("[::1]:22", 14500)?, ("::1", 22));
    assert_eq!(host_port("localhost", 22)?, ("localhost", 22));
    for invalid in ["host:0", "[::1", "a@host", "bad host", "localhost:70000"] {
        assert!(host_port(invalid, 22).is_err());
    }
    Ok(())
}

#[tokio::test]
async fn trusted_direct_then_gateway_fallback_preserves_shadow_owner() -> Result<()> {
    use xb_protocol::{
        Size,
        control::{ClusterInfo, Id, Info},
    };
    let tls = generate_server_identity(&["localhost".into()], 1)?;
    let dir = std::env::temp_dir().join(format!("xb-hop-{}", &tls.fingerprint[7..]));
    let mut builder = fs::DirBuilder::new();
    builder.recursive(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&dir)?;
    let _cleanup = Scratch(dir.clone());
    let cert = dir.join("cert");
    let key = dir.join("key");
    fs::write(&cert, tls.cert_pem)?;
    fs::write(&key, tls.key_pem)?;
    let gate = DynamicTlsGate::new(None, &cert, &key, true, |_| None::<()>)?;
    let gateway = TcpListener::bind("127.0.0.1:0").await?;
    let remote = TcpListener::bind("127.0.0.1:0").await?;
    let local = gateway.local_addr()?.to_string();
    let remote_address = remote.local_addr()?.to_string();
    let server = async {
        for (listener, node, direct) in [
            (&remote, "", true),
            (&gateway, "compute", false),
            (&gateway, "", false),
        ] {
            let (stream, _) = gate.accept(listener.accept().await?.0).await?;
            let mut wire = Wire::new(stream);
            wire.accept_hello().await?;
            assert_eq!(
                wire.recv().await?,
                Control::RouteNode {
                    node: node.into(),
                    target_user: Some("operator".into())
                }
            );
            wire.control(Control::Routed).await?;
            if direct {
                assert_eq!(wire.recv().await?, Control::WhoAmI);
                wire.control(Control::Identity(AuthState {
                    authenticated: true,
                    user: "admin".into(),
                    is_admin: true,
                    paired_fingerprint: None,
                }))
                .await?;
            }
            assert_eq!(wire.recv().await?, Control::List);
            wire.control(Control::Sessions(Vec::new())).await?;
            wire.finish().await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    let client = async {
        let link = Connection::from(ClientEndpoint {
            tls: Some(local.clone()),
            server_fingerprint: Some(tls.fingerprint),
            ..Default::default()
        });
        let mut item = ClusterInfo {
            info: Info {
                id: Id([1; 16]),
                name: "work".into(),
                size: Size { w: 640, h: 480 },
                epoch: 1,
                busy: true,
                live: true,
            },
            node: "compute".into(),
            owner: "operator".into(),
            endpoint: remote_address.clone(),
            viewers: 1,
        };
        let unused = TcpListener::bind("127.0.0.1:0")
            .await?
            .local_addr()?
            .to_string();
        for (dest, expected) in [
            (&remote_address, &remote_address),
            (&unused, &local),
            (&local, &local),
        ] {
            item.endpoint.clone_from(dest);
            let (chosen, mut wire) = link.for_session(&item, "admin", None).await?;
            assert_eq!(chosen.endpoint.tls.as_ref(), Some(expected));
            assert_eq!(
                wire.request(Control::List).await?,
                Control::Sessions(vec![])
            );
            wire.finish().await?;
        }
        Ok(())
    };
    tokio::time::timeout(Duration::from_secs(6), async {
        tokio::try_join!(server, client)
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn catalog_and_create_desktop_preserve_legacy_auto_and_profile_routing() -> Result<()> {
    use xb_protocol::{
        Size,
        control::{Id, Info},
    };
    let (a, b) = tokio::io::duplex(4096);
    let mut client = Wire::new(a);
    let mut server = Wire::new(b);
    let sample = Info {
        id: Id([0x22; 16]),
        name: "eda".into(),
        size: Size { w: 1920, h: 1080 },
        epoch: 1,
        busy: false,
        live: true,
    };
    let expected_catalog = LaunchCatalog {
        profiles: vec![
            DesktopProfile {
                id: "auto".into(),
                label: "Default Desktop (Auto)".into(),
            },
            DesktopProfile {
                id: "light-eda".into(),
                label: "Light EDA (xfwm4 + terminal)".into(),
            },
        ],
        nodes: vec!["node-a".into(), "node-b".into()],
    };
    let server_cat = expected_catalog.clone();
    let server_info = sample.clone();
    let server_task = async move {
        assert_eq!(server.recv().await?, Control::ListCatalog);
        server.control(Control::Catalog(server_cat)).await?;

        assert_eq!(server.recv().await?, Control::Create("plain".into()));
        server
            .control(Control::Details(server_info.clone()))
            .await?;

        assert_eq!(
            server.recv().await?,
            Control::CreateSized("sized-auto".into(), Size { w: 1920, h: 1080 })
        );
        server
            .control(Control::Details(server_info.clone()))
            .await?;

        assert_eq!(
            server.recv().await?,
            Control::CreateDesktop {
                name: "eda".into(),
                size: Some(Size { w: 2560, h: 1440 }),
                profile: Some("light-eda".into()),
            }
        );
        server.control(Control::Details(server_info)).await
    };
    let client_task = async {
        assert_eq!(catalog(&mut client).await?, expected_catalog);
        assert_eq!(
            create_desktop(&mut client, "plain".into(), None, None).await?,
            sample
        );
        assert_eq!(
            create_desktop(
                &mut client,
                "sized-auto".into(),
                Some(Size { w: 1920, h: 1080 }),
                Some("auto".into()),
            )
            .await?,
            sample
        );
        assert_eq!(
            create_desktop(
                &mut client,
                "eda".into(),
                Some(Size { w: 2560, h: 1440 }),
                Some("light-eda".into()),
            )
            .await?,
            sample
        );
        Ok(())
    };
    tokio::try_join!(server_task, client_task)?;
    Ok(())
}
