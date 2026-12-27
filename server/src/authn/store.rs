//! Authorized client certificate storage (`0700`/`0600` user dir and
//! `02750`/`0640` shared node-readable dir), device listing/revocation, and
//! lock-free in-memory `CertIndex` for TLS handshakes (zero `flock`, `getent`,
//! `id`, or NFS `std::fs` inside `DynamicClientVerifier`'s callback).
use super::{ensure_private_dir_chain, write_atomic_0600};
use anyhow::{Context, Result, ensure};
use serde::Serialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, DirBuilder},
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};
use xb_protocol::control::{DeviceEntry, DevicePair, MAX_CERT_DER, MAX_DEVICES};
use xb_transport::cert::{encode_pem_cert, fingerprint_sha256, parse_pem_cert};

/// In-memory TLS client certificate index queried inside `DynamicClientVerifier`.
/// Lookups perform ONLY a `BTreeMap::get` in RAM — zero filesystem, `flock`,
/// or NSS subprocess calls on the TLS handshake path.
#[derive(Debug, Clone)]
pub struct CertIndex<T> {
    by_der: BTreeMap<Vec<u8>, (String, T)>,
}

impl<T> Default for CertIndex<T> {
    fn default() -> Self {
        Self {
            by_der: BTreeMap::new(),
        }
    }
}

impl<T: Clone> CertIndex<T> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Pure in-memory lookup by exact leaf certificate DER bytes.
    pub fn lookup(&self, der: &[u8]) -> Option<T> {
        self.by_der.get(der).map(|(_, id)| id.clone())
    }

    pub fn insert(&mut self, der: Vec<u8>, fingerprint: String, identity: T) {
        self.by_der.insert(der, (fingerprint, identity));
    }

    pub fn remove_by_fingerprint(&mut self, needle: &str) -> usize {
        let before = self.by_der.len();
        self.by_der
            .retain(|_, (fp, _)| !fingerprint_matches(fp, needle));
        before - self.by_der.len()
    }

    pub fn remove_fingerprints(&mut self, fps: &BTreeSet<String>) -> usize {
        if fps.is_empty() {
            return 0;
        }
        let before = self.by_der.len();
        self.by_der.retain(|_, (fp, _)| !fps.contains(fp));
        before - self.by_der.len()
    }

    pub fn replace_all(&mut self, entries: BTreeMap<Vec<u8>, (String, T)>) {
        self.by_der = entries;
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.by_der.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.by_der.is_empty()
    }
}

#[derive(Clone, Default)]
pub struct AuthorizedCertCache {
    dirs: Arc<Mutex<BTreeMap<PathBuf, CachedDir>>>,
}

struct CachedDir {
    mtime: Option<SystemTime>,
    certs: BTreeSet<Vec<u8>>,
}

impl AuthorizedCertCache {
    pub fn contains_in_dir(
        &self,
        dir: &Path,
        expected_owner: Option<u32>,
        cert_der: &[u8],
    ) -> bool {
        let Ok(meta) = fs::symlink_metadata(dir) else {
            return false;
        };
        if !meta.is_dir() || meta.mode() & 0o022 != 0 {
            return false;
        }
        if let Some(owner) = expected_owner
            && meta.uid() != owner
            && meta.uid() != 0
        {
            return false;
        }
        let mtime = meta.modified().ok();
        let mut cache = self.dirs.lock().unwrap();
        if let Some(entry) = cache.get(dir)
            && mtime.is_some()
            && entry.mtime == mtime
        {
            return entry.certs.contains(cert_der);
        }
        let certs = scan_dir_certs(dir, expected_owner);
        let found = certs.contains(cert_der);
        cache.insert(dir.to_path_buf(), CachedDir { mtime, certs });
        found
    }

    pub fn list_dir_certs(&self, dir: &Path, expected_owner: Option<u32>) -> BTreeSet<Vec<u8>> {
        let Ok(meta) = fs::symlink_metadata(dir) else {
            return BTreeSet::new();
        };
        if !meta.is_dir() || meta.mode() & 0o022 != 0 {
            return BTreeSet::new();
        }
        if let Some(owner) = expected_owner
            && meta.uid() != owner
            && meta.uid() != 0
        {
            return BTreeSet::new();
        }
        let mtime = meta.modified().ok();
        let mut cache = self.dirs.lock().unwrap();
        if let Some(entry) = cache.get(dir)
            && mtime.is_some()
            && entry.mtime == mtime
        {
            return entry.certs.clone();
        }
        let certs = scan_dir_certs(dir, expected_owner);
        cache.insert(
            dir.to_path_buf(),
            CachedDir {
                mtime,
                certs: certs.clone(),
            },
        );
        certs
    }

