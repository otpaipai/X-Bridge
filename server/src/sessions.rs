use crate::display::{Display, Launch};
use std::{
    collections::BTreeMap,
    fs,
    path::PathBuf,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU8, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use xb_capture::{Capture, RESET, layers::Underlay, metrics::Coverage};
use xb_protocol::{
    Frame, Op, ROOT, Size, Stamp,
    control::{Channel, Denial, Id, Info, MAX_SESSIONS, ShadowAccess, Ticket},
    live::{AssistEntry, AssistNotice, CursorShape, Input, MAX_ASSISTANTS},
};
use xb_raster::Desktop;

type Result<T> = std::result::Result<T, Denial>;

/// A registry belongs to exactly one OS identity. Gateways authenticate that
/// identity before interacting with the registry.
#[derive(Clone)]
pub struct Registry {
    entries: Arc<Mutex<BTreeMap<Id, Entry>>>,
    capacity: Arc<Semaphore>,
    next_viewer: Arc<AtomicU64>,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            entries: Arc::default(),
            capacity: Arc::new(Semaphore::new(MAX_SESSIONS)),
            next_viewer: Arc::new(AtomicU64::new(1)),
        }
    }
}

pub type SharedDisplay = Arc<Mutex<Display>>;

struct ProfileCleanup(Option<PathBuf>);

