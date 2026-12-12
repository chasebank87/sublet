//! The last walk of each leased folder, saved so that the dashboard can show
//! sizes as soon as it opens and does not walk every folder on every pass.
//!
//! Only the dashboard reads and writes this file. Cleanup never reads it:
//! it walks a folder itself before it decides to delete it, so an old or
//! wrong entry here cannot cause a deletion.

use crate::store::{Folder, write_atomic};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, path::Path};

const FILE: &str = "scans.json";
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
}

#[derive(Default, Serialize, Deserialize)]
struct File {
    version: u32,
    #[serde(default)]
    leases: BTreeMap<String, Saved>,
}

/// The saved walks by lease ID. A missing, unreadable or other version's
/// file gives none, because they are only a head start.
pub fn load(root: &Path) -> BTreeMap<String, Saved> {
    fs::read(root.join(FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<File>(&bytes).ok())
        .filter(|file| file.version == VERSION)
        .map(|file| file.leases)
        .unwrap_or_default()
}

/// Replaces the saved walks.
pub fn save(root: &Path, leases: BTreeMap<String, Saved>) -> Result<()> {
    let file = File {
        version: VERSION,
        leases,
    };
    write_atomic(&root.join(FILE), &serde_json::to_vec(&file)?, 0o600)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        };
        save(dir.path(), BTreeMap::from([("a".to_string(), saved)])).unwrap();
        assert_eq!(load(dir.path())["a"], saved);
        fs::write(dir.path().join(FILE), r#"{"version":99,"leases":{}}"#).unwrap();
        assert!(load(dir.path()).is_empty());
        fs::write(dir.path().join(FILE), "not json").unwrap();
        assert!(load(dir.path()).is_empty());
    }
}
