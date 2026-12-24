//! Deterministic source for protocol integration tests. No access to the
//! client's oracle directory is needed.
use anyhow::{Context, Result, bail, ensure};
use std::{fs, path::Path};
use xb_protocol::{
    Frame, Op, ROOT, Sender, Size, Stamp, control::Control, encode_frame, parse_applied,
};
use xb_raster::Desktop;
use xb_transport::Wire;

pub struct Trace(Vec<Frame>);
impl Trace {
    pub fn open(dir: &Path) -> Result<Self> {
        let mut frames = Vec::new();
        let mut budget = 256usize * 1024 * 1024;
        let mut verifier = Desktop::new(1)?;
        for i in 1..=4096 {
            let path = dir.join(format!("{i:06}.cap"));
            if !path.try_exists()? {
                break;
            }
            let len = path.metadata()?.len() as usize;
            budget = budget.checked_sub(len).context("trace size limit")?;
            let cap = xb_capture::parse(&fs::read(&path)?, 1)?;
            ensure!(cap.frame.stamp.frame == i, "capture sequence");
            verifier.apply(&cap.frame)?;
            frames.push(cap.frame);
        }
        ensure!(!frames.is_empty(), "empty trace");
        Ok(Self(frames))
    }

    pub fn size(&self) -> Size {
        self.0[0].size
    }

    /// For offline replay only. If a client invalidates, rebuild from the
    /// captured prefix. Restore only previously visible protocol resources.
    fn recover(&self, end: usize, epoch: u64) -> Result<Desktop> {
        let mut d = Desktop::new(epoch)?;
        for frame in &self.0[..=end] {
            let mut f = frame.clone();
            f.stamp.epoch = epoch;
            d.apply(&f)?;
        }
        Ok(d)
    }
    pub async fn serve(&self, wire: &mut Wire, epoch: u64) -> Result<Stamp> {
        let mut tx = Sender::new(epoch)?;
        let mut recovery: Option<Desktop> = None;
        let mut sequence = 0;
        for (i, src) in self.0.iter().enumerate() {
            let mut frame = src.clone();
            frame.stamp.epoch = epoch;
            if frame.base == 0 {
                recovery = None;
            }
            if let Some(d) = &mut recovery {
                // Restore the state *before* the next operation. If the
                // resources and delta cannot fit, stay on full images until
                // a smaller prefix (or a natural reset) is available.
                let candidate = d.resource_prefix(8 * 1024 * 1024).and_then(|mut prefix| {
                    prefix.extend(frame.ops.iter().cloned());
                    let next = Frame {
                        stamp: frame.stamp,
                        base: frame.base,
                        size: frame.size,
                        ops: prefix,
                    };
                    encode_frame(&next).ok().map(|_| next)
                });
                if let Some(resumed) = candidate {
                    frame = resumed;
                    recovery = None;
                } else {
                    d.apply(&frame)?;
                }
            }
            let mut retried = false;
            loop {
                sequence += 1;
                let stamp = Stamp {
                    epoch,
                    frame: sequence,
                };
                let msg = if let Some(d) = &recovery {
                    let (size, image) = d.image().context("missing baseline")?;
                    Frame {
                        stamp,
                        base: 0,
                        size,
                        ops: vec![Op::Patch {
                            dst: ROOT,
                            rect: size.full(),
                            bgra: image.to_vec(),
                        }],
                    }
                } else {
                    frame.stamp = stamp;
                    if frame.base != 0 {
                        frame.base = sequence - 1;
                    }
                    frame.clone()
                };
                tx.submit(&msg)?;
                wire.send(&encode_frame(&msg)?).await?;
                let packet = wire.read(0).await?;
                if let Ok(Control::Detach(req)) = Control::decode(&packet) {
                    ensure!(req.epoch == epoch && req.frame == tx.base(), "stale detach");
                    return Ok(req);
                }
                let (ack, success) = parse_applied(&packet)?;
                tx.acknowledge(ack, success)?;
                if success {
                    break;
                }
                if retried {
                    bail!("recovery rejected");
                }
                retried = true;
                if recovery.is_none() {
                    recovery = Some(self.recover(i, epoch)?);
                }
            }
        }
        let stamp = Stamp {
            epoch,
            frame: tx.base(),
        };
        wire.control(Control::Complete(stamp)).await?;
        ensure!(
            wire.recv().await? == Control::Detach(stamp),
            "expected matching detach"
        );
        Ok(stamp)
    }
}
