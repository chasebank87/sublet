//! The last walk of each leased folder, saved so that the dashboard can show
//! sizes as soon as it opens and does not walk every folder on every pass.
//!
//! Cleanup saves its walks here too, and reads them only to keep a folder: one
//! that was used too recently at its last walk cannot be due now, so it is not
//! walked again. Cleanup walks a folder itself before it decides to delete
//! it, so an old or wrong entry here cannot cause a deletion.

use crate::store::{Folder, Store, is_same_folder, write_atomic};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File, TryLockError},
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::Mutex,
    time::{Duration, Instant},
};

const FILE: &str = "scans.json";
/// Held while the file is read and replaced, so that two writers keep each
/// other's walks.
const LOCK: &str = "scans.lock";
/// How long a save waits for another writer.
const LOCK_LIMIT: Duration = Duration::from_secs(2);
const VERSION: u32 = 1;

/// One finished walk.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Saved {
    /// The folder that was walked. An entry only counts for the same folder,
    /// so a lease that got a new folder is walked again.
    pub folder: Folder,
    pub bytes: u64,
    pub newest: u64,
    /// When the walk finished, in Unix seconds.
    pub at: u64,
    /// How long the walk took.
    pub took_ms: u64,
    /// The walk ran out of time, so `newest` is only a lower bound and
    /// `bytes` is unknown.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub partial: bool,
}

/// How long the size of a whole walk is worth more than a later walk that
/// ran out of time.
const WHOLE_AGE: u64 = 86_400;

#[derive(Default, Serialize, Deserialize)]
struct SavedFile {
    version: u32,
    #[serde(default)]
    leases: BTreeMap<String, Saved>,
}