    pub fn invalidate(&self, dir: &Path) {
        self.dirs.lock().unwrap().remove(dir);
    }
}

pub fn scan_dir_certs(dir: &Path, expected_owner: Option<u32>) -> BTreeSet<Vec<u8>> {
    let mut set = BTreeSet::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return set;
    };
    for entry in entries.flatten().take(128) {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("pem") {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() > 8192 || meta.mode() & 0o022 != 0 {
            continue;
        }
        if let Some(owner) = expected_owner
            && meta.uid() != owner
            && meta.uid() != 0
        {
            continue;
        }
        if let Ok(bytes) = fs::read(&path)
            && let Ok(der) = parse_pem_cert(&bytes)
        {
            set.insert(der);
        }
    }
    set
}

#[derive(Debug, Clone, Serialize)]
pub struct PairedDeviceRecord {
    pub file: String,
    pub fingerprint: String,
}

fn format_paired_filename(pair: &DevicePair, fp: &str) -> String {
    let short_fp = &fp["sha256:".len().."sha256:".len() + 12];
    let clean_label: String = pair
        .label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(24)
        .collect();
    let stem = if clean_label.is_empty() {
        "device"
    } else {
        &clean_label
    };
    format!("{stem}-{short_fp}.pem")
}

fn validate_and_encode_pair(pair: &DevicePair) -> Result<(String, String)> {
    ensure!(
        (64..=MAX_CERT_DER).contains(&pair.cert_der.len()) && pair.cert_der[0] == 0x30,
        "invalid DER client certificate"
    );
    let pem = encode_pem_cert(&pair.cert_der)?;
    let parsed = parse_pem_cert(pem.as_bytes())?;
    ensure!(parsed == pair.cert_der, "non-canonical certificate DER");
    let fp = fingerprint_sha256(&pair.cert_der);
    Ok((pem, fp))
}

pub fn save_paired_cert(dir: &Path, pair: &DevicePair) -> Result<String> {
    let (pem, fp) = validate_and_encode_pair(pair)?;
    ensure_private_dir_chain(dir)?;
    let filename = format_paired_filename(pair, &fp);
    write_atomic_0600(&dir.join(filename), pem.as_bytes())?;
    Ok(fp)
}

fn ensure_shared_dir(dir: &Path) -> Result<()> {
    if !dir.exists() {
        if let Some(parent) = dir.parent()
            && !parent.exists()
        {
            fs::create_dir_all(parent)?;
        }
        DirBuilder::new().mode(0o2750).create(dir)?;
        // Apply mode explicitly so process umask never strips group-read or setgid.
        fs::set_permissions(dir, fs::Permissions::from_mode(0o2750))?;
    }
    let m = fs::symlink_metadata(dir)?;
    ensure!(m.is_dir(), "{} must be a directory", dir.display());
    ensure!(
        m.mode() & 0o022 == 0,
        "{} must not be group/world-writable",
        dir.display()
    );
    if m.uid() == crate::uid() && (m.mode() & 0o7777) != 0o2750 {
        fs::set_permissions(dir, fs::Permissions::from_mode(0o2750))?;
    }
    Ok(())
}

/// Save a paired client certificate into a shared group-readable directory
/// (e.g. `/var/lib/xbridge-auth/<uid>`) preserving `02750` on the directory and
/// `0640` on `.pem` files so `xbridge-node` can read them without `chmod 0700`
/// clobbering access.
pub fn save_paired_cert_shared(dir: &Path, pair: &DevicePair) -> Result<String> {
    let (pem, fp) = validate_and_encode_pair(pair)?;
    let filename = format_paired_filename(pair, &fp);
    ensure_shared_dir(dir)?;
    super::write_atomic(&dir.join(filename), pem.as_bytes(), 0o640)?;
    Ok(fp)
}

/// Publish to both authorized directories or undo a newly created private
/// entry. Never revoke a pre-existing device on a failed re-registration.
pub fn save_device(dir: &Path, shared: Option<&Path>, pair: &DevicePair) -> Result<String> {
    let Some(shared) = shared else {
        return save_paired_cert(dir, pair);
    };
    let (pem, fp) = validate_and_encode_pair(pair)?;
    ensure_private_dir_chain(dir)?;
    ensure_shared_dir(shared)?;
    let private = dir.join(format_paired_filename(pair, &fp));
    let existed = private.try_exists()?;
    write_atomic_0600(&private, pem.as_bytes())?;
    if let Err(e) = save_paired_cert_shared(shared, pair) {
        if !existed {
            fs::remove_file(&private).context("rolling back device registration")?;
        }
        return Err(e);
    }
    Ok(fp)
}

