//! Local CPU breakdown for synthetic opaque X11 patches. No display, network,
//! cache history or site data. Never interpret this as user-visible latency.
use std::time::Instant;
use xb_protocol::{
    Frame, HEADER, Op, ROOT, Size, Stamp,
    live::{decode_live, encode_live_with},
};
use xb_raster::Desktop;

const SIZE: Size = Size { w: 1069, h: 471 };

fn color(x: u32, y: u32) -> u32 {
    let a = (x % 47, y % 37);
    let id = (x / 47 + 3 * (y / 37)) % 7;
    if x.is_multiple_of(31) || y.is_multiple_of(23) {
        0x204264
    } else if (x.is_multiple_of(13) || y.is_multiple_of(17)) && id < 4 {
        0x76cea7
    } else if (3..=27).contains(&a.0) && (7..=29).contains(&a.1) {
        if a.0 == 3 || a.0 == 27 || a.1 == 7 || a.1 == 29 {
            0xfe9155
        } else if (a.0 + a.1).is_multiple_of(4) {
            0x225fa3 + id * 0x061223
        } else {
            0x19262f
        }
    } else {
        0x172338
    }
}

fn drawing(case: &str, frame: u64) -> Frame {
    let mut bgra = Vec::with_capacity(SIZE.pixels().unwrap() * 4);
    let step = frame as u32 - 1;
    let mut state = 41u32;
    for y in 0..SIZE.h {
        for x in 0..SIZE.w {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            let pixel = match case {
                "solid" => 0x182f41 + step,
                "text" => {
                    if (x / 4 + y / 3 + step) % 11 < 4 {
                        0xefefef
                    } else {
                        0x31506a
                    }
                }
                "move" => color(x + 200 * step, y),
                "lines" => {
                    if x % 97 == 0 || y % 73 == 0 {
                        0xbfc042
                    } else {
                        color(x + 200 * step, y)
                    }
                }
                "detail" => {
                    if (state ^ step).is_multiple_of(41) {
                        0xaaaaff
                    } else {
                        color(x, y + 55 * step)
                    }
                }
                "zoom" => color(x * 4 / (4 + step), y * 4 / (4 + step)),
                "colors" => (state & 63) * 0x030107 + step,
                "noise" => state ^ step,
                _ => unreachable!(),
            };
            bgra.extend_from_slice(&(pixel | 0xff00_0000).to_le_bytes());
        }
    }
    Frame {
        stamp: Stamp { epoch: 1, frame },
        base: frame - 1,
        size: SIZE,
        ops: vec![Op::Patch {
            rect: SIZE.full(),
            dst: ROOT,
            bgra,
        }],
    }
}

fn main() {
    let reps: usize = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "32".into())
        .parse()
        .unwrap();
    assert!((1..=1000).contains(&reps));
    println!("case,method,sample,reused,predicted,bytes,plan_us,encode_us,decode_us,apply_us");
    let methods = ["lz4", "xeda", "delta", "scroll"];
    for case in [
        "solid", "text", "move", "lines", "detail", "zoom", "colors", "noise",
    ] {
        let mut desktop = Desktop::new(1).unwrap();
        desktop.apply(&drawing(case, 1)).unwrap();
        let update = drawing(case, 2);
        let mut expected = desktop.clone();
        expected.apply(&update).unwrap();
        for sample in 0..reps + 4 {
            for i in 0..methods.len() {
                let method = methods[(i + sample) % methods.len()];
                let mut f = update.clone();
                let mut before = desktop.clone();
                let mut client = desktop.clone();
                let start = Instant::now();
                let stats = match method {
                    "delta" => before.compact(&mut f).unwrap(),
                    "scroll" => before.compact_motion(&mut f).unwrap(),
                    _ => Default::default(),
                };
                let t1 = Instant::now();
                let packet = encode_live_with(&f, method != "lz4").unwrap();
                let t2 = Instant::now();
                let decoded = decode_live(&packet).unwrap();
                let t3 = Instant::now();
                client.apply(&decoded).unwrap();
                let end = Instant::now();
                assert!(client == expected && decoded == f);
                if sample >= 4 {
                    println!(
                        "{case},{method},{},{},{},{},{},{},{},{}",
                        sample - 3,
                        stats.translated,
                        stats.predicted,
                        packet.body.len() + HEADER,
                        (t1 - start).as_micros(),
                        (t2 - t1).as_micros(),
                        (t3 - t2).as_micros(),
                        (end - t3).as_micros()
                    );
                }
            }
        }
    }
}
