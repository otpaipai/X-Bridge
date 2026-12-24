use crate::display::{Display, Launch};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, Weak};
use subtle::ConstantTimeEq;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use xb_protocol::{
    Size,
    control::{Channel, Denial, Id, Info, MAX_SESSIONS, Ticket},
};

type Result<T> = std::result::Result<T, Denial>;

/// A registry belongs to exactly one OS identity. Gateways authenticate that
/// identity before interacting with the registry.
#[derive(Clone)]
pub struct Registry {
    entries: Arc<Mutex<BTreeMap<Id, Entry>>>,
    capacity: Arc<Semaphore>,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            entries: Arc::default(),
            capacity: Arc::new(Semaphore::new(MAX_SESSIONS)),
        }
    }
}

pub type SharedDisplay = Arc<Mutex<Display>>;
struct Entry {
    info: Info,
    display: Option<SharedDisplay>,
    grant: Option<Grant>,
    _permit: OwnedSemaphorePermit,
}

struct Grant {
    ticket: Ticket,
    alive: watch::Sender<bool>,
    clipboard: Arc<Semaphore>,
    files: Arc<Semaphore>,
}

pub struct Binding {
    pub display: Weak<Mutex<Display>>,
    pub active: watch::Receiver<bool>,
    _permit: OwnedSemaphorePermit,
}

impl Registry {
    pub fn list(&self) -> Vec<Info> {
        self.entries
            .lock()
            .unwrap()
            .values()
            .map(|e| e.info.clone())
            .collect()
    }

    pub fn get(&self, id: Id) -> Result<Info> {
        self.entries
            .lock()
            .unwrap()
            .get(&id)
            .map(|e| e.info.clone())
            .ok_or(Denial::Unavailable)
    }

    pub fn create(&self, name: String, size: Size, config: Option<&Launch>) -> Result<Info> {
        // Reserve before starting any external processes. Failed launches
        // release the slot without putting a partial entry into the list.
        let permit = self
            .capacity
            .clone()
            .try_acquire_owned()
            .map_err(|_| Denial::Capacity)?;
        let mut buf = [0; 16];
        getrandom::fill(&mut buf).map_err(|_| Denial::Unavailable)?;
        let id = Id(buf);
        let display = match config {
            None => None,
            Some(cfg) => Some(Arc::new(Mutex::new(Display::launch(cfg, id).map_err(
                |e| {
                    eprintln!("desktop setup failed: {e:#}");
                    Denial::Unavailable
                },
            )?))),
        };
        let mut sessions = self.entries.lock().unwrap();
        if sessions.contains_key(&id) {
            return Err(Denial::Capacity);
        }
        let info = Info {
            id,
            name,
            size,
            epoch: 0,
            busy: false,
            live: display.is_some(),
        };
        sessions.insert(
            id,
            Entry {
                info: info.clone(),
                display,
                grant: None,
                _permit: permit,
            },
        );
        Ok(info)
    }

    /// Probe only our own, detached children with nonblocking waitid.
    /// Destructors may wait for process exit, so run them outside the lock.
    pub fn reap(&self) {
        let retired = {
            let mut sessions = self.entries.lock().unwrap();
            let finished = sessions
                .iter()
                .filter_map(|(&id, entry)| {
                    if entry.info.busy {
                        return None;
                    }
                    let device = entry.display.as_ref()?.try_lock().ok()?;
                    device.finished().then_some(id)
                })
                .collect::<Vec<_>>();
            finished
                .into_iter()
                .filter_map(|id| sessions.remove(&id))
                .collect::<Vec<_>>()
        };
        drop(retired);
    }

    pub fn attach(&self, id: Id) -> Result<Lease> {
        let mut sessions = self.entries.lock().unwrap();
        let entry = sessions.get_mut(&id).ok_or(Denial::Unavailable)?;
        let info = &mut entry.info;
        if info.busy {
            return Err(Denial::Busy);
        }
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).map_err(|_| Denial::Unavailable)?;
        info.epoch = info.epoch.checked_add(1).ok_or(Denial::Capacity)?;
        info.busy = true;
        let ticket = Ticket {
            id,
            epoch: info.epoch,
            key,
        };
        let (alive, active) = watch::channel(true);
        entry.grant = Some(Grant {
            ticket: ticket.clone(),
            alive,
            clipboard: Arc::new(Semaphore::new(1)),
            files: Arc::new(Semaphore::new(1)),
        });
        Ok(Lease {
            registry: self.clone(),
            active,
            ticket,
            display: entry.display.clone(),
            info: info.clone(),
        })
    }

    pub fn bind(&self, t: &Ticket, channel: Channel) -> Result<Binding> {
        let sessions = self.entries.lock().unwrap();
        let entry = sessions.get(&t.id).ok_or(Denial::Unavailable)?;
        let grant = entry.grant.as_ref().ok_or(Denial::Unavailable)?;
        if t.epoch != grant.ticket.epoch || !bool::from(t.key.ct_eq(&grant.ticket.key)) {
            return Err(Denial::Unavailable);
        }
        let limit = match channel {
            Channel::Clipboard => &grant.clipboard,
            Channel::Files => &grant.files,
        };
        Ok(Binding {
            display: entry
                .display
                .as_ref()
                .map_or_else(Weak::new, Arc::downgrade),
            active: grant.alive.subscribe(),
            _permit: limit
                .clone()
                .try_acquire_owned()
                .map_err(|_| Denial::Busy)?,
        })
    }

    pub fn terminate(&self, id: Id, expected: u64) -> Result<()> {
        let mut sessions = self.entries.lock().unwrap();
        let info = &sessions.get(&id).ok_or(Denial::Unavailable)?.info;
        if info.epoch != expected {
            return Err(Denial::Stale);
        }
        if info.busy {
            return Err(Denial::Busy);
        }
        let removed = sessions.remove(&id);
        drop(sessions);
        drop(removed);
        Ok(())
    }
}