pub fn label_from_paired_filename(filename: &str) -> String {
    let stem = filename.strip_suffix(".pem").unwrap_or(filename);
    match stem.rsplit_once('-') {
        Some((label, suffix))
            if suffix.len() == 12 && suffix.bytes().all(|b| b.is_ascii_hexdigit()) =>
        {
            label.to_owned()
        }
        _ => stem.to_owned(),
    }
}

pub fn list_paired_devices(dir: &Path) -> Result<Vec<PairedDeviceRecord>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("pem") {
            continue;
        }
        if let Ok(bytes) = fs::read(&path)
            && let Ok(der) = parse_pem_cert(&bytes)
        {
            out.push(PairedDeviceRecord {
                file: entry.file_name().to_string_lossy().into_owned(),
                fingerprint: fingerprint_sha256(&der),
            });
        }
    }
    out.sort_by(|a, b| a.file.cmp(&b.file));
    Ok(out)
}

pub fn list_paired_device_entries(
    primary_dir: &Path,
    extra_dir: Option<&Path>,
) -> Result<Vec<DeviceEntry>> {
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for dir in [Some(primary_dir), extra_dir].into_iter().flatten() {
        let Ok(records) = list_paired_devices(dir) else {
            continue;
        };
        for rec in records {
            if seen.insert(rec.fingerprint.clone()) {
                let label = label_from_paired_filename(&rec.file)
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(64)
                    .collect();
                out.push(DeviceEntry {
                    fingerprint: rec.fingerprint,
                    label,
                });
                if out.len() >= MAX_DEVICES {
                    return Ok(out);
                }
            }
        }
    }
    Ok(out)
}

pub fn revoke_paired_device(dir: &Path, target: &str) -> Result<BTreeSet<String>> {
    let needle = target.trim();
    ensure!(
        !needle.is_empty(),
        "device name or fingerprint prefix required"
    );
    let mut removed = BTreeSet::new();
    if !dir.exists() {
        return Ok(removed);
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("pem") {
            continue;
        }
        let fname = entry.file_name().to_string_lossy().into_owned();
        let cert_fp = fs::read(&path)
            .ok()
            .and_then(|b| parse_pem_cert(&b).ok())
            .map(|der| fingerprint_sha256(&der));
        let fp_match = cert_fp
            .as_ref()
            .is_some_and(|fp| fingerprint_matches(fp, needle));
        if fname == needle || fname.trim_end_matches(".pem") == needle || fp_match {
            fs::remove_file(&path)?;
            removed.insert(cert_fp.unwrap_or(fname));
        }
    }
    Ok(removed)
}

