//! Sizes measured earlier, so that a lease call rarely has to measure.
//!
//! Cleanup and `space list` write the totals, and a release takes its folder
//! out of them. A lease call only reads them, so its own measurement cannot
//! hide later growth.

use crate::store::write_atomic;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, path::Path};

const FILE: &str = "usage.json";
const VERSION: u32 = 1;
/// A total younger than this is used instead of measuring.
pub const FRESH: u64 = 2 * 3600;
/// Cleanup measures a place with a limit again after this.
pub const REFRESH: u64 = 3600;
/// The key of the sublet folder.
pub const LOCAL_KEY: &str = "local";
/// A lease's size older than this is dropped.
const LEASE_STALE: u64 = 86_400;
/// How long Time Machine's local snapshots can keep deleted files.
pub const PINNED: u64 = 86_400;

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    version: u32,
    /// By space ID, or `local`.
    #[serde(default)]
    places: BTreeMap<String, Size>,
    /// By lease ID.
    #[serde(default)]
    leases: BTreeMap<String, Size>,
    /// What cleanup deleted in the sublet folder that free space may not show
    /// yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    freed: Option<Freed>,
}

/// Bytes deleted in the sublet folder, and the free space when they were
/// counted.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Freed {
    pub bytes: u64,
    pub free: u64,
    pub at: u64,
}