pub struct Lease {
    registry: Registry,
    pub active: watch::Receiver<bool>,
    pub ticket: Ticket,
    pub info: Info,
    pub display: Option<SharedDisplay>,
}

impl Lease {
    pub fn resized(&self, size: Size) -> Result<()> {
        let mut sessions = self.registry.entries.lock().unwrap();
        let entry = sessions.get_mut(&self.info.id).ok_or(Denial::Unavailable)?;
        if !entry.info.busy || entry.info.epoch != self.info.epoch {
            return Err(Denial::Stale);
        }
        entry.info.size = size;
        Ok(())
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        // Stop accepting auxiliary streams before touching X11. The watch
        // wakes transfers blocked on I/O, including a quiet clipboard.
        let grant = {
            let mut entries = self.registry.entries.lock().unwrap();
            entries
                .get_mut(&self.info.id)
                .filter(|entry| entry.info.epoch == self.info.epoch)
                .and_then(|entry| entry.grant.take())
        };
        if let Some(grant) = grant {
            grant.alive.send_replace(false);
        }
        // Keep the lease marked busy until all held input is released.
        if let Some(display) = &self.display
            && let Ok(mut d) = display.lock()
        {
            let _ = d.disconnect();
        }
        if let Some(current) = self.registry.entries.lock().unwrap().get_mut(&self.info.id)
            && current.info.epoch == self.info.epoch
        {
            current.info.busy = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_current_lease_can_bind_one_stream_per_kind() {
        let r = Registry::default();
        let size = Size { w: 320, h: 240 };
        let a = r.create("a".into(), size, None).unwrap();
        let b = r.create("b".into(), size, None).unwrap();
        let primary = r.attach(a.id).unwrap();
        let _second = r.attach(b.id).unwrap();
        let ticket = primary.ticket.clone();
        let mut foreign = ticket.clone();
        foreign.id = b.id;
        assert_eq!(
            r.bind(&foreign, Channel::Clipboard).err(),
            Some(Denial::Unavailable)
        );
        let mut bad = ticket.clone();
        bad.key[31] ^= 1;
        assert_eq!(
            r.bind(&bad, Channel::Files).err(),
            Some(Denial::Unavailable)
        );
        let text = r.bind(&ticket, Channel::Clipboard).unwrap();
        let files = r.bind(&ticket, Channel::Files).unwrap();
        assert_eq!(r.bind(&ticket, Channel::Files).err(), Some(Denial::Busy));
        assert!(*text.active.borrow());
        drop(primary);
        assert!(!*text.active.borrow());
        assert!(!*files.active.borrow());
        let next = r.attach(a.id).unwrap();
        assert_eq!(
            r.bind(&ticket, Channel::Files).err(),
            Some(Denial::Unavailable)
        );
        assert!(r.bind(&next.ticket, Channel::Files).is_ok());
    }

    #[test]
    fn admission_reserves_capacity_until_termination() {
        let registry = Registry::default();
        let size = Size { w: 320, h: 240 };
        let mut entries = vec![];
        let pending = registry.capacity.clone().try_acquire_owned().unwrap();
        for _ in 1..MAX_SESSIONS {
            entries.push(registry.create("demo".into(), size, None).unwrap());
        }
        assert_eq!(
            registry.create("extra".into(), size, None),
            Err(Denial::Capacity)
        );
        drop(pending);
        registry.create("last".into(), size, None).unwrap();
        registry.reap();
        assert_eq!(registry.list().len(), MAX_SESSIONS);
        assert_eq!(
            registry.create("extra".into(), size, None),
            Err(Denial::Capacity)
        );
        registry.terminate(entries[0].id, 0).unwrap();
        registry.create("next".into(), size, None).unwrap();
    }

    #[test]
    fn ownership_lease_and_reconnect() {
        let a = Registry::default();
        let b = Registry::default();
        let s = a
            .create("layout".to_string(), Size { w: 320, h: 240 }, None)
            .unwrap();
        assert_eq!(b.get(s.id), Err(Denial::Unavailable));
        assert_eq!(b.terminate(s.id, 0), Err(Denial::Unavailable));
        let first = a.attach(s.id).unwrap();
        assert_eq!(a.attach(s.id).err(), Some(Denial::Busy));
        assert_eq!(a.terminate(s.id, 1), Err(Denial::Busy));
        drop(first);
        let second = a.attach(s.id).unwrap();
        assert_eq!(second.info.epoch, 2);
        assert_eq!(a.terminate(s.id, 1), Err(Denial::Stale));
        drop(second);
        assert_eq!(a.terminate(s.id, 1), Err(Denial::Stale));
        a.terminate(s.id, 2).unwrap();
        assert!(a.list().is_empty());
    }
}
