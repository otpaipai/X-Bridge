use std::collections::BTreeMap;
use std::path::PathBuf;
use xb_protocol::control::{
    Control, DeviceEntry, FEAT_DEVICE_MGMT, MAX_DEVICES, MIN_COMPAT_FEATURES, NEGOTIATE,
    Requirements, ShadowAccess,
};
use xb_protocol::exchange::{Clipboard, FileMessage};
use xb_protocol::live::{
    AssistEntry, AssistNotice, CursorShape, InputStream, decode_live, parse_poll,
};
use xb_protocol::window::{Receipt, Window};
use xb_protocol::{
    HEADER, MAX_BODY, MAX_CAPTURE_RESOURCES, MAX_CAPTURE_SURFACES, MAX_OPS, MAX_PIXELS, MAX_SIDE,
    MICRO_HEADER, MICRO_MAGIC, Packet, Size, Stamp, decode_frame, parse_applied,
};

struct Rng(u64);

impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        if bound == 0 {
            0
        } else {
            (self.next_u64() as usize) % bound
        }
    }

    fn fill(&mut self, buf: &mut [u8]) {
        for chunk in buf.chunks_mut(8) {
            let b = self.next_u64().to_le_bytes();
            let n = chunk.len();
            chunk.copy_from_slice(&b[..n]);
        }
    }

    fn mutate(&mut self, seed: &[u8]) -> Vec<u8> {
        if seed.is_empty() {
            return Vec::new();
        }
        let mut out = seed.to_vec();
        match self.next_usize(4) {
            0 => {
                // Truncate at random offset.
                let new_len = self.next_usize(out.len());
                out.truncate(new_len);
            }
            1 => {
                // Flip 1..=3 random bytes.
                let flips = 1 + self.next_usize(3);
                for _ in 0..flips {
                    let i = self.next_usize(out.len());
                    out[i] ^= 1u8 << self.next_usize(8);
                }
            }
            2 => {
                // Overwrite 1..=8 bytes with boundary values (0x00, 0xff, 0x80).
                let count = 1 + self.next_usize(8).min(out.len());
                let vals = [0x00u8, 0xffu8, 0x7fu8, 0x80u8, 0x01u8];
                for _ in 0..count {
                    let i = self.next_usize(out.len());
                    out[i] = vals[self.next_usize(vals.len())];
                }
            }
            _ => {
                // Append trailing garbage.
                let extra = 1 + self.next_usize(16);
                let start = out.len();
                out.resize(start + extra, 0);
                self.fill(&mut out[start..]);
            }
        }
        out
    }
}

fn eval_c_uint_expr(raw: &str) -> u64 {
    let expr = raw
        .trim()
        .trim_start_matches('(')
        .trim_end_matches(')')
        .trim();
    let mut acc: u64 = 1;
    for part in expr.split('*') {
        let tok = part.trim().trim_end_matches(['U', 'u', 'L', 'l']);
        let val = if let Some(hex) = tok.strip_prefix("0x").or_else(|| tok.strip_prefix("0X")) {
            u64::from_str_radix(hex, 16).unwrap_or_else(|e| panic!("bad hex {raw:?}: {e}"))
        } else {
            tok.parse::<u64>()
                .unwrap_or_else(|e| panic!("bad int {raw:?}: {e}"))
        };
        acc = acc
            .checked_mul(val)
            .unwrap_or_else(|| panic!("overflow in {raw:?}"));
    }
    acc
}

fn parse_c_defines(src: &str) -> BTreeMap<String, u64> {
    let mut map = BTreeMap::new();
    for line in src.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("#define") else {
            continue;
        };
        let rest = rest.trim();
        let mut parts = rest.splitn(2, char::is_whitespace);
        let Some(name) = parts.next() else {
            continue;
        };
        let Some(val) = parts.next() else {
            continue;
        };
        if name.starts_with("XB_") && name != "XB_ABI_LIMITS_H" {
            map.insert(name.to_string(), eval_c_uint_expr(val));
        }
    }
    map
}

