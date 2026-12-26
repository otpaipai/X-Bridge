use xb_protocol::{control::*, exchange::*, *};

#[test]
fn grant_requires_correct_stamp_and_is_redacted() {
    let id = Id([8; 16]);
    let ticket = Ticket {
        id,
        epoch: 15,
        key: [169; 32],
    };
    let messages = [
        Control::Authorize(Stamp {
            epoch: 15,
            frame: 12,
        }),
        Control::Granted(ticket.clone()),
        Control::Bind(ticket.clone(), Channel::Clipboard),
        Control::Bound(15, Channel::Files),
    ];
    for m in &messages {
        let mut p = m.encode().unwrap();
        assert_eq!(Control::decode(&p).unwrap(), *m);
        assert!(!format!("{m:?}").contains("169, 169"));
        for n in 0..p.body.len() {
            let mut bad = p.clone();
            bad.body.truncate(n);
            assert!(Control::decode(&bad).is_err());
        }
        if p.tag != 35 {
            p.stamp.frame = 1;
            assert!(Control::decode(&p).is_err());
        }
        p.stamp = PREAUTH;
        assert!(Control::decode(&p).is_err());
    }
}

#[test]
fn portable_components_only() {
    for bad in [
        "",
        "..",
        ".x",
        " dot",
        "a/b",
        "../hi",
        "a:b",
        r"..\secret",
        "foo\nbar",
        "a\u{202e}jpeg.exe",
        "nUL",
        "con.txt",
        "cOm1.x",
        "AuX",
        "Lpt²",
        "LPT9 .foo",
        "root.",
        "a ",
        "*",
        "x?",
        "C:\\windows",
        &"猫".repeat(81),
    ] {
        assert!(check_name(bad).is_err(), "{bad:?}");
    }
    for good in ["x", "COMPUTER", "辅助文件 ①.txt", "a.tar.gz", "A0-λ.bin"] {
        check_name(good).unwrap();
    }
}

#[test]
fn file_channel_limits_and_positions() {
    use FileMessage::*;
    for m in [
        List,
        Names(vec!["test".into(), "图1".into()]),
        Upload("图1".into(), FILE_LIMIT),
        Download("x".into(), 0),
        Download("图1".into(), 6),
        Download("x".into(), u16::MAX),
        Ready(1),
        Data(0, vec![53; CHUNK]),
        End(0),
        Stored(0),
        Cancel,
        Rejected,
    ] {
        let p = m.clone().encode(3).unwrap();
        assert_eq!(FileMessage::decode(p.clone(), 3).unwrap(), m);
        assert!(FileMessage::decode(p.clone(), 2).is_err());
        let bad = Packet { flags: 1, ..p };
        assert!(FileMessage::decode(bad, 3).is_err());
    }
    let mut download = Download("x".into(), 0).encode(3).unwrap();
    download.stamp.frame = 65536;
    assert!(FileMessage::decode(download, 3).is_err());
    for bad in [
        Data(0, vec![]),
        Data(0, vec![1; CHUNK + 1]),
        Data(FILE_LIMIT, vec![1]),
        End(FILE_LIMIT + 1),
        Upload("..".into(), 2),
        Names(vec!["a".into(); ENTRIES + 1]),
    ] {
        assert!(bad.encode(3).is_err());
    }
    assert_eq!(
        check_chunk(FILE_LIMIT, FILE_LIMIT - 1, FILE_LIMIT - 1, 1),
        Ok(FILE_LIMIT)
    );
    for (n, received, offset, len) in [
        (9, 0, 1, 5),
        (9, 5, 4, 3),
        (5, 5, 5, 1),
        (4, 0, 0, 0),
        (FILE_LIMIT + 1, 0, 0, 1),
        (9, 9, 9, usize::MAX),
        (1, u64::MAX, u64::MAX, 2),
    ] {
        assert!(check_chunk(n, received, offset, len).is_err());
    }
}

#[test]
fn clipboard_accepts_only_bounded_utf8_in_current_epoch() {
    use Clipboard::*;
    for m in [
        Read,
        Write("文本\n🌍".into()),
        Value("".into()),
        Done,
        Unsupported,
        Watch,
    ] {
        let p = m.clone().encode(3).unwrap();
        assert_eq!(Clipboard::decode(p.clone(), 3).unwrap(), m);
        assert!(Clipboard::decode(p.clone(), 9).is_err());
        assert!(Clipboard::decode(Packet { flags: 1, ..p }, 3).is_err());
    }
    let mut non_empty_watch = Watch.encode(3).unwrap();
    assert_eq!(non_empty_watch.tag, 45);
    non_empty_watch.body.push(b'x');
    assert_eq!(
        Clipboard::decode(non_empty_watch, 3),
        Err(Error::Unsupported)
    );
    assert!(Write("a\0b".into()).encode(1).is_err());
    assert!(Value("a".repeat(TEXT_LIMIT + 1)).encode(1).is_err());
    let mut invalid = Write("valid".into()).encode(1).unwrap();
    invalid.body[0] = 0xff;
    assert!(Clipboard::decode(invalid, 1).is_err());
}

#[test]
fn geometry_is_bounded_and_ordered() {
    let size = parse_size("3840x2160").unwrap();
    for valid_ultrawide in ["5120x1440", "1440x2560", "5120x2880", "7680x2160"] {
        let sz = parse_size(valid_ultrawide).unwrap();
        let pkt = Control::CreateSized("Ultrawide".into(), sz)
            .encode()
            .unwrap();
        assert_eq!(
            Control::decode(&pkt).unwrap(),
            Control::CreateSized("Ultrawide".into(), sz)
        );
    }
    let stamp = Stamp {
        epoch: 42,
        frame: 11,
    };
    for m in [
        Control::CreateSized("Layout".into(), size),
        Control::Resize(stamp, size),
        Control::Resized(stamp, size),
        Control::Denied(Denial::Geometry),
    ] {
        let mut p = m.encode().unwrap();
        assert_eq!(Control::decode(&p).unwrap(), m);
        p.stamp.epoch = if p.stamp.epoch == 0 { 42 } else { 0 };
        assert!(Control::decode(&p).is_err());
    }
    for s in [
        "0x300",
        "319x240",
        "640x239",
        "7681x2160",
        "8192x8192",
        "-10x500",
        "640",
        "1024x800x32",
    ] {
        assert!(parse_size(s).is_err(), "{s}");
    }
    let mut p = Control::Resize(stamp, size).encode().unwrap();
    p.body[0..4].copy_from_slice(&8192u32.to_le_bytes());
    assert!(Control::decode(&p).is_err());
}
