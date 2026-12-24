//! One producer per live attachment. The next frame is derived from the
//! previous *ordered* update. An invalidation forces a fresh slot baseline
//! and discards the speculative caches before sending another dependency.
use super::{moves, stats};
use crate::{display::Wake, sessions::Lease};
use anyhow::{Context, Result, bail, ensure};
use std::{path::Path, sync::Arc, time::Instant};
use tokio::sync::oneshot;
use xb_capture::{Capture, layers::Underlay};
use xb_protocol::{
    Frame, HEADER, Packet, Stamp,
    live::{CursorShape, Input, encode_live_with, idle},
};
use xb_raster::{DeltaStats, Desktop};
use xb_transport::Writer;

pub(super) struct Update {
    pub image: Packet,
    pub cursor: Option<Packet>,
    pub reset: bool,
    pub move_groups: usize,
}

impl Update {
    pub fn idle(previous: Stamp) -> Self {
        Self {
            image: idle(previous),
            cursor: None,
            reset: false,
            move_groups: 0,
        }
    }

    pub fn bytes(&self) -> usize {
        HEADER + self.image.body.len() + self.cursor.as_ref().map_or(0, |p| HEADER + p.body.len())
    }

    pub async fn send(&self, writer: &Writer) -> Result<()> {
        if let Some(cursor) = &self.cursor {
            writer.send(cursor).await?;
        }
        writer.send(&self.image).await
    }
}

pub(super) enum Sample {
    Poll(oneshot::Sender<()>),
    Window { arm: bool, flow: stats::Flow },
}

#[derive(Clone)]
pub struct RenderOptions {
    delta: bool,
    scroll: bool,
    xeda: bool,
    pub(super) adaptive_window: bool,
    merge_moves: bool,
    stats: Option<Arc<stats::Log>>,
}

impl RenderOptions {
    pub fn new(
        delta: bool,
        scroll: bool,
        xeda: bool,
        adaptive_window: bool,
        merge_moves: bool,
        stats: Option<&Path>,
    ) -> Result<Self> {
        Ok(Self {
            delta: delta || scroll,
            scroll,
            xeda,
            adaptive_window,
            merge_moves,
            stats: stats.map(stats::Log::create).transpose()?,
        })
    }
}

pub(super) struct Renderer {
    stats: Option<stats::Observer>,
    pub wake: Option<Wake>,
    last_cursor: Option<CursorShape>,
    sequence: u64,
    audit: Desktop,
    shadow: Option<Desktop>,
    scroll: bool,
    layer: Option<Underlay>,
    merge_moves: bool,
    xeda: bool,
}

impl Renderer {
    pub fn new(epoch: u64, options: &RenderOptions) -> Result<Self> {
        Ok(Self {
            stats: options.stats.as_ref().map(stats::Log::attach),
            wake: None,
            last_cursor: None,
            sequence: 0,
            audit: Desktop::new(epoch)?,
            shadow: options.delta.then(|| Desktop::new(epoch)).transpose()?,
            layer: None,
            merge_moves: options.merge_moves,
            scroll: options.scroll,
            xeda: options.xeda,
        })
    }

    pub(super) fn has_stats(&self) -> bool {
        self.stats.is_some()
    }

    pub async fn prepare(
        mut self,
        lease: &Lease,
        previous: Stamp,
        resized: bool,
        events: Vec<Input>,
        sample: Sample,
    ) -> Result<(Self, Update)> {
        let display = lease.display.clone().context("no live display")?;
        let active = lease.active.clone();
        tokio::task::spawn_blocking(move || {
            let started = self.stats.as_ref().map(|_| Instant::now());
            let (mut capture, reference, cursor) = {
                let mut device = display.lock().unwrap();
                // A disconnected reader can cancel this future while the
                // worker is still waiting for the display lock.
                ensure!(*active.borrow(), "retired capture");
                let reset = previous.frame == 0;
                if reset {
                    self.wake = device.wake();
                }
                let arm = matches!(sample, Sample::Window { arm: true, .. });
                let (capture, reference) =
                    device.update(previous.epoch, reset || resized, &events, arm)?;
                (capture, reference, device.cursor(reset)?)
            };
            let move_groups = capture.move_groups;
            let cursor = self.cursor_packet(cursor, previous)?;
            let mut measurement = self
                .stats
                .as_ref()
                .zip(started)
                .map(|(log, start)| {
                    let flow = match sample {
                        Sample::Window { flow, .. } => flow,
                        Sample::Poll(_) => stats::Flow::default(),
                    };
                    log.sampled(&capture, start, flow)
                })
                .transpose()?;
            let moves = if self.merge_moves && move_groups >= 2 && capture.frame.base != 0 {
                moves::compact(&mut capture.frame)
            } else {
                moves::Stats::default()
            };
            let (planned, delta) = self.plan(capture, reference, previous, resized)?;
            if let Some(s) = &mut measurement {
                s.planned(delta, moves)?;
            }
            let reset = planned.as_ref().is_some_and(|frame| frame.base == 0);
            let image = if let Some(frame) = &planned {
                // The ordinary Poll path must read input while encoding,
                // including when the downstream packet is not ready yet.
                if let Sample::Poll(ack) = sample {
                    let _ = ack.send(());
                }
                encode_live_with(frame, self.xeda)?
            } else {
                idle(previous)
            };
            let update = Update {
                image,
                cursor,
                reset,
                move_groups,
            };
            if let Some((log, s)) = self.stats.as_ref().zip(measurement) {
                log.finish(
                    s,
                    planned.as_ref(),
                    update.image.stamp.frame,
                    update.bytes(),
                )?;
            }
            Ok((self, update))
        })
        .await?
    }