#[test]
fn c_abi_limits_header_matches_rust_protocol() {
    let header_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("xserver")
        .join("xb_abi_limits.h");
    let src = std::fs::read_to_string(&header_path)
        .unwrap_or_else(|e| panic!("failed to read {}: {e}", header_path.display()));
    let defs = parse_c_defines(&src);

    assert_eq!(defs.get("XB_MAX_SIDE").copied(), Some(u64::from(MAX_SIDE)));
    assert_eq!(defs.get("XB_MAX_PIXELS").copied(), Some(MAX_PIXELS as u64));
    assert_eq!(defs.get("XB_MAX_OPS").copied(), Some(MAX_OPS as u64));
    assert_eq!(
        defs.get("XB_MAX_CAPTURE_SURFACES").copied(),
        Some(MAX_CAPTURE_SURFACES as u64)
    );
    assert_eq!(
        defs.get("XB_RESOURCE_BUDGET").copied(),
        Some(MAX_CAPTURE_RESOURCES as u64)
    );
    assert_eq!(
        defs.get("XB_MAX_ALPHA_GLYPHS").copied(),
        Some(xb_protocol::MAX_ALPHA_GLYPHS as u64)
    );
    assert_eq!(
        defs.get("XB_MAX_COMPOSITE_LAYERS").copied(),
        Some(xb_protocol::MAX_LAYERS as u64)
    );
    // Sanity check 7680x2160 underlay leaves > 192 MiB for pixmaps in 256 MiB budget.
    let underlay = MAX_PIXELS * 4;
    assert_eq!(MAX_CAPTURE_RESOURCES, 256 * 1024 * 1024);
    assert!(MAX_CAPTURE_RESOURCES - underlay > 192 * 1024 * 1024);
}

#[test]
fn adversarial_packet_headers_never_panic() {
    let mut rng = Rng(0x5eed_c0de_2026_0800);
    let mut header = [0u8; HEADER];

    let mut micro = [0u8; MICRO_HEADER];
    for i in 0..2048 {
        rng.fill(&mut header);
        if i % 3 == 0 {
            header[..4].copy_from_slice(xb_protocol::MAGIC);
            header[4..6].copy_from_slice(&xb_protocol::VERSION.to_le_bytes());
        }
        if i % 5 == 0 {
            // Force oversized body length fields (u32::MAX, MAX_BODY + 1).
            let huge = if i % 2 == 0 {
                u32::MAX
            } else {
                (MAX_BODY + 1) as u32
            };
            header[8..12].copy_from_slice(&huge.to_le_bytes());
        }
        let max = match i % 4 {
            0 => 0,
            1 => 65536,
            2 => MAX_BODY,
            _ => usize::MAX,
        };
        let _ = Packet::from_header(&header, max);

        rng.fill(&mut micro);
        if i % 2 == 0 {
            micro[..2].copy_from_slice(MICRO_MAGIC);
        }
        let _ = Packet::from_micro_header(&micro, max);
    }

    // Explicitly verify MAX_BODY + 1 and u32::MAX are rejected even with max = usize::MAX.
    for huge in [(MAX_BODY + 1) as u32, u32::MAX] {
        header = [0u8; HEADER];
        header[..4].copy_from_slice(xb_protocol::MAGIC);
        header[4..6].copy_from_slice(&xb_protocol::VERSION.to_le_bytes());
        header[8..12].copy_from_slice(&huge.to_le_bytes());
        assert!(Packet::from_header(&header, usize::MAX).is_err());
    }
    // Micro-header with len=1 rejected when max=0, and wrong magic rejected.
    micro = [0u8; MICRO_HEADER];
    micro[..2].copy_from_slice(MICRO_MAGIC);
    micro[3] = 1;
    assert!(Packet::from_micro_header(&micro, 0).is_err());
    micro[..2].copy_from_slice(b"XB");
    assert!(Packet::from_micro_header(&micro, MAX_BODY).is_err());
}