impl Freed {
    /// The bytes that free space does not show yet: those beyond what it
    /// rose by since. None once snapshots no longer hold them.
    pub fn pending(&self, free: u64, now: u64) -> u64 {
        if now.saturating_sub(self.at) >= PINNED {
            return 0;
        }
        self.bytes.saturating_sub(free.saturating_sub(self.free))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Size {
    bytes: u64,
    at: u64,
}

/// The file, or an empty one when it is missing or cannot be read.
fn read(root: &Path) -> File {
    fs::read(root.join(FILE))
        .ok()
        .and_then(|text| serde_json::from_slice::<File>(&text).ok())
        .filter(|file| file.version == VERSION)
        .unwrap_or_default()
}

/// The total of a place, if it was measured less than `FRESH` ago.
pub fn place(root: &Path, key: &str, now: u64) -> Option<u64> {
    let size = read(root).places.get(key).copied()?;
    (now.saturating_sub(size.at) < FRESH).then_some(size.bytes)
}

/// How long ago a place was measured.
pub fn place_age(root: &Path, key: &str, now: u64) -> Option<u64> {
    let size = read(root).places.get(key).copied()?;
    Some(now.saturating_sub(size.at))
}

/// The size of a lease, if it was measured less than `FRESH` ago.
pub fn lease(root: &Path, id: &str, now: u64) -> Option<u64> {
    let size = read(root).leases.get(id).copied()?;
    (now.saturating_sub(size.at) < FRESH).then_some(size.bytes)
}

/// What cleanup last deleted in the sublet folder.
pub fn freed(root: &Path) -> Option<Freed> {
    read(root).freed
}

/// Replaces what cleanup deleted in the sublet folder.
pub fn record_freed(root: &Path, freed: Option<Freed>) {
    let mut file = read(root);
    if file.freed == freed {
        return;
    }
    file.version = VERSION;
    file.freed = freed;
    if let Err(e) = save(root, &file) {
        warn!("sublet: could not save sizes: {e:#}");
    }
}

/// Takes a deleted folder out of the total of its place, so that the place
/// does not stay full until it is measured again.
pub fn forget(root: &Path, key: &str, id: &str, bytes: u64) {
    let mut file = read(root);
    let had = file.leases.remove(id).is_some();
    let place = file.places.get_mut(key);
    if !had && place.is_none() {
        return;
    }
    if let Some(place) = place {
        place.bytes = place.bytes.saturating_sub(bytes);
    }
    if let Err(e) = save(root, &file) {
        warn!("sublet: could not save sizes: {e:#}");
    }
}

/// Saves totals of places and sizes of leases, by key.
pub fn record(root: &Path, places: &[(String, u64)], leases: &[(String, u64)], now: u64) {
    if let Err(e) = write(root, places, leases, now) {
        warn!("sublet: could not save sizes: {e:#}");
    }
}

fn write(root: &Path, places: &[(String, u64)], leases: &[(String, u64)], now: u64) -> Result<()> {
    let mut file = read(root);
    file.version = VERSION;
    let size = |bytes| Size { bytes, at: now };
    for (key, bytes) in places {
        file.places.insert(key.clone(), size(*bytes));
    }
    for (key, bytes) in leases {
        file.leases.insert(key.clone(), size(*bytes));
    }
    file.leases
        .retain(|_, size| now.saturating_sub(size.at) < LEASE_STALE);
    save(root, &file)
}

fn save(root: &Path, file: &File) -> Result<()> {
    write_atomic(&root.join(FILE), &serde_json::to_vec_pretty(file)?, 0o600)
        .with_context(|| format!("write {FILE}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn totals_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        record(root, &[("s1".into(), 10), (LOCAL_KEY.into(), 20)], &[], 100);
        record(root, &[("s2".into(), 30)], &[("l1".into(), 5)], 200);
        assert_eq!(place(root, "s1", 200), Some(10));
        assert_eq!(place(root, LOCAL_KEY, 200), Some(20));
        assert_eq!(place(root, "s2", 200), Some(30));
        assert_eq!(place(root, "s3", 200), None);
        assert_eq!(place_age(root, "s1", 250), Some(150));
        assert_eq!(read(root).leases["l1"], Size { bytes: 5, at: 200 });
        assert_eq!(lease(root, "l1", 200 + FRESH - 1), Some(5));
        assert_eq!(lease(root, "l1", 200 + FRESH), None);
        assert_eq!(lease(root, "l2", 200), None);
        let meta = fs::metadata(root.join(FILE)).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    }

    #[test]
    fn an_old_total_is_not_used() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        record(root, &[("s1".into(), 10)], &[], 100);
        assert_eq!(place(root, "s1", 100 + FRESH - 1), Some(10));
        assert_eq!(place(root, "s1", 100 + FRESH), None);
        assert_eq!(place_age(root, "s1", 100 + FRESH), Some(FRESH));
    }

    #[test]
    fn old_lease_sizes_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        record(root, &[], &[("old".into(), 1)], 100);
        record(root, &[], &[("new".into(), 2)], 100 + LEASE_STALE);
        let leases = read(root).leases;
        assert_eq!(leases.keys().collect::<Vec<_>>(), ["new"]);
    }

    #[test]
    fn freed_bytes_count_until_free_space_shows_them() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(freed(root), None);
        let saved = Freed {
            bytes: 30,
            free: 100,
            at: 1000,
        };
        record_freed(root, Some(saved));
        let found = freed(root).unwrap();
        assert_eq!(found, saved);
        // Snapshots still hold them.
        assert_eq!(found.pending(100, 1000), 30);
        assert_eq!(found.pending(80, 1000), 30);
        // Free space rose by part of them, then by all.
        assert_eq!(found.pending(110, 1000), 20);
        assert_eq!(found.pending(140, 1000), 0);
        assert_eq!(found.pending(100, 1000 + PINNED), 0);
        // Other totals are kept.
        record(root, &[("s1".into(), 10)], &[], 1000);
        assert_eq!(freed(root), Some(saved));
        record_freed(root, None);
        assert_eq!(freed(root), None);
        assert_eq!(place(root, "s1", 1000), Some(10));
    }

    #[test]
    fn a_deleted_folder_leaves_the_total() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        forget(root, "s1", "l1", 5);
        assert!(!root.join(FILE).exists());
        record(root, &[("s1".into(), 10)], &[("l1".into(), 4)], 100);
        forget(root, "s1", "l1", 4);
        assert_eq!(place(root, "s1", 100), Some(6));
        assert_eq!(place_age(root, "s1", 100), Some(0));
        assert_eq!(lease(root, "l1", 100), None);
        forget(root, "s1", "l2", 100);
        assert_eq!(place(root, "s1", 100), Some(0));
    }

    #[test]
    fn an_unreadable_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join(FILE), "{").unwrap();
        assert_eq!(place(root, "s1", 100), None);
        let other = r#"{"version":2,"places":{"s1":{"bytes":1,"at":100}}}"#;
        fs::write(root.join(FILE), other).unwrap();
        assert_eq!(place(root, "s1", 100), None);
        // It is replaced on the next write.
        record(root, &[("s1".into(), 7)], &[], 100);
        assert_eq!(place(root, "s1", 100), Some(7));
    }
}