impl Drop for ProfileCleanup {
    fn drop(&mut self) {
        let Some(dir) = &self.0 else {
            return;
        };
        for attempt in 0..5 {
            if fs::remove_dir_all(dir).is_ok() || fs::symlink_metadata(dir).is_err() {
                break;
            }
            if attempt < 4 {
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

struct Entry {
    info: Info,
    primary_busy: bool,
    shadows: BTreeMap<u64, ShadowSlot>,
    hub: Arc<MirrorHub>,
    // Field order guarantees `Display` drops (stopping desktop & Xvfb processes)
    // before `_cleanup` removes `<profiles>/<id>` in `--real-home` mode.
    display: Option<SharedDisplay>,
    _cleanup: ProfileCleanup,
    grant: Option<Grant>,
    _permit: OwnedSemaphorePermit,
}

struct ShadowSlot {
    name: String,
    access: Arc<AtomicU8>,
    is_admin: bool,
    alive: watch::Sender<bool>,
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

/// Coordinates 0-overhead direct capture when 1 viewer is attached, and
/// lossless canonical `Desktop` mirroring when 2+ co-viewers (`Mode 1` Shadow)
/// are attached at independent network rates.
pub struct MirrorHub {
    viewers: AtomicU8,
    mirror: Mutex<MirrorState>,
    assist_tx: watch::Sender<Vec<(u64, AssistEntry)>>,
    assist_rx: watch::Receiver<Vec<(u64, AssistEntry)>>,
}

struct MirrorState {
    active: bool,
    force_single_reset: bool,
    desktop: Option<Desktop>,
    layer: Option<Underlay>,
    sequence: u64,
    generation: u64,
    size: Size,
    cursor: Option<CursorShape>,
    last_sample: Option<Instant>,
}

impl Default for MirrorState {
    fn default() -> Self {
        Self {
            active: false,
            force_single_reset: false,
            desktop: None,
            layer: None,
            sequence: 0,
            generation: 0,
            size: Size { w: 0, h: 0 },
            cursor: None,
            last_sample: None,
        }
    }
}

impl Default for MirrorHub {
    fn default() -> Self {
        let (assist_tx, assist_rx) = watch::channel(Vec::new());
        Self {
            viewers: AtomicU8::new(0),
            mirror: Mutex::new(MirrorState::default()),
            assist_tx,
            assist_rx,
        }
    }
}

pub struct SampledCapture {
    pub capture: Capture,
    pub reference: Option<Vec<u8>>,
    pub cursor: Option<CursorShape>,
    pub mirror_gen: u64,
    pub from_mirror: bool,
}

impl MirrorHub {
    pub fn total_viewers(&self) -> u8 {
        self.viewers.load(Ordering::Acquire)
    }

    pub fn subscribe_assist(&self) -> watch::Receiver<Vec<(u64, AssistEntry)>> {
        self.assist_rx.clone()
    }

    pub fn assist_for(&self, exclude_shadow_id: Option<u64>) -> AssistNotice {
        let raw = self.assist_rx.borrow();
        let viewers = raw
            .iter()
            .filter(|(vid, _)| Some(*vid) != exclude_shadow_id)
            .map(|(_, entry)| entry.clone())
            .collect();
        AssistNotice { viewers }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn sample(
        &self,
        device: &mut Display,
        allows_input: bool,
        previous: Stamp,
        resized: bool,
        events: &[Input],
        arm: bool,
        last_mirror_gen: u64,
        last_viewer_size: Option<Size>,
        force_mirror_reset: bool,
    ) -> anyhow::Result<SampledCapture> {
        let effective_events: &[Input] = if allows_input { events } else { &[] };
        let viewers = self.total_viewers();
        if viewers <= 1 {
            let force_reset = {
                let mut m = self.mirror.lock().unwrap();
                if m.active {
                    m.active = false;
                    m.desktop = None;
                    m.layer = None;
                    m.force_single_reset = true;
                }
                std::mem::take(&mut m.force_single_reset)
            };
            let size_changed = last_viewer_size.is_some_and(|s| s != device.current_size());
            let reset = previous.frame == 0 || resized || force_reset || size_changed;
            let (capture, reference) =
                device.update(previous.epoch, reset, effective_events, arm)?;
            let cursor = device.cursor(previous.frame == 0 || force_reset || size_changed)?;
            return Ok(SampledCapture {
                capture,
                reference,
                cursor,
                mirror_gen: 0,
                from_mirror: false,
            });
        }

        if !effective_events.is_empty() {
            device.input(effective_events)?;
        }
        let mut m = self.mirror.lock().unwrap();
        let need_full =
            !m.active || m.desktop.is_none() || resized || m.size != device.current_size();
        if need_full {
            let (mut cap, _) = device.update(1, true, &[], arm)?;
            m.layer = cap.scene.is_some().then(Underlay::default);
            if let Some(u) = &mut m.layer {
                u.plan(&mut cap.frame, cap.scene)?;
            }
            m.sequence = 1;
            cap.frame.base = 0;
            cap.frame.stamp = Stamp { epoch: 1, frame: 1 };
            let mut desk = Desktop::new(1)?;
            desk.apply(&cap.frame)?;
            if let Some(cur) = device.cursor(true)? {
                m.cursor = Some(cur);
            }
            m.size = cap.frame.size;
            m.desktop = Some(desk);
            m.active = true;
            m.generation = m.generation.wrapping_add(1).max(1);
            m.last_sample = Some(Instant::now());
        } else if !effective_events.is_empty()
            || m.last_sample
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(4))
        {
            let (mut cap, _) = device.update(1, false, &[], arm)?;
            if !cap.frame.ops.is_empty() {
                if cap.frame.base == 0 {
                    m.layer = cap.scene.is_some().then(Underlay::default);
                } else {
                    cap.frame.base = m.sequence;
                }
                if let Some(u) = &mut m.layer {
                    u.plan(&mut cap.frame, cap.scene)?;
                }
                m.sequence = m.sequence.saturating_add(1);
                cap.frame.stamp = Stamp {
                    epoch: 1,
                    frame: m.sequence,
                };
                m.desktop.as_mut().unwrap().apply(&cap.frame)?;
                m.size = cap.frame.size;
                m.generation = m.generation.wrapping_add(1).max(1);
            }
            if let Some(cur) = device.cursor(false)? {
                m.cursor = Some(cur);
            }
            m.last_sample = Some(Instant::now());
        }

        let current_gen = m.generation;
        let cursor = m.cursor.clone();
        let size_changed = last_viewer_size.is_some_and(|s| s != m.size);
        let reset_viewer = previous.frame == 0 || resized || force_mirror_reset || size_changed;
        if !reset_viewer && last_mirror_gen == current_gen {
            let empty = Capture {
                coverage: Coverage::default(),
                metrics: None,
                flags: 0,
                dirty: 0,
                read: 0,
                moved: 0,
                move_groups: 0,
                frame: Frame {
                    stamp: Stamp {
                        epoch: previous.epoch,
                        frame: previous.frame,
                    },
                    base: previous.frame,
                    size: m.size,
                    ops: Vec::new(),
                },
                scene: None,
                redirected_subtrees: 0,
                stopped_after: 0,
            };
            return Ok(SampledCapture {
                capture: empty,
                reference: None,
                cursor,
                mirror_gen: current_gen,
                from_mirror: true,
            });
        }

        let (size, bgra) = m
            .desktop
            .as_ref()
            .and_then(Desktop::image)
            .ok_or_else(|| anyhow::anyhow!("mirror baseline missing"))?;
        let flags = if reset_viewer { RESET } else { 0 };
        let base = if reset_viewer { 0 } else { previous.frame };
        let next_frame = previous.frame.saturating_add(1);
        let synth = Capture {
            coverage: Coverage::default(),
            metrics: None,
            flags,
            dirty: size.pixels()?,
            read: bgra.len(),
            moved: 0,
            move_groups: 0,
            frame: Frame {
                stamp: Stamp {
                    epoch: previous.epoch,
                    frame: next_frame,
                },
                base,
                size,
                ops: vec![Op::Patch {
                    dst: ROOT,
                    rect: size.full(),
                    bgra: bgra.to_vec(),
                }],
            },
            scene: None,
            redirected_subtrees: 0,
            stopped_after: 0,
        };
        Ok(SampledCapture {
            capture: synth,
            reference: None,
            cursor,
            mirror_gen: current_gen,
            from_mirror: true,
        })
    }
}

fn sync_entry_assist(entry: &mut Entry) {
    entry.info.busy = entry.primary_busy || !entry.shadows.is_empty();
    let total = (u8::from(entry.primary_busy)).saturating_add(entry.shadows.len() as u8);
    entry.hub.viewers.store(total, Ordering::Release);
    let mut list = Vec::with_capacity(entry.shadows.len());
    let mut x11_labels = Vec::with_capacity(entry.shadows.len());
    for (&vid, slot) in &entry.shadows {
        let access = match slot.access.load(Ordering::Acquire) {
            2 => ShadowAccess::SharedInput,
            _ => ShadowAccess::ViewOnly,
        };
        let mode_str = match access {
            ShadowAccess::ViewOnly => "view-only",
            ShadowAccess::SharedInput => "shared-input",
        };
        x11_labels.push(format!("{} ({mode_str})", slot.name));
        list.push((
            vid,
            AssistEntry {
                name: slot.name.clone(),
                access,
                is_admin: slot.is_admin,
            },
        ));
    }
    entry.hub.assist_tx.send_replace(list);
    if let Some(display) = &entry.display
        && let Ok(mut d) = display.try_lock()
    {
        d.set_assistants_property(&x11_labels.join(", "));
    }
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

    pub fn list_with_viewers(&self) -> Vec<(Info, u8)> {
        self.entries
            .lock()
            .unwrap()
            .values()
            .map(|e| (e.info.clone(), e.hub.total_viewers()))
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

    pub fn create(&self, name: String, size: Size, live: Option<&Launch>) -> Result<Info> {
        self.create_with_profile(name, size, live, None)
    }

    pub fn create_with_profile(
        &self,
        name: String,
        size: Size,
        live: Option<&Launch>,
        profile: Option<&str>,
    ) -> Result<Info> {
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
        let (display, cleanup_dir) = match live {
            None => {
                if let Some(pid) = profile.map(str::trim)
                    && !pid.is_empty()
                    && pid != "auto"
                {
                    return Err(Denial::Unavailable);
                }
                (None, None)
            }
            Some(cfg) => {
                xb_protocol::control::desktop_size(size).map_err(|_| Denial::Geometry)?;
                if size.w > cfg.capacity.w || size.h > cfg.capacity.h {
                    return Err(Denial::Geometry);
                }
                let mut effective = cfg.with_profile(profile).map_err(|e| {
                    eprintln!("desktop profile unavailable: {e:#}");
                    Denial::Unavailable
                })?;
                effective.size = size;
                let cleanup = effective
                    .real_home
                    .is_some()
                    .then(|| effective.profiles.join(id.to_string()));
                let launched = match Display::launch(&effective, id) {
                    Ok(d) => d,
                    Err(e) => {
                        if let Some(dir) = &cleanup {
                            let _ = fs::remove_dir_all(dir);
                        }
                        eprintln!("desktop setup failed: {e:#}");
                        return Err(Denial::Unavailable);
                    }
                };
                (Some(Arc::new(Mutex::new(launched))), cleanup)
            }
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
                primary_busy: false,
                shadows: BTreeMap::new(),
                hub: Arc::new(MirrorHub::default()),
                display,
                _cleanup: ProfileCleanup(cleanup_dir),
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
        if entry.primary_busy {
            return Err(Denial::Busy);
        }
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).map_err(|_| Denial::Unavailable)?;
        entry.info.epoch = entry.info.epoch.checked_add(1).ok_or(Denial::Capacity)?;
        entry.primary_busy = true;
        sync_entry_assist(entry);
        let ticket = Ticket {
            id,
            epoch: entry.info.epoch,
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
            info: entry.info.clone(),
            hub: entry.hub.clone(),
            shadow_id: None,
            shadow_access: None,
        })
    }

    /// Mode 1 Co-viewing / Admin Shadow attachment: never kicks off the primary
    /// user or existing co-viewers, and enforces explicit `ViewOnly` / `SharedInput`.
    pub fn attach_shadow(
        &self,
        id: Id,
        access: ShadowAccess,
        assistant: String,
        is_admin: bool,
    ) -> Result<Lease> {
        let mut sessions = self.entries.lock().unwrap();
        let entry = sessions.get_mut(&id).ok_or(Denial::Unavailable)?;
        if !entry.info.live {
            return Err(Denial::Unavailable);
        }
        if entry.shadows.len() >= MAX_ASSISTANTS {
            return Err(Denial::Capacity);
        }
        if entry.info.epoch == 0 {
            entry.info.epoch = 1;
        }
        let viewer_id = self.next_viewer.fetch_add(1, Ordering::Relaxed);
        let label = if assistant.trim().is_empty() {
            "协同查看".to_owned()
        } else {
            assistant
        };
        let access_atom = Arc::new(AtomicU8::new(access as u8));
        let (alive, active) = watch::channel(true);
        entry.shadows.insert(
            viewer_id,
            ShadowSlot {
                name: label,
                access: access_atom.clone(),
                is_admin,
                alive,
            },
        );
        sync_entry_assist(entry);
        let mut dummy_key = [0u8; 32];
        let _ = getrandom::fill(&mut dummy_key);
        let info = entry.info.clone();
        Ok(Lease {
            registry: self.clone(),
            active,
            ticket: Ticket {
                id,
                epoch: info.epoch,
                key: dummy_key,
            },
            display: entry.display.clone(),
            info,
            hub: entry.hub.clone(),
            shadow_id: Some(viewer_id),
            shadow_access: Some(access_atom),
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
    pub hub: Arc<MirrorHub>,
    shadow_id: Option<u64>,
    shadow_access: Option<Arc<AtomicU8>>,
}

impl Lease {
    pub fn is_shadow(&self) -> bool {
        self.shadow_id.is_some()
    }

    pub fn shadow_id(&self) -> Option<u64> {
        self.shadow_id
    }

    pub fn allows_input(&self) -> bool {
        match &self.shadow_access {
            None => true,
            Some(a) => a.load(Ordering::Acquire) == ShadowAccess::SharedInput as u8,
        }
    }

    pub fn set_shadow_access(&self, access: ShadowAccess) -> Result<()> {
        let (Some(vid), Some(atom)) = (self.shadow_id, &self.shadow_access) else {
            return Err(Denial::Forbidden);
        };
        atom.store(access as u8, Ordering::Release);
        let mut sessions = self.registry.entries.lock().unwrap();
        let entry = sessions.get_mut(&self.info.id).ok_or(Denial::Unavailable)?;
        if !entry.shadows.contains_key(&vid) {
            return Err(Denial::Unavailable);
        }
        sync_entry_assist(entry);
        Ok(())
    }

    pub fn resized(&self, size: Size) -> Result<()> {
        if self.is_shadow() {
            return Err(Denial::Forbidden);
        }
        let mut sessions = self.registry.entries.lock().unwrap();
        let entry = sessions.get_mut(&self.info.id).ok_or(Denial::Unavailable)?;
        if !entry.primary_busy || entry.info.epoch != self.info.epoch {
            return Err(Denial::Stale);
        }
        entry.info.size = size;
        Ok(())
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if let Some(vid) = self.shadow_id {
            let mut still_any = true;
            let removed = {
                let mut entries = self.registry.entries.lock().unwrap();
                if let Some(entry) = entries.get_mut(&self.info.id) {
                    let slot = entry.shadows.remove(&vid);
                    sync_entry_assist(entry);
                    still_any = entry.info.busy;
                    slot
                } else {
                    None
                }
            };
            if let Some(slot) = removed {
                slot.alive.send_replace(false);
            }
            if !still_any
                && let Some(display) = &self.display
                && let Ok(mut d) = display.lock()
            {
                let _ = d.disconnect();
            }
            return;
        }

        // Primary lease drop: stop auxiliary streams first.
        let (grant, should_disconnect) = {
            let mut entries = self.registry.entries.lock().unwrap();
            if let Some(entry) = entries.get_mut(&self.info.id) {
                let grant = if entry.info.epoch == self.info.epoch {
                    entry.grant.take()
                } else {
                    None
                };
                if entry.info.epoch == self.info.epoch {
                    entry.primary_busy = false;
                    sync_entry_assist(entry);
                }
                (grant, !entry.info.busy)
            } else {
                (None, false)
            }
        };
        if let Some(grant) = grant {
            grant.alive.send_replace(false);
        }
        if should_disconnect
            && let Some(display) = &self.display
            && let Ok(mut d) = display.lock()
        {
            let _ = d.disconnect();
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

    #[test]
    fn mode1_shadow_coexists_with_primary_and_broadcasts_assist_notices() {
        let r = Registry::default();
        let s = r
            .create("cad".into(), Size { w: 1280, h: 720 }, None)
            .unwrap();
        // Trace-only non-live sessions reject shadow attach; simulate live flag for state test
        r.entries.lock().unwrap().get_mut(&s.id).unwrap().info.live = true;

        let primary = r.attach(s.id).unwrap();
        assert!(primary.allows_input());
        assert!(
            primary
                .hub
                .assist_for(primary.shadow_id())
                .viewers
                .is_empty()
        );

        let admin = r
            .attach_shadow(
                s.id,
                ShadowAccess::ViewOnly,
                "admin_wang (管理员)".into(),
                true,
            )
            .unwrap();
        assert!(admin.is_shadow());
        assert!(!admin.allows_input());
        assert_eq!(
            r.bind(&admin.ticket, Channel::Files).err(),
            Some(Denial::Unavailable)
        );
        assert_eq!(
            admin.resized(Size { w: 800, h: 600 }),
            Err(Denial::Forbidden)
        );
        assert_eq!(primary.hub.total_viewers(), 2);

        let notice = primary.hub.assist_for(primary.shadow_id());
        assert_eq!(notice.viewers.len(), 1);
        assert_eq!(notice.viewers[0].name, "admin_wang (管理员)");
        assert_eq!(notice.viewers[0].access, ShadowAccess::ViewOnly);
        assert!(notice.viewers[0].is_admin);

        // Toggle shadow to SharedInput at runtime
        admin.set_shadow_access(ShadowAccess::SharedInput).unwrap();
        assert!(admin.allows_input());
        assert_eq!(
            primary.hub.assist_for(primary.shadow_id()).viewers[0].access,
            ShadowAccess::SharedInput
        );

        // Primary disconnects while admin is still viewing -> owner can reclaim Primary!
        drop(primary);
        assert!(r.get(s.id).unwrap().busy);
        assert_eq!(r.terminate(s.id, 1), Err(Denial::Busy));
        let reclaimed = r.attach(s.id).unwrap();
        assert_eq!(reclaimed.hub.total_viewers(), 2);

        drop(admin);
        assert!(reclaimed.hub.assist_for(None).viewers.is_empty());
        assert_eq!(reclaimed.hub.total_viewers(), 1);
    }

    #[test]
    fn create_with_profile_and_real_home_profile_cleanup_preserve_symlink_targets() {
        let r = Registry::default();
        let sz = Size { w: 800, h: 600 };
        let auto_info = r
            .create_with_profile("auto-ok".into(), sz, None, Some("auto"))
            .unwrap();
        r.terminate(auto_info.id, 0).unwrap();
        assert_eq!(
            r.create_with_profile("nonlive-prof".into(), sz, None, Some("xterm")),
            Err(Denial::Unavailable)
        );

        let mut rnd = [0u8; 8];
        getrandom::fill(&mut rnd).unwrap();
        let hex: String = rnd.iter().map(|b| format!("{b:02x}")).collect();
        let base = std::env::temp_dir().join(format!("xb-sess-cleanup-{hex}"));
        let real_app = base.join("real-home/.config/my-app");
        let session_dir = base.join("profiles/0123456789abcdef0123456789abcdef");
        fs::create_dir_all(&real_app).unwrap();
        fs::write(real_app.join("precious.conf"), "keep=1\n").unwrap();
        fs::create_dir_all(session_dir.join(".config")).unwrap();
        std::os::unix::fs::symlink(&real_app, session_dir.join(".config/my-app")).unwrap();

        drop(ProfileCleanup(Some(session_dir.clone())));
        assert!(!session_dir.exists());
        assert_eq!(
            fs::read_to_string(real_app.join("precious.conf")).unwrap(),
            "keep=1\n"
        );
        let _ = fs::remove_dir_all(&base);
    }
}