pub fn fingerprint_matches(fp: &str, needle: &str) -> bool {
    if fp.eq_ignore_ascii_case(needle) {
        return true;
    }
    let hex_needle = needle
        .strip_prefix("sha256:")
        .or_else(|| needle.strip_prefix("SHA256:"))
        .unwrap_or(needle);
    hex_needle.len() >= 8
        && hex_needle.bytes().all(|b| b.is_ascii_hexdigit())
        && fp
            .strip_prefix("sha256:")
            .is_some_and(|hex| hex.starts_with(&hex_needle.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use xb_transport::cert::generate_client_identity;

    #[test]
    fn cert_index_is_pure_in_memory_and_supports_fingerprint_revocation() -> Result<()> {
        let dev1 = generate_client_identity("laptop-a", 30)?;
        let dev2 = generate_client_identity("laptop-b", 30)?;
        let mut idx = CertIndex::new();
        assert!(idx.is_empty());
        idx.insert(dev1.cert_der.clone(), dev1.fingerprint.clone(), "alice");
        idx.insert(dev2.cert_der.clone(), dev2.fingerprint.clone(), "bob");
        assert_eq!(idx.len(), 2);
        assert_eq!(idx.lookup(&dev1.cert_der), Some("alice"));
        assert_eq!(idx.lookup(&dev2.cert_der), Some("bob"));
        assert_eq!(idx.lookup(&[0x30, 0x00]), None);

        assert_eq!(idx.remove_by_fingerprint(&dev1.fingerprint[..16]), 1);
        assert_eq!(idx.lookup(&dev1.cert_der), None);
        assert_eq!(idx.lookup(&dev2.cert_der), Some("bob"));

        idx.remove_fingerprints(&BTreeSet::from([dev2.fingerprint.clone()]));
        assert!(idx.is_empty());
        Ok(())
    }

    #[test]
    fn shared_store_failure_preserves_only_preexisting_pairs() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("xb-pair-rollback-{}", getrandom::u64().unwrap()));
        DirBuilder::new().mode(0o700).create(&root)?;
        let shared = root.join("shared");
        let private = root.join("private");
        ensure_shared_dir(&shared)?;
        let dev = generate_client_identity("temporary", 30)?;
        let pair = DevicePair {
            label: "temporary".into(),
            cert_der: dev.cert_der,
        };
        // Simulate failure in the second rename after the private PEM is written.
        fs::create_dir(shared.join(format_paired_filename(&pair, &dev.fingerprint)))?;
        assert!(save_device(&private, Some(&shared), &pair).is_err());
        assert!(list_paired_devices(&private)?.is_empty());
        save_paired_cert(&private, &pair)?;
        assert!(save_device(&private, Some(&shared), &pair).is_err());
        assert_eq!(
            list_paired_devices(&private)?[0].fingerprint,
            dev.fingerprint
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn save_paired_cert_shared_preserves_02750_dir_and_0640_pem_modes() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("xb-shared-auth-{}", getrandom::u64().unwrap_or(51)));
        DirBuilder::new().mode(0o700).create(&root)?;
        let shared = root.join("1001");
        let dev = generate_client_identity("win11-eda", 90)?;

        let fp = save_paired_cert_shared(
            &shared,
            &DevicePair {
                label: "win11-eda".into(),
                cert_der: dev.cert_der.clone(),
            },
        )?;
        assert_eq!(fp, dev.fingerprint);

        let dir_mode = fs::symlink_metadata(&shared)?.mode() & 0o7777;
        assert_eq!(
            dir_mode, 0o2750,
            "shared auth dir must preserve setgid 02750, got {dir_mode:o}"
        );
        let entries: Vec<_> = fs::read_dir(&shared)?.collect::<std::io::Result<_>>()?;
        assert_eq!(entries.len(), 1);
        let file_mode = fs::symlink_metadata(entries[0].path())?.mode() & 0o7777;
        assert_eq!(
            file_mode, 0o640,
            "shared auth .pem must preserve 0640, got {file_mode:o}"
        );

        // AuthorizedCertCache must accept 02750 dir and 0640 files.
        let cache = AuthorizedCertCache::default();
        assert!(cache.contains_in_dir(&shared, Some(crate::uid()), &dev.cert_der));

        // Saving a second cert must NOT clobber 02750 back to 0700.
        let dev2 = generate_client_identity("macbook", 90)?;
        let fp2 = save_paired_cert_shared(
            &shared,
            &DevicePair {
                label: "macbook".into(),
                cert_der: dev2.cert_der.clone(),
            },
        )?;
        assert_eq!(fs::symlink_metadata(&shared)?.mode() & 0o7777, 0o2750);
        let list = list_paired_device_entries(&shared, None)?;
        assert_eq!(list.len(), 2);
        assert!(
            list.iter()
                .any(|e| e.fingerprint == fp && e.label == "win11-eda")
        );
        assert!(
            list.iter()
                .any(|e| e.fingerprint == fp2 && e.label == "macbook")
        );

        assert_eq!(revoke_paired_device(&shared, &fp[..16])?.len(), 1);
        assert_eq!(list_paired_device_entries(&shared, None)?.len(), 1);

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn save_paired_cert_private_and_revocation_work() -> Result<()> {
        let root = std::env::temp_dir().join(format!("xb-auth-{}", getrandom::u64().unwrap_or(9)));
        DirBuilder::new().mode(0o700).create(&root)?;
        let auth_dir = root.join("authorized_clients");
        let cache = AuthorizedCertCache::default();
        let dev = generate_client_identity("win11-workstation", 90)?;
        assert!(!cache.contains_in_dir(&auth_dir, Some(crate::uid()), &dev.cert_der));
        let fp = save_paired_cert(
            &auth_dir,
            &DevicePair {
                label: "win11-workstation".into(),
                cert_der: dev.cert_der.clone(),
            },
        )?;
        assert_eq!(fp, dev.fingerprint);
        assert_eq!(fs::symlink_metadata(&auth_dir)?.mode() & 0o777, 0o700);
        cache.invalidate(&auth_dir);
        assert!(cache.contains_in_dir(&auth_dir, Some(crate::uid()), &dev.cert_der));
        assert_eq!(list_paired_devices(&auth_dir)?.len(), 1);
        assert_eq!(revoke_paired_device(&auth_dir, &fp[..16])?.len(), 1);
        cache.invalidate(&auth_dir);
        assert!(!cache.contains_in_dir(&auth_dir, Some(crate::uid()), &dev.cert_der));
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }
}
