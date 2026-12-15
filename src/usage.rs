//! Sizes measured earlier, so that a lease call rarely has to measure.
//!
//! Cleanup and `space list` write the totals, and a release or a deletion by
//! cleanup takes its folder out of them. A lease call only reads them, so its own measurement cannot
//! hide later growth.
//!
//! A measurement can take a minute, and a folder may be deleted meanwhile.
//! So each deletion is numbered, and a measurement that began before the
//! last deletion in its place is not saved: it may still count that folder.

use crate::store::write_atomic;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File as LockFile, OpenOptions},
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

const FILE: &str = "usage.json";
/// Held while the file is read and written again, so that no change is lost.
const LOCK: &str = "usage.lock";
/// When cleanup last ran out of its longer time measuring a place, by key,
/// until a total of it is saved. Apart from `FILE`, because an older sublet
/// that still runs would not read that file with a new field, and would
/// save it empty.
const SLOW_FILE: &str = "slow-places.json";
const VERSION: u32 = 1;
/// The most deletions kept per list. Older ones only raise `dropped`.
const KEPT: usize = 256;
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
    /// What cleanup deleted in the sublet folder, or on a space on the
    /// internal disk, that free space may not show yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    freed: Option<Freed>,
    /// The same for each space on another disk, by space ID. Time Machine
    /// also keeps local snapshots of other APFS disks that it backs up.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    freed_spaces: BTreeMap<String, Freed>,
    /// The number of the last deletion.
    #[serde(default)]
    deletions: u64,
    /// The number of the last deletion in each place, by space ID or `local`.
    #[serde(default)]
    deleted_places: BTreeMap<String, u64>,
    /// The number of the deletion of each lease's folder, by lease ID.
    #[serde(default)]
    deleted_leases: BTreeMap<String, u64>,
    /// The highest number that was dropped from the lists to keep them short.
    #[serde(default)]
    dropped: u64,
}

/// Bytes deleted on a disk that free space may not show yet, and
/// the free space when they were last counted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Freed {
    pub free: u64,
    /// Oldest first.
    pub parts: Vec<Part>,
}

/// Bytes deleted by one run, and when.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Part {
    pub bytes: u64,
    pub at: u64,
}

impl Freed {
    /// The parts that snapshots may still hold.
    fn held(&self, now: u64) -> impl Iterator<Item = &Part> {
        self.parts
            .iter()
            .filter(move |part| now.saturating_sub(part.at) < PINNED)
    }

    /// The bytes that free space does not show yet: those beyond what it
    /// rose by since. Each part stops counting a day after its deletion.
    pub fn pending(&self, free: u64, now: u64) -> u64 {
        let held = self.held(now).map(|part| part.bytes).sum::<u64>();
        held.saturating_sub(free.saturating_sub(self.free))
    }

    /// What to save after a run at `free` and `now` that deleted `bytes`:
    /// what is still pending from `old`, counted from `free`, and `bytes` as
    /// a new part. The rise in free space is taken from the newest parts, so
    /// that what is left stops counting sooner. None when nothing is pending.
    pub fn next(old: Option<&Freed>, free: u64, now: u64, bytes: u64) -> Option<Freed> {
        let (mut parts, mut rise) = match old {
            Some(old) => (
                old.held(now).copied().collect::<Vec<_>>(),
                free.saturating_sub(old.free),
            ),
            None => (Vec::new(), 0),
        };
        for part in parts.iter_mut().rev() {
            let shown = part.bytes.min(rise);
            part.bytes -= shown;
            rise -= shown;
        }
        parts.retain(|part| part.bytes > 0);
        if bytes > 0 {
            parts.push(Part { bytes, at: now });
        }
        (!parts.is_empty()).then_some(Freed { free, parts })
    }
}

/// How far the deletions had got when a measurement began. `record` needs
/// it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mark(u64);

