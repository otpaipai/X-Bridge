//! Corrupt one resource on a synthetic authenticated stream, then check the
//! actual client drains every dependent response before it requests a reset.
use anyhow::Result;
use std::time::Duration;
use xb_client::live::View;
use xb_protocol::{
    Frame, Handle, Op, ROOT, Rect, Size, Stamp, applied,
    control::{Control, Id, Info},
    live::{encode_live, idle, poll},
    window::{Receipt, Window},
};
use xb_transport::Wire;

const ID: Id = Id([0x34; 16]);
const SIZE: Size = Size { w: 320, h: 240 };
const RECT: Rect = Rect {
    x: 0,
    y: 0,
    size: SIZE,
};
const CONFIG: Window = Window {
    depth: 4,
    period_ms: 16,
};

fn stamp(frame: u64) -> Stamp {
    Stamp { epoch: 2, frame }
}

fn full(frame: u64, color: u8) -> Frame {
    Frame {
        stamp: stamp(frame),
        base: 0,
        size: SIZE,
        ops: vec![Op::Patch {
            dst: ROOT,
            rect: RECT,
            bgra: [color, 0, 0, 255].repeat(320 * 240),
        }],
    }
}

async fn server(mut wire: Wire) -> Result<()> {
    assert_eq!(wire.recv().await?, Control::Attach(ID));
    wire.control(Control::Attached(Info {
        id: ID,
        name: "test".into(),
        size: SIZE,
        epoch: 2,
        busy: true,
        live: true,
    }))
    .await?;
    assert_eq!(wire.read(8192).await?, poll(stamp(0), &[])?);
    wire.send(&encode_live(&full(1, 40))?).await?;
    assert_eq!(wire.read(8192).await?, applied(stamp(1), true));
    assert_eq!(wire.read(8192).await?, CONFIG.open(stamp(1))?);
    for n in 2..=4 {
        let mut f = Frame {
            stamp: stamp(n),
            base: n - 1,
            size: SIZE,
            ops: vec![Op::Fill {
                dst: ROOT,
                rect: RECT,
                rgb: n as u32,
            }],
        };
        if n == 3 {
            // No part of the preceding Fill may commit.
            f.ops.push(Op::Drop(Handle {
                id: 33,
                generation: 9,
            }));
        }
        wire.send(&encode_live(&f)?).await?;
    }
    wire.send(&idle(stamp(4))).await?;
    // The credit from the first successful reply is also owed.
    wire.send(&idle(stamp(4))).await?;
    for (serial, frame) in [(1, 2), (2, 3), (3, 4), (4, 4), (5, 4)] {
        let ack = Receipt::parse(&wire.read(8192).await?)?;
        assert_eq!(
            ack,
            Receipt {
                stamp: stamp(frame),
                serial,
                applied: serial == 1,
                renew: serial == 1
            }
        );
    }
    assert_eq!(wire.read(8192).await?, poll(stamp(0), &[])?);
    wire.send(&encode_live(&full(5, 92))?).await?;
    assert_eq!(wire.read(8192).await?, applied(stamp(5), true));
    assert_eq!(wire.read(8192).await?, CONFIG.open(stamp(5))?);
    for serial in 6..=9 {
        wire.send(&idle(stamp(5))).await?;
        assert_eq!(
            Receipt::parse(&wire.read(8192).await?)?,
            Receipt {
                stamp: stamp(5),
                serial,
                applied: true,
                renew: false
            }
        );
    }
    assert_eq!(wire.recv().await?, Control::Detach(stamp(5)));
    wire.control(Control::Detached(stamp(5))).await
}

async fn client(mut wire: Wire) -> Result<()> {
    let mut view = View::attach(&mut wire, ID).await?;
    for _ in 0..2 {
        assert!(view.advance(&mut wire, Some(CONFIG), u64::MAX).await?);
    }
    assert_eq!(view.pending(), 4);
    assert!(view.step(&mut wire, &[]).await.is_err());
    assert!(view.resize(&mut wire, SIZE).await.is_err());
    assert!(view.authorize(&mut wire).await.is_err());
    for n in (0..4).rev() {
        assert!(!view.advance(&mut wire, Some(CONFIG), u64::MAX).await?);
        assert_eq!(view.pending(), n);
        let d = view.desktop.read().unwrap();
        assert!(d.needs_reset());
        assert_eq!(d.stamp(), stamp(2));
        assert!(
            d.image()
                .unwrap()
                .1
                .as_chunks::<4>()
                .0
                .iter()
                .all(|p| *p == [2, 0, 0, 255])
        );
    }
    assert!(view.advance(&mut wire, Some(CONFIG), u64::MAX).await?);
    assert_eq!((view.frames, view.resets), (3, 2));
    assert_eq!(view.desktop.read().unwrap().image().unwrap().1[0], 92);
    for n in (1..=4).rev() {
        assert!(!view.advance(&mut wire, Some(CONFIG), n).await?);
    }
    assert_eq!(view.pending(), 0);
    view.detach(&mut wire).await
}

#[tokio::test]
async fn recovery_drains_without_partial_commit_or_serial_reuse() -> Result<()> {
    let (left, right) = tokio::io::duplex(4096);
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::try_join!(client(Wire::new(left)), server(Wire::new(right)))
    })
    .await??;
    Ok(())
}
