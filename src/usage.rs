//! Sizes measured earlier, so that a lease call rarely has to measure.
//!
//! Cleanup and `space list` write the totals. A lease call only reads them,
//! so its own measurement cannot hide later growth.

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
    write_atomic(&root.join(FILE), &serde_json::to_vec_pretty(&file)?, 0o600)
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
