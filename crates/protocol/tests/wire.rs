use std::io::Read;
use xb_protocol::*;

fn sample() -> Frame {
    let size = Size { w: 32, h: 8 };
    let dst = Handle {
        id: 4,
        generation: 2,
    };
    let rect = size.full();
    Frame {
        stamp: Stamp { epoch: 3, frame: 2 },
        base: 1,
        size,
        ops: vec![
            Op::Create { dst, size },
            Op::Fill {
                dst,
                rect,
                rgb: 0xaeb704,
            },
            Op::Copy {
                src: dst,
                dst: ROOT,
                rects: vec![Blit {
                    sx: 0,
                    sy: 0,
                    to: rect,
                }],
            },
            Op::Drop(dst),
            Op::Patch {
                dst: ROOT,
                rect,
                bgra: vec![255; 1024],
            },
        ],
    }
}

struct Fragmented<'a>(&'a [u8]);
impl Read for Fragmented<'_> {
    fn read(&mut self, dst: &mut [u8]) -> std::io::Result<usize> {
        let n = dst.len().min(3);
        self.0.read(&mut dst[..n])
    }
}

#[test]
fn stream_boundaries_and_truncation() {
    let p = encode_frame(&sample()).unwrap();
    let mut bytes = Vec::new();
    p.write(&mut bytes).unwrap();
    assert_eq!(&bytes[0..8], b"XBR1\x01\x00\x01\x00");
    for end in 0..bytes.len() {
        assert!(Packet::read(&bytes[..end], MAX_BODY).is_err());
    }
    let ack = applied(p.stamp, true);
    ack.write(&mut bytes).unwrap();
    let mut stream = Fragmented(&bytes);
    assert_eq!(Packet::read(&mut stream, MAX_BODY).unwrap(), p);
    assert_eq!(Packet::read(&mut stream, 0).unwrap(), ack);
    assert!(stream.0.is_empty());
    bytes[4] = 0;
    assert!(Packet::read(&bytes[..], MAX_BODY).is_err());
    bytes[4] = 1;
    bytes[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(
        Packet::read(&bytes[..HEADER], MAX_BODY).unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
}

#[test]
fn bad_lengths_tags_counts_and_flags() {
    let frame = sample();
    let p = encode_frame(&frame).unwrap();
    assert_eq!(decode_frame(&p).unwrap(), frame);
    for n in 0..p.body.len() {
        let mut corrupt = p.clone();
        corrupt.body.truncate(n);
        assert!(decode_frame(&corrupt).is_err());
    }
    for n in [16, 20, 20 + 20 + 32 + 20, p.body.len() - 1024 - 4] {
        let mut corrupt = p.clone();
        corrupt.body[n..n + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(decode_frame(&corrupt).is_err());
    }
    let mut bad = p.clone();
    bad.flags = 1;
    assert_eq!(decode_frame(&bad), Err(Error::Unsupported));
    bad = p.clone();
    bad.body.push(0);
    assert_eq!(decode_frame(&bad), Err(Error::Length));
    assert_eq!(parse_applied(&p), Err(Error::Ack));
}

#[test]
fn only_the_outstanding_stamp_can_advance_the_sender() {
    let mut sender = Sender::new(3).unwrap();
    let mut f = sample();
    assert_eq!(sender.submit(&f), Err(Error::Sequence));
    f.stamp.frame = 1;
    f.base = 0;
    sender.submit(&f).unwrap();
    assert_eq!(sender.submit(&f), Err(Error::Sequence));
    for (epoch, frame) in [(2, 1), (4, 1), (3, 2), (3, 0)] {
        assert_eq!(
            sender.acknowledge(Stamp { epoch, frame }, true),
            Err(Error::Ack)
        );
        assert_eq!(sender.base(), 0);
    }
    sender.acknowledge(f.stamp, true).unwrap();
    assert_eq!(sender.acknowledge(f.stamp, true), Err(Error::Ack));
    assert_eq!(sender.base(), 1);
    let f = sample();
    sender.submit(&f).unwrap();
    sender.acknowledge(f.stamp, false).unwrap();
    assert_eq!(sender.base(), 0);
    let mut next = f.clone();
    next.stamp.frame = 3;
    next.base = 2;
    assert_eq!(sender.submit(&next), Err(Error::Sequence));
    next.base = 0;
    sender.submit(&next).unwrap();
}

#[test]
fn session_messages_are_bounded_and_epoch_bound() {
    use xb_protocol::control::{Control::*, Denial, Id, Info};
    let id = Id([0xa5; 16]);
    let s = Info {
        id,
        name: "顶层窗口".into(),
        size: Size { w: 1280, h: 720 },
        epoch: 3,
        busy: true,
        live: true,
    };
    let stamp = Stamp { epoch: 3, frame: 2 };
    assert_eq!(id.to_string().parse(), Ok(id));
    for bad in [
        "",
        "x",
        "000000000000000000000000000000α",
        "0x123456789012345678901234567890",
    ] {
        assert!(bad.parse::<Id>().is_err());
    }
    for msg in [
        Hello(xb_protocol::control::Requirements::local()),
        Welcome(xb_protocol::control::Requirements::local()),
        Incompatible(xb_protocol::control::Requirements::local()),
        List,
        Sessions(vec![s.clone()]),
        Get(id),
        Create(s.name.clone()),
        Details(s.clone()),
        Attach(id),
        Attached(s),
        Detach(stamp),
        Detached(stamp),
        Terminate(id, 3),
        Terminated(id),
        Complete(stamp),
        Denied(Denial::Busy),
    ] {
        let mut p = msg.encode().unwrap();
        assert_eq!(xb_protocol::control::Control::decode(&p), Ok(msg));
        p.body.push(0);
        assert!(xb_protocol::control::Control::decode(&p).is_err());
    }
    for bad in ["", "a\nb", &"a".repeat(65)] {
        assert!(Create(bad.into()).encode().is_err());
    }
    for bad in ["", "client", "0.1.2\u{202e}main", "1.0\n2.0", "1.0@host"] {
        let mut info = xb_protocol::control::Requirements::local();
        info.version = bad.into();
        assert!(Welcome(info).encode().is_err());
    }
    let mut p = List.encode().unwrap();
    p.stamp = stamp;
    assert_eq!(
        xb_protocol::control::Control::decode(&p),
        Err(Error::Sequence)
    );
}

#[test]
fn cluster_auth_and_shadow_messages_roundtrip_and_enforce_bounds() {
    use xb_protocol::control::{
        AuthState, ClusterInfo, Control::*, Denial, DevicePair, Id, Info, LoginRequest,
        ShadowAccess, TlsBootstrap,
    };
    use xb_protocol::live::{AssistEntry, AssistNotice};

    let id = Id([0x5c; 16]);
    let info = Info {
        id,
        name: "Virtuoso-IC23".into(),
        size: Size { w: 2560, h: 1440 },
        epoch: 4,
        busy: true,
        live: true,
    };
    let stamp = Stamp { epoch: 4, frame: 9 };
    let pair = DevicePair {
        label: "Office-PC".into(),
        cert_der: vec![0x30; 128],
    };
    for msg in [
        WhoAmI,
        Identity(AuthState {
            authenticated: false,
            user: String::new(),
            is_admin: false,
            paired_fingerprint: None,
        }),
        Identity(AuthState {
            authenticated: true,
            user: "admin_wang".into(),
            is_admin: true,
            paired_fingerprint: Some("sha256:0123456789abcdef".into()),
        }),
        Authenticate(LoginRequest {
            user: "alice".into(),
            password: "ephemeral-secret".into(),
            pair: None,
        }),
        Authenticate(LoginRequest {
            user: "alice".into(),
            password: "paired-secret".into(),
            pair: Some(pair.clone()),
        }),
        PairDevice(pair),
        Paired(TlsBootstrap {
            fingerprint: "sha256:fedcba9876543210".into(),
            server_cert_der: vec![0x30; 96],
            tls_port: 14500,
        }),
        ListCluster { all_users: false },
        ListCluster { all_users: true },
        ClusterSessions(vec![ClusterInfo {
            info,
            owner: "alice".into(),
            node: "cad02".into(),
            endpoint: "cad02.hpc.local:14500".into(),
            viewers: 2,
        }]),
        RouteNode {
            node: "cad02:14500".into(),
            target_user: Some("alice".into()),
        },
        RouteNode {
            node: String::new(),
            target_user: Some("alice".into()),
        },
        Routed,
        AttachShadow {
            id,
            access: ShadowAccess::ViewOnly,
            assistant: "admin_wang".into(),
        },
        SetShadowAccess(stamp, ShadowAccess::SharedInput),
        ShadowAccessChanged(stamp, ShadowAccess::ViewOnly),
        Denied(Denial::Unauthorized),
        Denied(Denial::Forbidden),
        Denied(Denial::RateLimited),
    ] {
        let mut p = msg.encode().unwrap();
        assert_eq!(xb_protocol::control::Control::decode(&p), Ok(msg));
        p.body.push(0);
        assert!(xb_protocol::control::Control::decode(&p).is_err());
    }

    // Password must never leak into Debug formatting
    let req = LoginRequest {
        user: "alice".into(),
        password: "TOP_SECRET_PASSWORD".into(),
        pair: None,
    };
    assert!(!format!("{req:?}").contains("TOP_SECRET_PASSWORD"));

    // Live AssistNotice roundtrip
    let notice = AssistNotice {
        viewers: vec![AssistEntry {
            name: "admin_wang".into(),
            access: ShadowAccess::ViewOnly,
            is_admin: true,
        }],
    };
    let pkt = notice.packet(stamp).unwrap();
    assert_eq!(AssistNotice::parse(&pkt, stamp).unwrap(), notice);
    assert!(AssistNotice::parse(&pkt, Stamp { epoch: 4, frame: 8 }).is_err());
}
#[test]
fn raster_tags_have_strict_length_and_plane_bounds() {
    let mut f = sample();
    f.ops = vec![Op::Line {
        dst: ROOT,
        segment: Segment {
            x: 3,
            y: 0,
            dx: -3,
            dy: 3,
            error: -4,
            count: 4,
        },
        logic: Logic {
            and: 0xff00ff,
            xor: 0x556677,
        },
    }];
    let encoded = encode_frame(&f).unwrap();
    assert_eq!(encoded.body.len(), 20 + 44);
    assert_eq!(decode_frame(&encoded).unwrap(), f);
    for i in [52, 56, 60] {
        let mut p = encoded.clone();
        p.body[i + 3] = 0xff;
        assert!(decode_frame(&p).is_err());
    }
    for n in 0..encoded.body.len() {
        let mut p = encoded.clone();
        p.body.truncate(n);
        assert!(decode_frame(&p).is_err(), "{n}");
    }
}

#[test]
fn mask_fields_are_bounded_and_bit_order_is_preserved() {
    let mut f = sample();
    f.ops = vec![
        Op::DefineMask(Bitmap {
            width: 32,
            rows: vec![0x80000001],
        }),
        Op::Mask {
            dst: ROOT,
            rect: f.size.full(),
            index: 0,
            fg: 3,
            bg: None,
        },
    ];
    let packet = encode_frame(&f).unwrap();
    assert_eq!(decode_frame(&packet).unwrap(), f);
    for (word, value) in [
        (6, 2),
        (7, 2),
        (8, 0),
        (8, 31),
        (8, 33),
        (9, 0),
        (9, 65),
        (18, 2 * MAX_MASKS as u32),
        (18, u32::MAX),
        (19, 0x1000000),
        (20, 0x1000000),
    ] {
        let mut bad = packet.clone();
        bad.body[word * 4..word * 4 + 4].copy_from_slice(&u32::to_le_bytes(value));
        assert!(decode_frame(&bad).is_err(), "{word}={value}");
    }
    for n in 0..packet.body.len() {
        let mut bad = packet.clone();
        bad.body.truncate(n);
        assert!(decode_frame(&bad).is_err());
    }
}
