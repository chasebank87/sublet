//! Spaces that macOS keeps from the app an agent runs in.
//!
//! The person who can fix this may run sublet in another app that has access,
//! so a lease records what it was refused, and the dashboard, `space list`
//! and `service status` show it until a lease from that app gets through.

use crate::{
    access, duration, notify, scan,
    store::{Store, write_atomic},
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{fs, io, path::Path};

const FILE: &str = "blocked.json";
const VERSION: u32 = 1;
/// A refusal not seen again for this long is probably fixed, or the app is
/// no longer used.
const STALE: u64 = 7 * 86_400;
/// How often the same refusal is sent as a notification.
const REMIND: u64 = 86_400;
/// How often `seen` is written for a refusal that is already recorded.
const REFRESH: u64 = 3_600;

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    version: u32,
    blocked: Vec<Block>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Block {
    /// The space's ID.
    pub space: String,
    /// The app macOS asks about.
    pub app: String,
    /// What to do about it.
    pub message: String,
    pub since: u64,
    pub seen: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notified: Option<u64>,
}

/// The refusals that are recorded and recent.
pub fn load(store: &Store, now: u64) -> Vec<Block> {
    load_at(store.root(), now)
}

pub fn load_at(root: &Path, now: u64) -> Vec<Block> {
    read(root)
        .map(|file| file.blocked)
        .unwrap_or_default()
        .into_iter()
        .filter(|block| now.saturating_sub(block.seen) < STALE)
        .collect()
}

fn read(root: &Path) -> Result<File> {
    let text = match fs::read(root.join(FILE)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(File::default()),
        result => result?,
    };
    let file: File = serde_json::from_slice(&text).context("unreadable blocked.json")?;
    anyhow::ensure!(file.version == VERSION, "blocked.json is not valid");
    Ok(file)
}

/// Checks each space as this process sees it. Records the spaces that macOS
/// keeps from this app, forgets those it now allows, and returns what to do
/// about each refusal, by space name. A space that is not connected changes
/// nothing.
pub fn survey(store: &Store) -> Vec<(String, String)> {
    let Ok(spaces) = store.spaces() else {
        return Vec::new();
    };
    let checked: Vec<_> = spaces
        .iter()
        .map(|space| (space.id.clone(), space.check()))
        .collect();
    let now = scan::now();
    let changes: Vec<_> = checked
        .into_iter()
        .filter_map(|(id, result)| match result {
            Ok(()) => Some((id, None)),
            Err(e) => Some((id, Some(access::denial(&e)?))),
        })
        .collect();
    let messages = changes
        .iter()
        .filter_map(|(id, refusal)| {
            let space = spaces.iter().find(|space| space.id == *id)?;
            Some((space.name.clone(), refusal.clone()?))
        })
        .collect();
    // Usually nothing is blocked, and finding the app takes a moment.
    let quiet = changes.iter().all(|(_, refusal)| refusal.is_none());
    if quiet && load(store, now).is_empty() {
        return messages;
    }
    if let Err(e) = record(store, access::app_name(), &changes, now) {
        warn!("sublet: could not record which spaces are blocked: {e:#}");
    }
    messages
}

/// Applies `changes`, each a space ID and the refusal, or `None` when the
/// space can be read now.
fn record(store: &Store, app: &str, changes: &[(String, Option<String>)], now: u64) -> Result<()> {
    let mine = |block: &Block, id: &str| block.app == app && block.space == id;
    // Most calls change nothing, so the lock is taken only when needed.
    let before = read(store.root()).unwrap_or_default();
    let needed = changes.iter().any(|(id, refusal)| {
        let known = before.blocked.iter().find(|block| mine(block, id));
        match (refusal, known) {
            (None, known) => known.is_some(),
            (Some(_), None) => true,
            (Some(message), Some(block)) => {
                block.message != *message
                    || now.saturating_sub(block.seen) >= REFRESH
                    || block
                        .notified
                        .is_none_or(|at| now.saturating_sub(at) >= REMIND)
            }
        }
    });
    if !needed {
        return Ok(());
    }
    let _lock = store.lock()?;
    let mut file = read(store.root()).unwrap_or_default();
    file.version = VERSION;
    file.blocked
        .retain(|block| now.saturating_sub(block.seen) < STALE);
    let mut send = Vec::new();
    for (id, refusal) in changes {
        let index = file.blocked.iter().position(|block| mine(block, id));
        match (refusal, index) {
            (None, Some(index)) => {
                file.blocked.remove(index);
            }
            (None, None) => {}
            (Some(message), index) => {
                let block = match index {
                    Some(index) => &mut file.blocked[index],
                    None => {
                        file.blocked.push(Block {
                            space: id.clone(),
                            app: app.into(),
                            message: message.clone(),
                            since: now,
                            seen: now,
                            notified: None,
                        });
                        file.blocked.last_mut().expect("just pushed")
                    }
                };
                block.message = message.clone();
                block.seen = now;
                if block
                    .notified
                    .is_none_or(|at| now.saturating_sub(at) >= REMIND)
                {
                    block.notified = Some(now);
                    send.push(message.clone());
                }
            }
        }
    }
    write_atomic(
        &store.root().join(FILE),
        &serde_json::to_vec_pretty(&file)?,
        0o600,
    )?;
    for message in send {
        notify::blocked(store, app, &message);
    }
    Ok(())
}

/// One line for a person, such as `dev-boy is blocked for T3 Code since 5m ago`.
pub fn line(block: &Block, name: &str, now: u64) -> String {
    format!(
        "{name} is blocked for {} since {} ago",
        block.app,
        duration::format(now.saturating_sub(block.since))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_is_kept_until_the_app_gets_through() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(&dir.path().canonicalize().unwrap().join("home")).unwrap();
        let refused = |text: &str| vec![("s1".to_string(), Some(text.to_string()))];
        record(&store, "App", &refused("turn it on"), 100).unwrap();
        record(&store, "Other", &refused("turn it on"), 100).unwrap();
        let blocks = load(&store, 200);
        assert_eq!(blocks.len(), 2);
        assert_eq!((blocks[0].since, blocks[0].notified), (100, Some(100)));
        // Seen again soon after: nothing is written.
        record(&store, "App", &refused("turn it on"), 150).unwrap();
        assert_eq!(load(&store, 200)[0].seen, 100);
        // Seen a day later: kept from the start, and a reminder is due.
        record(&store, "App", &refused("turn it on"), 100 + REMIND).unwrap();
        let block = &load(&store, 100 + REMIND)[0];
        assert_eq!((block.since, block.seen), (100, 100 + REMIND));
        assert_eq!(block.notified, Some(100 + REMIND));
        // Gets through: only that app's refusal is forgotten.
        record(&store, "App", &[("s1".into(), None)], 300).unwrap();
        let blocks = load(&store, 300);
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].app, "Other");
        // Old refusals are not shown.
        assert!(load(&store, 100 + STALE).is_empty());
        let line = line(&blocks[0], "ssd", 100 + 300);
        assert_eq!(line, "ssd is blocked for Other since 5m ago");
    }
}