/// Taken before measuring.
pub fn mark(root: &Path) -> Mark {
    Mark(read(root).deletions)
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

/// The last total of a place, however old, and when it was measured.
pub fn last_place(root: &Path, key: &str) -> Option<(u64, u64)> {
    let size = read(root).places.get(key).copied()?;
    Some((size.bytes, size.at))
}

/// How long ago a place was measured.
pub fn place_age(root: &Path, key: &str, now: u64) -> Option<u64> {
    let size = read(root).places.get(key).copied()?;
    Some(now.saturating_sub(size.at))
}

/// How long ago cleanup last ran out of its longer time measuring a place.
pub fn slow_age(root: &Path, key: &str, now: u64) -> Option<u64> {
    let at = read_slow(root).get(key).copied()?;
    Some(now.saturating_sub(at))
}

/// Notes that cleanup ran out of its longer time measuring a place.
pub fn record_slow(root: &Path, key: &str, now: u64) {
    change_slow(root, |slow| {
        slow.insert(key.into(), now);
    });
}

fn read_slow(root: &Path) -> BTreeMap<String, u64> {
    fs::read(root.join(SLOW_FILE))
        .ok()
        .and_then(|text| serde_json::from_slice(&text).ok())
        .unwrap_or_default()
}

/// Changes the slow places under the same lock as `FILE`.
fn change_slow(root: &Path, edit: impl FnOnce(&mut BTreeMap<String, u64>)) {
    let result = lock(root).and_then(|_lock| {
        let mut slow = read_slow(root);
        let before = slow.clone();
        edit(&mut slow);
        if slow == before {
            return Ok(());
        }
        write_atomic(
            &root.join(SLOW_FILE),
            &serde_json::to_vec_pretty(&slow)?,
            0o600,
        )
        .with_context(|| format!("write {SLOW_FILE}"))
    });
    if let Err(e) = result {
        warn!("sublet: could not save sizes: {e:#}");
    }
}

/// The size of a lease, if it was measured less than `FRESH` ago.
pub fn lease(root: &Path, id: &str, now: u64) -> Option<u64> {
    let size = read(root).leases.get(id).copied()?;
    (now.saturating_sub(size.at) < FRESH).then_some(size.bytes)
}

/// What cleanup last deleted in a place, by space ID or `LOCAL_KEY`.
pub fn freed(root: &Path, key: &str) -> Option<Freed> {
    let mut file = read(root);
    match key {
        LOCAL_KEY => file.freed,
        _ => file.freed_spaces.remove(key),
    }
}

/// Replaces what cleanup deleted in a place, by space ID or `LOCAL_KEY`.
pub fn record_freed(root: &Path, key: &str, freed: Option<Freed>) {
    change(root, |file| {
        let saved = match key {
            LOCAL_KEY => file.freed.clone(),
            _ => file.freed_spaces.get(key).cloned(),
        };
        if saved == freed {
            return false;
        }
        match (key, freed) {
            (LOCAL_KEY, freed) => file.freed = freed,
            (_, Some(freed)) => {
                file.freed_spaces.insert(key.into(), freed);
            }
            (_, None) => {
                file.freed_spaces.remove(key);
            }
        }
        true
    });
}

/// Takes a deleted folder out of the total of its place, so that the place
/// does not stay full until it is measured again. Without `bytes`, the folder
/// was not measured, so the total is old from now on and is measured again.
pub fn forget(root: &Path, key: &str, id: Option<&str>, bytes: Option<u64>, now: u64) {
    change(root, |file| {
        file.note_deletion(key, id);
        if let Some(id) = id {
            file.leases.remove(id);
        }
        if let Some(place) = file.places.get_mut(key) {
            match bytes {
                Some(bytes) => place.bytes = place.bytes.saturating_sub(bytes),
                None => place.at = place.at.min(now.saturating_sub(FRESH)),
            }
        }
        true
    });
}

/// Saves totals of places and sizes of leases, by key, that were measured
/// since `since`. A total or size that a deletion may have changed since
/// then is left out.
pub fn record(
    root: &Path,
    since: Mark,
    places: &[(String, u64)],
    leases: &[(String, u64)],
    now: u64,
) {
    change(root, |file| {
        // Deletions after `since` may have been dropped from the lists.
        if since.0 < file.dropped {
            return false;
        }
        let after = |list: &BTreeMap<String, u64>, key: &str| {
            list.get(key).is_some_and(|number| *number > since.0)
        };
        let size = |bytes| Size { bytes, at: now };
        for (key, bytes) in places {
            if !after(&file.deleted_places, key) {
                file.places.insert(key.clone(), size(*bytes));
            }
        }
        for (key, bytes) in leases {
            if !after(&file.deleted_leases, key) {
                file.leases.insert(key.clone(), size(*bytes));
            }
        }
        file.leases
            .retain(|_, size| now.saturating_sub(size.at) < LEASE_STALE);
        true
    });
    if !places.is_empty() {
        change_slow(root, |slow| {
            for (key, _) in places {
                slow.remove(key);
            }
        });
    }
}

impl File {
    fn note_deletion(&mut self, key: &str, id: Option<&str>) {
        self.deletions += 1;
        self.deleted_places.insert(key.into(), self.deletions);
        if let Some(id) = id {
            self.deleted_leases.insert(id.into(), self.deletions);
        }
        for list in [&mut self.deleted_places, &mut self.deleted_leases] {
            while list.len() > KEPT {
                let Some((key, number)) = list.iter().min_by_key(|(_, number)| **number) else {
                    break;
                };
                let (key, number) = (key.clone(), *number);
                list.remove(&key);
                self.dropped = self.dropped.max(number);
            }
        }
    }
}

/// Reads the file, lets `edit` change it, and saves it if `edit` says so,
/// all under a lock.
fn change(root: &Path, edit: impl FnOnce(&mut File) -> bool) {
    let result = lock(root).and_then(|_lock| {
        let mut file = read(root);
        if !edit(&mut file) {
            return Ok(());
        }
        file.version = VERSION;
        save(root, &file)
    });
    if let Err(e) = result {
        warn!("sublet: could not save sizes: {e:#}");
    }
}

/// Dropping the file unlocks.
fn lock(root: &Path) -> Result<LockFile> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(root.join(LOCK))
        .with_context(|| format!("open {LOCK}"))?;
    file.lock().with_context(|| format!("lock {LOCK}"))?;
    Ok(file)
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
    fn a_folder_of_unknown_size_makes_the_total_old() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        record(root, mark(root), &[("s1".into(), 500)], &[], 50_000);
        forget(root, "s1", Some("l1"), None, 50_010);
        assert_eq!(place(root, "s1", 50_010), None);
        assert!(place_age(root, "s1", 50_010).unwrap() >= REFRESH);
        // It still shows that the place is full while a new one is missing.
        assert_eq!(last_place(root, "s1").unwrap().0, 500);
    }

    /// An older sublet that still runs must keep reading `FILE`.
    #[test]
    fn slow_places_leave_the_totals_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        record(root, mark(root), &[("a".into(), 5)], &[], 100);
        let before = fs::read(root.join(FILE)).unwrap();
        record_slow(root, "a", 200);
        assert_eq!(fs::read(root.join(FILE)).unwrap(), before);
        assert_eq!(slow_age(root, "a", 250), Some(50));
        record(root, mark(root), &[("a".into(), 6)], &[], 300);
        assert_eq!(slow_age(root, "a", 350), None);
    }

    #[test]
    fn totals_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        record(
            root,
            mark(root),
            &[("s1".into(), 10), (LOCAL_KEY.into(), 20)],
            &[],
            100,
        );
        record(
            root,
            mark(root),
            &[("s2".into(), 30)],
            &[("l1".into(), 5)],
            200,
        );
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
        record(root, mark(root), &[("s1".into(), 10)], &[], 100);
        assert_eq!(place(root, "s1", 100 + FRESH - 1), Some(10));
        assert_eq!(place(root, "s1", 100 + FRESH), None);
        assert_eq!(place_age(root, "s1", 100 + FRESH), Some(FRESH));
    }

    #[test]
    fn old_lease_sizes_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        record(root, mark(root), &[], &[("old".into(), 1)], 100);
        record(
            root,
            mark(root),
            &[],
            &[("new".into(), 2)],
            100 + LEASE_STALE,
        );
        let leases = read(root).leases;
        assert_eq!(leases.keys().collect::<Vec<_>>(), ["new"]);
    }

    #[test]
    fn freed_bytes_count_until_free_space_shows_them() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(freed(root, LOCAL_KEY), None);
        let saved = Freed::next(None, 100, 1000, 30).unwrap();
        record_freed(root, LOCAL_KEY, Some(saved.clone()));
        let found = freed(root, LOCAL_KEY).unwrap();
        assert_eq!(found, saved);
        // Snapshots still hold them.
        assert_eq!(found.pending(100, 1000), 30);
        assert_eq!(found.pending(80, 1000), 30);
        // Free space rose by part of them, then by all.
        assert_eq!(found.pending(110, 1000), 20);
        assert_eq!(found.pending(140, 1000), 0);
        assert_eq!(found.pending(100, 1000 + PINNED), 0);
        // Other totals are kept.
        record(root, mark(root), &[("s1".into(), 10)], &[], 1000);
        assert_eq!(freed(root, LOCAL_KEY), Some(saved.clone()));
        assert_eq!(Freed::next(Some(&found), 100, 1000, 0), Some(found));
        assert_eq!(Freed::next(None, 100, 1000, 0), None);
        // Each space has its own.
        assert_eq!(freed(root, "s1"), None);
        let other = Freed::next(None, 500, 1000, 7).unwrap();
        record_freed(root, "s1", Some(other.clone()));
        assert_eq!(freed(root, "s1"), Some(other));
        assert_eq!(freed(root, LOCAL_KEY), Some(saved));
        record_freed(root, LOCAL_KEY, None);
        assert_eq!(freed(root, LOCAL_KEY), None);
        assert!(freed(root, "s1").is_some());
        record_freed(root, "s1", None);
        assert_eq!(freed(root, "s1"), None);
        assert!(read(root).freed_spaces.is_empty());
        assert_eq!(place(root, "s1", 1000), Some(10));
    }

    #[test]
    fn a_deleted_folder_leaves_the_total() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        forget(root, "s1", Some("l1"), Some(5), 100);
        assert_eq!(place(root, "s1", 100), None);
        record(
            root,
            mark(root),
            &[("s1".into(), 10)],
            &[("l1".into(), 4)],
            100,
        );
        forget(root, "s1", Some("l1"), Some(4), 100);
        assert_eq!(place(root, "s1", 100), Some(6));
        assert_eq!(place_age(root, "s1", 100), Some(0));
        assert_eq!(lease(root, "l1", 100), None);
        forget(root, "s1", Some("l2"), Some(100), 100);
        assert_eq!(place(root, "s1", 100), Some(0));
    }

    /// One run's deletions must not keep an earlier run's counting past its
    /// day.
    #[test]
    fn each_run_counts_for_its_own_day() {
        let first = Freed::next(None, 100, 1000, 30).unwrap();
        let later = 1000 + PINNED - 10;
        let both = Freed::next(Some(&first), 100, later, 20).unwrap();
        assert_eq!(both.pending(100, later), 50);
        assert_eq!(both.pending(100, 1000 + PINNED), 20);
        assert_eq!(both.pending(100, later + PINNED), 0);
        // A rise in free space is taken from the newest bytes first.
        let risen = Freed::next(Some(&both), 125, later, 0).unwrap();
        assert_eq!(
            risen,
            Freed {
                free: 125,
                parts: vec![Part {
                    bytes: 25,
                    at: 1000
                }],
            }
        );
        assert_eq!(risen.pending(125, 1000 + PINNED), 0);
        assert_eq!(Freed::next(Some(&both), 150, later, 0), None);
        // A part that stopped counting is dropped.
        let next = Freed::next(Some(&both), 100, 1000 + PINNED, 5).unwrap();
        assert_eq!(next.parts.len(), 2);
        assert_eq!(next.pending(100, 1000 + PINNED), 25);
    }

    /// A release while cleanup or `space list` measures must not be undone
    /// by the older measurement.
    #[test]
    fn a_measurement_from_before_a_deletion_is_not_saved() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        record(
            root,
            mark(root),
            &[("s1".into(), 100)],
            &[("l1".into(), 40)],
            100,
        );
        let since = mark(root);
        // The measurement counted l1, which is released meanwhile.
        forget(root, "s1", Some("l1"), Some(40), 100);
        let other = [("s2".into(), 7)];
        record(
            root,
            since,
            &[("s1".into(), 100), other[0].clone()],
            &[("l1".into(), 40), ("l2".into(), 3)],
            200,
        );
        assert_eq!(place(root, "s1", 200), Some(60));
        assert_eq!(place_age(root, "s1", 200), Some(100));
        assert_eq!(lease(root, "l1", 200), None);
        // Other places and leases are saved.
        assert_eq!(place(root, "s2", 200), Some(7));
        assert_eq!(lease(root, "l2", 200), Some(3));
        // A measurement that began after the deletion is saved.
        record(root, mark(root), &[("s1".into(), 60)], &[], 300);
        assert_eq!(place_age(root, "s1", 300), Some(0));
        // So is one that began before a deletion elsewhere.
        let since = mark(root);
        forget(root, "s2", Some("l3"), Some(0), 100);
        record(root, since, &[("s1".into(), 61)], &[], 400);
        assert_eq!(place(root, "s1", 400), Some(61));
        record(root, since, &[("s2".into(), 1)], &[], 400);
        assert_eq!(place(root, "s2", 400), Some(7));
    }

    #[test]
    fn deletions_dropped_from_the_lists_refuse_older_measurements() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let since = mark(root);
        for i in 0..=KEPT {
            forget(root, &format!("s{i}"), Some(&format!("l{i}")), Some(0), 100);
        }
        let file = read(root);
        assert_eq!(file.deleted_places.len(), KEPT);
        assert_eq!(file.dropped, 1);
        record(root, since, &[("other".into(), 1)], &[], 100);
        assert_eq!(place(root, "other", 100), None);
        record(root, mark(root), &[("other".into(), 1)], &[], 100);
        assert_eq!(place(root, "other", 100), Some(1));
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
        record(root, mark(root), &[("s1".into(), 7)], &[], 100);
        assert_eq!(place(root, "s1", 100), Some(7));
    }
}
