//! Records that a lease is on the internal disk, in `reap.log` and through
//! notifications, so that a person sees it even when no one reads the
//! agent's output. Each lease logs at most once an hour, and a notification
//! goes out at most once every 6 hours.
//!
//! There is no store lock. A race only writes a line twice.

use crate::{
    clock, notify,
    store::{Lease, Store, write_atomic},
    text,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

const FILE: &str = "fallback.json";
const VERSION: u32 = 1;
/// A lease is logged again after this.
const LOG_EVERY: u64 = 3600;
/// A notification is sent again after this.
const NOTIFY_EVERY: u64 = 6 * 3600;
/// A lease logged longer ago than this is forgotten.
const FORGET: u64 = 86_400;

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    version: u32,
    /// When each lease was last logged, by lease ID.
    #[serde(default)]
    logged: BTreeMap<String, u64>,
    /// When the last notification was sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    notified: Option<u64>,
}

/// The file, or an empty one when it is missing or cannot be read.
fn read(root: &Path) -> File {
    fs::read(root.join(FILE))
        .ok()
        .and_then(|text| serde_json::from_slice::<File>(&text).ok())
        .filter(|file| file.version == VERSION)
        .unwrap_or_default()
}

/// Logs and notifies that `lease` is on the internal disk, because of
/// `reasons`, unless that was done recently. A failure only warns.
pub fn report(store: &Store, lease: &Lease, reasons: &str, now: u64) {
    if let Err(e) = record(store, lease, reasons, now) {
        let e = text::clean(&format!("{e:#}"), text::unicode());
        warn!("sublet: could not record that a lease is on the internal disk: {e}");
    }
}

fn record(store: &Store, lease: &Lease, reasons: &str, now: u64) -> Result<()> {
    let root = store.root();
    let mut file = read(root);
    let count = file.logged.len();
    file.logged.retain(|_, at| now.saturating_sub(*at) < FORGET);
    let mut changed = file.version != VERSION || file.logged.len() != count;
    file.version = VERSION;

    let log = file
        .logged
        .get(&lease.id)
        .is_none_or(|at| now.saturating_sub(*at) >= LOG_EVERY);
    let mut result = Ok(());
    if log {
        result = append(root, lease, reasons, now);
        if result.is_ok() {
            file.logged.insert(lease.id.clone(), now);
            changed = true;
        }
    }
    let send = file
        .notified
        .is_none_or(|at| now.saturating_sub(at) >= NOTIFY_EVERY);
    if send {
        file.notified = Some(now);
        changed = true;
    }
    if changed {
        // Saved before sending, so that other lease calls skip it sooner.
        let text = serde_json::to_vec_pretty(&file)?;
        write_atomic(&root.join(FILE), &text, 0o600).with_context(|| format!("write {FILE}"))?;
    }
    if send {
        notify::fallback(store, reasons);
    }
    result
}

/// Adds one line to `reap.log`.
fn append(root: &Path, lease: &Lease, reasons: &str, now: u64) -> Result<()> {
    let line = format!(
        "{} leased {} ({}) on the internal disk, because {reasons}",
        clock::format(now),
        lease.id,
        lease.label()
    );
    let line = text::clean(&line, text::unicode());
    let path = root.join("reap.log");
    let mut log = OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))?;
    log.write_all(format!("{line}\n").as_bytes())
        .with_context(|| format!("write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn lines(store: &Store) -> Vec<String> {
        fs::read_to_string(store.root().join("reap.log"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    #[test]
    fn each_lease_logs_once_an_hour() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(&dir.path().join("home")).unwrap();
        let project = dir.path().join("app");
        fs::create_dir(&project).unwrap();
        let build = store.lease(&project, Some("build"), None, None).unwrap().0;
        let now = 1_796_276_429;
        report(
            &store,
            &build,
            "dev-boy is blocked by macOS for Terminal",
            now,
        );
        report(
            &store,
            &build,
            "dev-boy is blocked by macOS for Terminal",
            now + 60,
        );
        let logged = lines(&store);
        assert_eq!(logged.len(), 1);
        assert_eq!(
            logged[0],
            format!(
                "2026-12-03T05:40:29Z leased {} (app / build) on the internal disk, because dev-boy is blocked by macOS for Terminal",
                build.id
            )
        );
        report(&store, &build, "x", now + LOG_EVERY);
        assert_eq!(lines(&store).len(), 2);

        let other = store.lease(&project, Some("test"), None, None).unwrap().0;
        report(&store, &other, "x", now + LOG_EVERY + 60);
        let logged = lines(&store);
        assert_eq!(logged.len(), 3);
        assert!(logged[2].contains(&other.id));

        let root = store.root();
        for file in ["reap.log", FILE] {
            let mode = fs::metadata(root.join(file)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{file}");
        }
    }

    #[test]
    fn notifies_at_most_every_6_hours() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(&dir.path().join("home")).unwrap();
        let project = dir.path().join("app");
        fs::create_dir(&project).unwrap();
        let (lease, _) = store.lease(&project, None, None, None).unwrap();
        let now = 1_000_000;
        // Notifications are off, so nothing is sent.
        report(&store, &lease, "x", now);
        assert_eq!(read(store.root()).notified, Some(now));
        report(&store, &lease, "x", now + 60);
        assert_eq!(read(store.root()).notified, Some(now));
        report(&store, &lease, "x", now + NOTIFY_EVERY);
        assert_eq!(read(store.root()).notified, Some(now + NOTIFY_EVERY));
    }

    #[test]
    fn old_entries_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(&dir.path().join("home")).unwrap();
        let project = dir.path().join("app");
        fs::create_dir(&project).unwrap();
        let old = store.lease(&project, Some("old"), None, None).unwrap().0;
        let new = store.lease(&project, Some("new"), None, None).unwrap().0;
        report(&store, &old, "x", 1_000_000);
        report(&store, &new, "x", 1_000_000 + FORGET);
        let logged = read(store.root()).logged;
        assert_eq!(logged.keys().collect::<Vec<_>>(), [&new.id]);
    }

    #[test]
    fn an_unreadable_file_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(&dir.path().join("home")).unwrap();
        let project = dir.path().join("app");
        fs::create_dir(&project).unwrap();
        let (lease, _) = store.lease(&project, None, None, None).unwrap();
        fs::write(store.root().join(FILE), r#"{"version":1,"other":2}"#).unwrap();
        report(&store, &lease, "x", 1_000_000);
        assert_eq!(lines(&store).len(), 1);
        assert_eq!(read(store.root()).logged[&lease.id], 1_000_000);
    }
}