#[test]
fn adversarial_control_and_frame_decoders_never_panic() {
    let mut rng = Rng(0xdead_beef_0800_cafe);
    let stamp = Stamp { epoch: 1, frame: 1 };
    let size = Size { w: 640, h: 480 };

    let valid_controls = vec![
        Control::Hello(Requirements::local()),
        Control::Welcome(Requirements {
            features: MIN_COMPAT_FEATURES | FEAT_DEVICE_MGMT,
            max_body: 36 * 1024 * 1024,
            version: "0.8.0".into(),
        }),
        Control::ListDevices,
        Control::Devices(vec![DeviceEntry {
            fingerprint: "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".into(),
            label: "workstation-1".into(),
        }]),
        Control::RevokeDevice("aa".repeat(32)),
        Control::DeviceRevoked("bb".repeat(32)),
        Control::AttachShadow {
            id: xb_protocol::control::Id([7; 16]),
            assistant: "alice".into(),
            access: ShadowAccess::ViewOnly,
        },
        Control::SetShadowAccess(stamp, ShadowAccess::SharedInput),
    ];

    let mut seeds: Vec<Packet> = valid_controls
        .into_iter()
        .map(|c| c.encode().expect("valid control encodes"))
        .collect();
    seeds.push(
        AssistNotice {
            viewers: vec![AssistEntry {
                name: "bob".into(),
                access: ShadowAccess::ViewOnly,
                is_admin: true,
            }],
        }
        .packet(stamp)
        .expect("valid assist encodes"),
    );
    seeds.push(
        CursorShape {
            width: 2,
            height: 2,
            xhot: 0,
            yhot: 0,
            argb: vec![0xff000000, 0xffffffff, 0xffffffff, 0xff000000],
        }
        .packet(stamp)
        .expect("valid cursor encodes"),
    );
    seeds.push(
        Window {
            depth: 4,
            period_ms: 16,
        }
        .open(stamp)
        .expect("valid window encodes"),
    );
    seeds.push(
        Receipt::new(stamp, 1, true, true)
            .with_timestamps(100, 200, 300)
            .encode()
            .expect("valid receipt encodes"),
    );
    seeds.push(
        Clipboard::Write("hello world".into())
            .encode(1)
            .expect("valid clip encodes"),
    );
    seeds.push(
        FileMessage::Upload("design.gds".into(), 1024)
            .encode(1)
            .expect("valid file encodes"),
    );

    // Check Device list cap enforcement (MAX_DEVICES + 1 must fail).
    let oversized_devices = Control::Devices(
        (0..=MAX_DEVICES)
            .map(|i| DeviceEntry {
                fingerprint: format!("{i:064x}"),
                label: "d".into(),
            })
            .collect(),
    );
    assert!(oversized_devices.encode().is_err());

    // Sanity check NEGOTIATE includes FEAT_DEVICE_MGMT.
    assert_ne!(NEGOTIATE & FEAT_DEVICE_MGMT, 0);

    // Mutate valid seeds + pure random packets across all decoders.
    for round in 0..2500 {
        let p = if round % 2 == 0 {
            let seed = &seeds[rng.next_usize(seeds.len())];
            let body = rng.mutate(&seed.body);
            Packet {
                tag: if round % 6 == 0 {
                    rng.next_u64() as u16
                } else {
                    seed.tag
                },
                flags: if round % 8 == 0 {
                    rng.next_u64() as u32
                } else {
                    seed.flags
                },
                stamp: if round % 10 == 0 {
                    Stamp {
                        epoch: rng.next_u64(),
                        frame: rng.next_u64(),
                    }
                } else {
                    seed.stamp
                },
                body,
            }
        } else {
            let len = rng.next_usize(192);
            let mut body = vec![0u8; len];
            rng.fill(&mut body);
            Packet {
                tag: (rng.next_usize(128)) as u16,
                flags: if round % 4 == 0 {
                    0
                } else {
                    rng.next_u64() as u32
                },
                stamp: Stamp {
                    epoch: rng.next_u64() % 4,
                    frame: rng.next_u64() % 4,
                },
                body,
            }
        };

        let _ = Control::decode(&p);
        let _ = decode_frame(&p);
        let _ = decode_live(&p);
        let _ = parse_applied(&p);
        let _ = parse_poll(&p, stamp, size);
        let _ = Window::parse(&p, stamp);
        let _ = Receipt::parse(&p);
        let _ = CursorShape::parse(&p, stamp);
        let _ = AssistNotice::parse(&p, stamp);
        let mut input_stream = InputStream::new(1);
        let _ = input_stream.decode(&p, size);
        let _ = Clipboard::decode(p.clone(), 1);
        let _ = FileMessage::decode(p, 1);
    }
}

#[test]
fn adversarial_xeda_image_decoder_never_panics() {
    let mut rng = Rng(0x1337_f00d_eeda_0800);
    // Build a valid 64x64 opaque BGRA tile and encode it if eligible.
    let w = 64u32;
    let h = 64u32;
    let mut bgra = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let color = if ((x / 8) + (y / 8)) % 2 == 0 {
                [0x10u8, 0x20, 0x30, 0xff]
            } else {
                [0xe0u8, 0xd0, 0xc0, 0xff]
            };
            bgra.extend_from_slice(&color);
        }
    }
    let seed = xb_image_codec::encode(w, h, &bgra)
        .expect("encode succeeds")
        .expect("tile encodes as XEDA");

    // Truncated prefixes must all fail cleanly without panicking.
    for len in 0..seed.len() {
        assert!(xb_image_codec::decode(w, h, &seed[..len]).is_err());
    }

    // Mutated valid blobs + bad geometry + random buffers.
    let dims = [
        (0u32, 0u32),
        (1, 1),
        (64, 64),
        (128, 65),
        (8192, 8192),
        (8193, 1),
        (u32::MAX, 1),
    ];
    for round in 0..1500 {
        let (dw, dh) = dims[rng.next_usize(dims.len())];
        let buf = if round % 2 == 0 {
            rng.mutate(&seed)
        } else {
            let len = rng.next_usize(256);
            let mut b = vec![0u8; len];
            rng.fill(&mut b);
            if round % 4 == 0 && b.len() >= 6 {
                b[..6].copy_from_slice(b"XEDA\x03\x00");
            }
            b
        };
        let _ = xb_image_codec::decode(dw, dh, &buf);
    }
}