/// The saved walks by lease ID. A missing, unreadable or other version's
/// file gives none, because they are only a head start.
pub fn load(root: &Path) -> BTreeMap<String, Saved> {
    fs::read(root.join(FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<SavedFile>(&bytes).ok())
        .filter(|file| file.version == VERSION)
        .map(|file| file.leases)
        .unwrap_or_default()
}

/// Adds `walks` to the saved walks, keeping the later walk of each lease.
/// It forgets leases that are not in `live`, the writer's list from
/// `listed_at`, unless their walk was saved since: another writer may have
/// listed a newer lease.
pub fn save(
    root: &Path,
    walks: BTreeMap<String, Saved>,
    live: &HashSet<&str>,
    listed_at: u64,
) -> Result<()> {
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(root.join(LOCK))?;
    // A writer that was stopped while it held the lock must not hold up
    // scheduled cleanup or the dashboard. Only a head start is lost.
    let give_up = Instant::now() + LOCK_LIMIT;
    while let Err(e) = lock.try_lock() {
        match e {
            TryLockError::WouldBlock if Instant::now() < give_up => {
                std::thread::sleep(Duration::from_millis(20));
            }
            TryLockError::WouldBlock => bail!("{LOCK} stayed busy"),
            TryLockError::Error(e) => return Err(e.into()),
        }
    }
    let mut leases = load(root);
    for (id, walk) in walks {
        match leases.get(&id) {
            Some(saved) if saved.at > walk.at => {}
            // Keeps the size, which the later walk did not get.
            Some(saved)
                if walk.partial
                    && !saved.partial
                    && is_same_folder(saved.folder, walk.folder)
                    && walk.at - saved.at < WHOLE_AGE =>
            {
                let newest = saved.newest.max(walk.newest);
                leases.insert(id, Saved { newest, ..*saved });
            }
            _ => {
                leases.insert(id, walk);
            }
        }
    }
    leases.retain(|id, walk| live.contains(id.as_str()) || walk.at > listed_at);
    let file = SavedFile {
        version: VERSION,
        leases,
    };
    write_atomic(&root.join(FILE), &serde_json::to_vec(&file)?, 0o600)
}

/// Walks the folders that have no saved walk, for up to `budget`, so that
/// the dashboard opens with their sizes. Scheduled cleanup calls this after
/// its pass. Each folder gets `quick` first, so that a few large folders do
/// not hold up the small ones, and then what is left of the budget.
pub fn warm(store: &Store, budget: Duration, quick: Duration) -> Result<usize> {
    let deadline = Instant::now() + budget;
    let listed_at = crate::scan::now();
    let (leases, _) = store.list()?;
    let saved = load(store.root());
    // A disk that does not answer would make each of its folders wait.
    let away: HashSet<_> = store
        .spaces()?
        .into_iter()
        .filter(|space| space.check().is_err())
        .map(|space| space.id)
        .collect();
    let mut missing: Vec<_> = leases
        .iter()
        .filter(|lease| lease.space.as_ref().is_none_or(|id| !away.contains(id)))
        .filter(|lease| {
            if Instant::now() >= deadline {
                return false;
            }
            let folder = store.folder(lease).ok().flatten();
            folder.is_some()
                && saved
                    .get(&lease.id)
                    .is_none_or(|s| !is_same_folder(s.folder, folder))
        })
        .collect();
    let found = Mutex::new(BTreeMap::new());
    for limit in [Some(quick), None] {
        let slow = Mutex::new(Vec::new());
        crate::run::each(
            &missing,
            crate::run::MEASURERS,
            |lease| {
                if Instant::now() >= deadline {
                    return;
                }
                let Ok(folder) = store.folder(lease) else {
                    return;
                };
                let started = Instant::now();
                let now = crate::scan::now();
                // A full walk stops when the budget runs out.
                let limit = limit.unwrap_or_else(|| deadline.saturating_duration_since(started));
                let scan = match store.scan_within(lease, now, Some(limit)) {
                    Ok(scan) => scan,
                    Err(e) if crate::scan::is_too_slow(&e) => {
                        slow.lock().unwrap().push(*lease);
                        return;
                    }
                    Err(_) => return,
                };
                // A folder replaced meanwhile is walked next time.
                if store.folder(lease).ok() != Some(folder) {
                    return;
                }
                let walk = Saved {
                    folder,
                    bytes: scan.bytes,
                    newest: scan.newest,
                    at: crate::scan::now(),
                    took_ms: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
                    partial: false,
                };
                found.lock().unwrap().insert(lease.id.clone(), walk);
            },
            |_, ()| Instant::now() < deadline,
        );
        missing = slow.into_inner().unwrap();
    }
    let found = found.into_inner().unwrap();
    let count = found.len();
    if count > 0 {
        let live = leases.iter().map(|lease| lease.id.as_str()).collect();
        save(store.root(), found, &live, listed_at)?;
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn saves_and_loads_and_ignores_a_bad_file() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(dir.path()).is_empty());
        let saved = Saved {
            folder: Some((1, 2, 3, 4)),
            bytes: 5,
            newest: 6,
            at: 7,
            took_ms: 8,
            partial: false,
        };
        let live = HashSet::from(["a"]);
        save(
            dir.path(),
            BTreeMap::from([("a".to_string(), saved)]),
            &live,
            100,
        )
        .unwrap();
        assert_eq!(load(dir.path())["a"], saved);
        // Private, as the other files in the store are.
        for file in [FILE, LOCK] {
            let mode = fs::metadata(dir.path().join(file)).unwrap().mode();
            assert_eq!(mode & 0o777, 0o600, "{file}");
        }
        fs::write(dir.path().join(FILE), r#"{"version":99,"leases":{}}"#).unwrap();
        assert!(load(dir.path()).is_empty());
        fs::write(dir.path().join(FILE), "not json").unwrap();
        assert!(load(dir.path()).is_empty());
    }

    #[test]
    fn writers_keep_each_others_walks_and_the_later_walk() {
        let dir = tempfile::tempdir().unwrap();
        let walk = |at| Saved {
            folder: Some((1, 2, 3, 4)),
            bytes: at,
            newest: 0,
            at,
            took_ms: 1,
            partial: false,
        };
        let live = HashSet::from(["a", "b", "c"]);
        let one = BTreeMap::from([("a".to_string(), walk(10)), ("b".to_string(), walk(20))]);
        save(dir.path(), one, &live, 100).unwrap();
        // A dashboard that loaded earlier saves an older walk of b, and a.
        let two = BTreeMap::from([("b".to_string(), walk(5)), ("c".to_string(), walk(30))]);
        save(dir.path(), two, &live, 100).unwrap();
        let saved = load(dir.path());
        assert_eq!(saved["a"], walk(10));
        assert_eq!(saved["b"], walk(20));
        assert_eq!(saved["c"], walk(30));
        // Leases that are gone are forgotten.
        save(dir.path(), BTreeMap::new(), &HashSet::from(["c"]), 100).unwrap();
        assert_eq!(load(dir.path()).keys().collect::<Vec<_>>(), ["c"]);
        // A walk saved after a writer listed its leases is kept, because the
        // lease may be newer than that list.
        let d = BTreeMap::from([("d".to_string(), walk(150))]);
        save(dir.path(), d, &HashSet::from(["c", "d"]), 120).unwrap();
        save(dir.path(), BTreeMap::new(), &HashSet::from(["c"]), 120).unwrap();
        assert_eq!(load(dir.path()).keys().collect::<Vec<_>>(), ["c", "d"]);
    }

    #[test]
    fn a_walk_that_ran_out_of_time_keeps_the_size_of_a_recent_whole_one() {
        let dir = tempfile::tempdir().unwrap();
        let live = HashSet::from(["a"]);
        let put = |walk| {
            let walks = BTreeMap::from([("a".to_string(), walk)]);
            save(dir.path(), walks, &live, 100).unwrap();
            load(dir.path())["a"]
        };
        let whole = Saved {
            folder: Some((1, 2, 3, 4)),
            bytes: 50,
            newest: 5,
            at: 10,
            took_ms: 1,
            partial: false,
        };
        put(whole);
        let partial = Saved {
            bytes: 0,
            newest: 15,
            at: 20,
            partial: true,
            ..whole
        };
        assert_eq!(
            put(partial),
            Saved {
                newest: 15,
                ..whole
            }
        );
        let late = Saved {
            at: 10 + WHOLE_AGE,
            ..partial
        };
        assert_eq!(put(late), late);
    }

    #[test]
    fn a_busy_lock_skips_the_save_instead_of_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let held = File::create(dir.path().join(LOCK)).unwrap();
        held.lock().unwrap();
        let start = Instant::now();
        let walks = BTreeMap::new();
        assert!(save(dir.path(), walks, &HashSet::new(), 0).is_err());
        assert!(start.elapsed() < LOCK_LIMIT + Duration::from_secs(2));
        drop(held);
        assert!(save(dir.path(), BTreeMap::new(), &HashSet::new(), 0).is_ok());
    }

    #[test]
    fn warm_walks_only_folders_without_a_saved_walk() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        fs::create_dir_all(base.join("app")).unwrap();
        fs::write(base.join("app").join(".git"), "gitdir: x").unwrap();
        let store = Store::at(&base.join("home")).unwrap();
        let (a, path_a) = store
            .lease(&base.join("app"), Some("a"), None, None)
            .unwrap();
        let (b, path_b) = store
            .lease(&base.join("app"), Some("b"), None, None)
            .unwrap();
        fs::write(path_a.join("x"), vec![0; 10_000]).unwrap();
        fs::write(path_b.join("y"), "y").unwrap();
        let (budget, quick) = (Duration::from_secs(30), Duration::from_secs(5));
        assert_eq!(warm(&store, budget, quick).unwrap(), 2);
        let saved = load(store.root());
        assert!(saved[&a.id].bytes >= 10_000);
        assert_eq!(saved[&a.id].folder, store.folder(&a).unwrap());
        // Walks already saved are left alone.
        assert_eq!(warm(&store, budget, quick).unwrap(), 0);
        // An older walk of the folder the lease had before does not count.
        let old = Saved {
            folder: Some((0, 0, 0, 0)),
            at: 1,
            ..saved[&b.id]
        };
        fs::remove_file(store.root().join(FILE)).unwrap();
        let live = HashSet::from([a.id.as_str(), b.id.as_str()]);
        let walks = BTreeMap::from([(a.id.clone(), saved[&a.id]), (b.id.clone(), old)]);
        save(store.root(), walks, &live, 0).unwrap();
        assert_eq!(warm(&store, budget, quick).unwrap(), 1);
        assert_eq!(load(store.root())[&b.id].folder, store.folder(&b).unwrap());
    }
}