    fn cursor_packet(
        &mut self,
        cursor: Option<CursorShape>,
        previous: Stamp,
    ) -> Result<Option<Packet>> {
        let Some(shape) = cursor else { return Ok(None) };
        // Distinct X resources can draw an identical cursor. Compare the
        // complete image and hotspot, and replay them on every new baseline.
        if previous.frame != 0 && self.last_cursor.as_ref() == Some(&shape) {
            return Ok(None);
        }
        let packet = shape.packet(previous)?;
        self.last_cursor = Some(shape);
        Ok(Some(packet))
    }

    fn plan(
        &mut self,
        capture: Capture,
        reference: Option<Vec<u8>>,
        previous: Stamp,
        resized: bool,
    ) -> Result<(Option<Frame>, DeltaStats)> {
        let mut delta = DeltaStats::default();
        let mut frame = capture.frame;
        let mut changed = !frame.ops.is_empty();
        if changed {
            let n = self
                .sequence
                .checked_add(1)
                .context("frame counter exhausted")?;
            frame.stamp = Stamp {
                epoch: previous.epoch,
                frame: n,
            };
            if frame.base != 0 {
                ensure!(
                    !resized && previous.frame != 0 && previous.frame == self.sequence,
                    "invalid capture predecessor"
                );
                frame.base = previous.frame;
            } else {
                if reference.is_some() && (capture.scene.is_some() || capture.stopped_after > 0) {
                    eprintln!(
                        "window audit: {} nodes, {} redirected subtrees skipped, {} visits before capacity fallback",
                        capture.scene.as_ref().map_or(0, |s| s.nodes.len()),
                        capture.redirected_subtrees,
                        capture.stopped_after
                    );
                }
                self.layer = capture.scene.is_some().then(Underlay::default);
            }
            if let Some(cache) = &mut self.layer {
                cache.plan(&mut frame, capture.scene)?;
            }
            if let Some(replica) = &mut self.shadow {
                delta = if self.scroll {
                    replica.compact_motion(&mut frame)?
                } else {
                    replica.compact(&mut frame)?
                };
                if frame.ops.is_empty() {
                    if let Some(cache) = &mut self.layer {
                        cache.unchanged(&frame)?;
                    }
                    changed = false;
                }
            }
            if changed {
                self.sequence = n;
            }
        }
        if let Some(image) = reference {
            if changed {
                self.audit.apply(&frame)?;
            }
            let (size, actual) = self.audit.image().context("audit baseline missing")?;
            ensure!(image.len() == actual.len(), "audit geometry mismatch");
            if let Some(offset) = image.iter().zip(actual).position(|(a, b)| a != b) {
                let i = offset / 4;
                bail!(
                    "X11 audit mismatch at frame {}, x={} y={} ops={}",
                    self.sequence,
                    i % size.w as usize,
                    i / size.w as usize,
                    frame.ops.len()
                );
            }
        }
        ensure!(
            changed || (previous.frame != 0 && !resized),
            "empty initial screen"
        );
        Ok((changed.then_some(frame), delta))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_equality_is_exact_and_resets_are_self_contained() -> Result<()> {
        let mut renderer = Renderer::new(
            3,
            &RenderOptions::new(false, false, false, false, false, None)?,
        )?;
        let base = Stamp { epoch: 3, frame: 0 };
        let normal = Stamp { epoch: 3, frame: 1 };
        let mut shape = CursorShape {
            width: 2,
            height: 1,
            xhot: 0,
            yhot: 0,
            argb: vec![0xff123456, 0],
        };
        assert!(renderer.cursor_packet(Some(shape.clone()), base)?.is_some());
        assert!(renderer.cursor_packet(None, normal)?.is_none());
        assert!(
            renderer
                .cursor_packet(Some(shape.clone()), normal)?
                .is_none()
        );
        shape.argb[0] ^= 1;
        assert!(
            renderer
                .cursor_packet(Some(shape.clone()), normal)?
                .is_some()
        );
        shape.xhot = 1;
        assert!(
            renderer
                .cursor_packet(Some(shape.clone()), normal)?
                .is_some()
        );
        assert!(renderer.cursor_packet(Some(shape), base)?.is_some());
        assert!(
            renderer
                .cursor_packet(Some(CursorShape::default()), normal)?
                .is_some()
        );
        Ok(())
    }
}
