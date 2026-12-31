//! Sliding windows on one authenticated stream. Every response, including
//! Idle, consumes one credit. A receipt may grant its replacement. Serial
//! numbers are per attachment, never reset by a resize or another window.
use super::*;

pub const OPEN: u16 = 64;
pub const RECEIPT: u16 = 65;
pub const MAX_DEPTH: u8 = 8;
pub const MIN_PERIOD_MS: u8 = 8;
pub const MAX_PERIOD_MS: u8 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub depth: u8,
    pub period_ms: u8,
}

impl Window {
    fn validate(self, stamp: Stamp) -> Result<Self> {
        if stamp.epoch == 0 || stamp.frame == 0 {
            return Err(Error::Sequence);
        }
        if !(2..=MAX_DEPTH).contains(&self.depth)
            || !(MIN_PERIOD_MS..=MAX_PERIOD_MS).contains(&self.period_ms)
        {
            return Err(Error::Limit);
        }
        Ok(self)
    }

    pub fn open(self, stamp: Stamp) -> Result<Packet> {
        self.validate(stamp)?;
        Ok(Packet {
            tag: OPEN,
            stamp,
            flags: 0,
            body: vec![self.depth, self.period_ms],
        })
    }

    pub fn parse(p: &Packet, base: Stamp) -> Result<Self> {
        if p.tag != OPEN || p.flags != 0 {
            return Err(Error::Unsupported);
        }
        if p.stamp != base {
            return Err(Error::Sequence);
        }
        let &[depth, period_ms] = p.body.as_slice() else {
            return Err(Error::Length);
        };
        Self { depth, period_ms }.validate(base)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Receipt {
    pub stamp: Stamp,
    pub serial: u64,
    pub applied: bool,
    pub renew: bool,
    pub server_send_us: u64,
    pub client_recv_us: u64,
    pub client_apply_us: u64,
    /// Viewer monitor refresh interval in microseconds (e.g. `16667` for 60 Hz,
    /// `8333` for 120 Hz, `6944` for 144 Hz; `0` when unknown).
    pub vsync_period_us: u16,
    /// Microseconds from `client_apply_us` until the viewer's next estimated
    /// display present / VSync boundary (`0` when unknown).
    pub vsync_phase_us: u16,
}

impl Receipt {
    pub const BODY_LEN: usize = 38;

    pub const fn new(stamp: Stamp, serial: u64, applied: bool, renew: bool) -> Self {
        Self {
            stamp,
            serial,
            applied,
            renew,
            server_send_us: 0,
            client_recv_us: 0,
            client_apply_us: 0,
            vsync_period_us: 0,
            vsync_phase_us: 0,
        }
    }

    pub const fn with_timestamps(
        mut self,
        server_send_us: u64,
        client_recv_us: u64,
        client_apply_us: u64,
    ) -> Self {
        self.server_send_us = server_send_us;
        self.client_recv_us = client_recv_us;
        self.client_apply_us = client_apply_us;
        self
    }

    pub const fn with_vsync(mut self, vsync_period_us: u16, vsync_phase_us: u16) -> Self {
        self.vsync_period_us = vsync_period_us;
        self.vsync_phase_us = vsync_phase_us;
        self
    }

    fn validate(self) -> Result<Self> {
        if self.stamp.epoch == 0
            || self.stamp.frame == 0
            || self.serial == 0
            || (!self.applied && self.renew)
        {
            return Err(Error::Ack);
        }
        Ok(self)
    }

    pub fn encode(self) -> Result<Packet> {
        self.validate()?;
        let mut body = Vec::with_capacity(Self::BODY_LEN);
        body.extend_from_slice(&self.serial.to_le_bytes());
        body.extend([self.applied as u8, self.renew as u8]);
        body.extend_from_slice(&self.server_send_us.to_le_bytes());
        body.extend_from_slice(&self.client_recv_us.to_le_bytes());
        body.extend_from_slice(&self.client_apply_us.to_le_bytes());
        body.extend_from_slice(&self.vsync_period_us.to_le_bytes());
        body.extend_from_slice(&self.vsync_phase_us.to_le_bytes());
        Ok(Packet {
            tag: RECEIPT,
            flags: 0,
            stamp: self.stamp,
            body,
        })
    }

    pub fn parse(p: &Packet) -> Result<Self> {
        if p.tag != RECEIPT || p.flags != 0 {
            return Err(Error::Unsupported);
        }
        if p.body.len() != Self::BODY_LEN {
            return Err(Error::Length);
        }
        let mut r = Reader::new(&p.body);
        let serial = r.u64()?;
        let &[applied @ 0..=1, renew @ 0..=1] = r.take(2)? else {
            return Err(Error::Ack);
        };
        let server_send_us = r.u64()?;
        let client_recv_us = r.u64()?;
        let client_apply_us = r.u64()?;
        let vsync_period_us = r.u16()?;
        let vsync_phase_us = r.u16()?;
        Self {
            stamp: p.stamp,
            serial,
            applied: applied == 1,
            renew: renew == 1,
            server_send_us,
            client_recv_us,
            client_apply_us,
            vsync_period_us,
            vsync_phase_us,
        }
        .validate()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const BASE: Stamp = Stamp { epoch: 1, frame: 5 };
    const WINDOW: Window = Window {
        depth: 4,
        period_ms: 16,
    };

    #[test]
    fn only_open_on_an_acknowledged_nonzero_stamp() {
        let mut p = WINDOW.open(BASE).unwrap();
        assert_eq!(Window::parse(&p, BASE), Ok(WINDOW));
        assert!(Window::parse(&p, Stamp { frame: 4, ..BASE }).is_err());
        assert!(WINDOW.open(Stamp { frame: 0, ..BASE }).is_err());
        for bad in [
            vec![1, 16],
            vec![9, 16],
            vec![2, 0],
            vec![8, 101],
            vec![2, 16, 0],
            vec![2],
        ] {
            p.body = bad;
            assert!(Window::parse(&p, BASE).is_err());
        }
    }

    #[test]
    fn receipt_cannot_renew_an_invalidated_chain() {
        let ack = Receipt::new(BASE, 42, true, true)
            .with_timestamps(1_000, 2_500, 3_100)
            .with_vsync(8_333, 2_100);
        let mut p = ack.encode().unwrap();
        assert_eq!(p.body.len(), Receipt::BODY_LEN);
        assert!(p.can_use_micro_header());
        assert_eq!(Receipt::parse(&p), Ok(ack));
        for (i, value) in [(9, 2), (8, 2), (8, 0), (0, 0)] {
            p.body[i] = value;
            assert!(Receipt::parse(&p).is_err());
            p = ack.encode().unwrap();
        }
        p.body.push(0);
        assert!(Receipt::parse(&p).is_err());
        let mut short = ack.encode().unwrap();
        short.body.truncate(10);
        assert_eq!(Receipt::parse(&short), Err(Error::Length));
    }
}
