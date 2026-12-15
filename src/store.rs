//! Lease records and folders.

use crate::{
    access, agent, duration,
    merge::{self, Answer, Binding, Ended, GitHub},
    pending, procs, run,
    runs::{self, Runs, Taken},
    scan::{self, FUTURE_SLACK, Scan},
    scans::{self, Saved},
    space::{self, Space},
    text, usage,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    env,
    fs::{self, DirBuilder, File, Metadata, OpenOptions, Permissions, TryLockError},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU32, Ordering},
    time::{Duration, Instant},
};

const VERSION: u32 = 1;
/// How long a folder stays unused after its branch was merged.
const QUIET: u64 = 3600;
/// Measuring one folder on another disk, which may stop responding.
pub const SCAN_LIMIT: Duration = Duration::from_secs(60);
/// Measuring all folders of one place.
const USED_LIMIT: Duration = Duration::from_secs(60);
/// Measuring one folder in scheduled cleanup, where nobody waits. A folder
/// with 100,000 subfolders can take minutes on a busy disk.
const CLEANUP_SCAN_LIMIT: Duration = Duration::from_secs(600);
/// Measuring all folders of one place in scheduled cleanup.
const CLEANUP_USED_LIMIT: Duration = Duration::from_secs(1800);
/// How long scheduled cleanup has the longer limits, so that one run cannot
/// take hours. After that, the usual limits apply.
const CLEANUP_BUDGET: Duration = Duration::from_secs(3600);
/// When scheduled cleanup stops measuring folders on spaces, so that one
/// run ends and the next can start. It keeps the reap lock until then, and
/// `sublet terminate` waits for it.
const CLEANUP_RUN: Duration = Duration::from_secs(5400);
/// The wait before a stalled space is checked again.
#[cfg(not(test))]
const RETRY_PAUSE: Duration = Duration::from_secs(2);
#[cfg(test)]
const RETRY_PAUSE: Duration = Duration::from_millis(10);
/// Deleting one folder on another disk in one cleanup.
const REMOVE_LIMIT: Duration = Duration::from_secs(600);
/// How long a folder over its max must be unused before cleanup deletes it.
pub const OVERSIZE_QUIET: u64 = 900;
/// The lifespan of a lease that ends after a merge.
pub const MERGE_DEFAULT: u64 = 30 * 86_400;
const MARKER: &str = "CACHEDIR.TAG";
/// Why a reap did not start. Scheduled cleanup can outlast its 15 minutes.
pub const REAP_BUSY: &str = "another reap is running";
/// Why cleanup kept the folders of a place that is low on space.
const SLOW_PLACE: &str = "its folders could not all be measured in time";
/// Why scheduled cleanup did not check the rest of the folders on spaces.
const OUT_OF_TIME: &str = "cleanup ran out of time; the next run checks the rest";
/// Walking a folder again under the lock that `lease` waits for, right after
/// a walk without it. Most folders take milliseconds then.
const LOCKED_LIMIT: Duration = Duration::from_secs(5);
/// How long the dashboard waits for the lock before it lists without it.
const SHOW_WAIT: Duration = Duration::from_millis(500);
/// How long a folder may take to measure for a list before its last size is
/// shown instead.
const LIST_WALK: Duration = Duration::from_secs(2);
/// How long cleanup trusts a saved walk for the size of a folder with a max.
/// A folder that is over half its max is measured more often.
const SIZE_AGE: u64 = 6 * 3600;
const LARGE_AGE: u64 = 3600;
/// How old a total may be for a `lease` call when a place cannot be measured
/// in time.
const OLD_TOTAL: u64 = 86_400;
/// A `lease` call that took longer than this to measure a place saves the
/// total, so that the next calls do not wait too.
const SLOW_TOTAL: Duration = Duration::from_secs(1);
/// Names the sublet folder in left records. A space ID has 16 hex digits.
const LOCAL: &str = "local";
pub const MARKER_TEXT: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# Created by sublet.\n";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lease {
    version: u32,
    pub id: String,
    pub project: PathBuf,
    pub name: String,
    pub idle: u64,
    pub last_lease: u64,
    /// The last agent known to lease the folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// Present when a merge also ends the lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge: Option<Merge>,
    /// The ID of the storage space that has the folder, if not the sublet folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space: Option<String>,
    /// The most bytes the folder may use, if the lease asked for a cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u64>,
    /// The lease moved to another space, or was released while its space was
    /// not available. Only this folder of it is left there.
    #[serde(skip)]
    left: bool,
}

/// Settings of a lease that ends after a merge.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Merge {
    /// The lifespan to go back to, unless the user chose the present one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<u64>,
    /// Missing while no branch can be tracked, such as during a rebase.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binding: Option<Binding>,
}

#[derive(Debug, Clone, Copy, PartialEq, clap::ValueEnum)]
pub enum Until {
    /// After a merge, or the idle lifespan if that comes first
    Merge,
    /// After the idle lifespan
    Idle,
}

impl Lease {
    /// The last `lease` call. A time in the future means the clock moved, and
    /// counts as now.
    fn leased_at(&self, now: u64) -> u64 {
        if self.last_lease > now + FUTURE_SLACK {
            now
        } else {
            self.last_lease
        }
    }

    pub fn last_used(&self, scan: &Scan, now: u64) -> u64 {
        self.leased_at(now).max(scan.newest)
    }

    /// The merge that ends this lease, once confirmed.
    pub fn ended(&self) -> Option<&Ended> {
        self.merge.as_ref()?.binding.as_ref()?.ended.as_ref()
    }

    /// When the folder becomes due if it is not used again.
    pub fn due_at(&self, last_used: u64) -> u64 {
        let idle = last_used.saturating_add(self.idle);
        match self.ended() {
            Some(ended) => idle.min(last_used.max(ended.at).saturating_add(QUIET)),
            None => idle,
        }
    }

    pub fn is_due(&self, last_used: u64, now: u64) -> bool {
        now > self.due_at(last_used)
    }

    fn reason(&self, last_used: u64, now: u64) -> Reason {
        if self.left {
            return Reason::Left;
        }
        match self.ended() {
            Some(ended) if now.saturating_sub(last_used) <= self.idle => Reason::Merged(ended.pull),
            _ => Reason::Idle,
        }
    }

    /// The project's folder name and the lease name. Not safe to print.
    pub fn label(&self) -> String {
        let project = self.project.file_name().unwrap_or(self.project.as_os_str());
        format!("{} / {}", project.to_string_lossy(), self.name)
    }

    /// How a merge affects this lease, if it does. Not safe to print.
    pub fn merge_note(&self) -> Option<String> {
        Some(match &self.merge.as_ref()?.binding {
            None => "merge, but no branch is tracked".into(),
            Some(b) => match &b.ended {
                Some(e) => format!(
                    "{} was merged in {}#{}; deleted 1h after last use",
                    b.branch, b.repo, e.pull
                ),
                None => format!("merge of {} in {}", b.branch, b.repo),
            },
        })
    }

    /// Whether the project's folder is known to be gone.
    pub fn is_orphan(&self) -> bool {
        orphan_at(&self.project, Path::new("/Volumes"))
    }
}

/// Whether `project` is gone. A project on a disk under `volumes` that is not
/// mounted is not gone.
fn orphan_at(project: &Path, volumes: &Path) -> bool {
    let missing = |path: &Path| {
        let found = fs::symlink_metadata(path);
        matches!(found, Err(e) if e.kind() == io::ErrorKind::NotFound)
    };
    if !missing(project) {
        return false;
    }
    let disk = project
        .strip_prefix(volumes)
        .ok()
        .and_then(|rest| rest.components().next())
        .map(|name| volumes.join(name));
    !disk.is_some_and(|disk| missing(&disk))
}

/// Why a folder was deleted.
#[derive(Debug, Clone, PartialEq)]
pub enum Reason {
    Idle,
    /// The pull request's number.
    Merged(u64),
    /// The lease moved to another space or was released, and this folder was
    /// left behind.
    Left,
    /// The project's folder is gone.
    Orphaned,
    /// The folder grew over this max.
    Oversize(u64),
    /// A place was below its floor or over its limit.
    Pressure {
        /// The space's name, or `None` for the internal disk.
        place: Option<String>,
        /// Over its limit, rather than below its floor.
        limit: bool,
    },
}

impl Reason {
    pub fn label(&self) -> String {
        match self {
            Self::Idle => "idle".into(),
            Self::Merged(pull) => format!("merged in #{pull}"),
            Self::Left => "left behind after the lease moved".into(),
            Self::Orphaned => "its project is gone".into(),
            Self::Oversize(max) => format!("over its max of {}", text::bytes(*max)),
            Self::Pressure { place, limit } => {
                let place = place.as_deref().unwrap_or("the internal disk");
                match limit {
                    true => format!("to bring {place} under its limit"),
                    false => format!("to free space on {place}"),
                }
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Deleted {
    pub path: PathBuf,
    pub lease: Lease,
    pub bytes: u64,
    /// The part of `bytes` that deleting the folder gives back to the disk,
    /// as `Scan::own` counts it.
    pub freed: u64,
    pub reason: Reason,
    /// The folder found due.
    pub folder: Folder,
}

impl Deleted {
    /// Names this folder for `Store::only`.
    pub fn target(&self) -> Target {
        (self.lease.id.clone(), self.lease.left, self.folder)
    }
}

/// A folder that a reap may delete: its lease ID, whether its lease left it,
/// and the folder itself.
pub type Target = (String, bool, Folder);

/// Identifies one folder, so that a later folder at the same path is not
/// mistaken for it. `None` when the folder is missing.
pub type Folder = Option<(u64, u64, i64, i64)>;

/// Whether a walk of `saved` is one of `folder`. A disk gets a new device
/// number each time it is connected, so that alone does not matter. Only for
/// what is shown or kept, never for what is deleted.
pub fn is_same_folder(saved: Folder, folder: Folder) -> bool {
    match (saved, folder) {
        (Some((_, ino, sec, nsec)), Some(other)) => (ino, sec, nsec) == (other.1, other.2, other.3),
        _ => false,
    }
}

fn folder_of(meta: &Metadata) -> Folder {
    use std::os::macos::fs::MetadataExt as _;
    Some((
        meta.dev(),
        meta.ino(),
        meta.st_birthtime(),
        meta.st_birthtime_nsec(),
    ))
}

/// What releasing a lease did.
#[derive(Debug, PartialEq)]
pub enum Released {
    Deleted(u64),
    /// Only the record existed.
    Forgotten,
    /// The folder is in the trash, but not all of it could be removed.
    Trashed(String),
    /// The folder's space is not available now.
    Later(String),
}

impl Released {
    pub fn describe(&self, id: &str) -> String {
        match self {
            Self::Deleted(0) => format!("Released {id}"),
            Self::Deleted(bytes) => format!("Released {id} ({})", crate::text::bytes(*bytes)),
            Self::Forgotten => format!("Released {id}. Its folder was already gone"),
            Self::Later(why) => {
                format!("Released {id}. Cleanup will delete its folder later, because {why}")
            }
            Self::Trashed(why) => format!(
                "Released {id}, but some files remain in the trash. Cleanup will try again. {why}"
            ),
        }
    }
}

/// What a reap did, or would do, with one folder.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    Deleted(Deleted),
    WouldDelete(Deleted),
    /// The folder was already gone, so only its record was removed.
    Forgotten {
        lease: Lease,
        path: PathBuf,
    },
    WouldForget {
        lease: Lease,
        path: PathBuf,
    },
    /// The folder is in the trash, but not all of it could be removed.
    Trashed {
        deleted: Deleted,
        reason: String,
    },
    /// Left in the trash earlier, and removed now.
    Emptied {
        path: PathBuf,
    },
    /// Could not be checked or deleted.
    Kept {
        what: String,
        reason: String,
    },
    /// Is due, but must stay for now.
    Busy {
        what: String,
        reason: String,
    },
    /// Is not due. Reported only on request.
    Fresh {
        what: String,
        reason: String,
    },
    /// A merge was confirmed, so the lease ends soon.
    Merged {
        lease: Lease,
        dry_run: bool,
    },
    /// A run whose `sublet` process and command are gone was taken back.
    TookBack {
        run: Taken,
        dry_run: bool,
    },
    /// GitHub could not be asked.
    Unchecked(String),
    /// A storage space cannot be used now, so its folders stay.
    Unavailable(String),
    /// A place is still below its floor or over its limit, because the
    /// leases there are in use or were used recently.
    LowSpace(String),
}

/// A lease as shown to a person, with the folder it had then.
#[derive(Clone)]
pub struct Shown {
    pub lease: Lease,
    pub folder: Folder,
    pub orphan: bool,
    /// The cap that applies to the folder.
    pub max: Option<u64>,
}

impl Shown {
    /// When the folder becomes due if it is not used again. A lease whose
    /// project is gone is due an hour after its last use, as in cleanup.
    pub fn due_at(&self, last_used: u64) -> u64 {
        let due = self.lease.due_at(last_used);
        match self.orphan {
            true => due.min(last_used.saturating_add(QUIET)),
            false => due,
        }
    }
}

/// Records that could not be read, with the reason.
pub type BadRecords = Vec<(String, anyhow::Error)>;

/// How long cleanup may spend measuring, when it is not the usual limits
/// that keep `lease`, `list` and the dashboard quick.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Walking one folder without the lock.
    folder: Duration,
    /// Measuring all folders of one place.
    place: Duration,
    /// Walking one folder again under the lock, if not `LOCKED_LIMIT`.
    locked: Option<Duration>,
    /// When the longer limits end.
    until: Instant,
    /// When cleanup stops measuring folders on spaces.
    end: Instant,
}

impl Limits {
    /// The limits of scheduled cleanup, from now.
    pub fn scheduled() -> Self {
        let start = Instant::now();
        Self {
            folder: CLEANUP_SCAN_LIMIT,
            place: CLEANUP_USED_LIMIT,
            locked: None,
            until: start + CLEANUP_BUDGET,
            end: start + CLEANUP_RUN,
        }
    }

    /// Limits that last an hour, for tests.
    #[cfg(test)]
    fn fixed(folder: Duration, place: Duration, locked: Duration) -> Self {
        Self {
            folder,
            place,
            locked: Some(locked),
            until: Instant::now() + Duration::from_secs(3600),
            end: Instant::now() + Duration::from_secs(7200),
        }
    }

    /// `limit`, while the budget lasts, but never less than `usual`, unless
    /// `limit` is less.
    fn now(limit: Duration, usual: Duration, until: Instant) -> Duration {
        let left = until.saturating_duration_since(Instant::now());
        limit.min(left.max(usual))
    }
}

/// Each walk's limit, and whether the lock was held, in tests.
#[cfg(test)]
type Walks = Vec<(Option<Duration>, bool)>;

pub struct Store {
    root: PathBuf,
    /// The most a folder may stay unused, below each lease's own lifespan.
    idle_cap: Option<u64>,
    /// The only folders that a reap may delete, if limited.
    only: Option<HashSet<Target>>,
    /// Cleanup's own measuring limits, if not the usual ones.
    limits: Option<Limits>,
    /// Ends a dry run early once it is set.
    stop: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// The folders that this reap walked, by lease ID, to save.
    walked: std::sync::Mutex<BTreeMap<String, Saved>>,
    /// Moves the clock forward in tests, because change times cannot be set.
    #[cfg(test)]
    skew: std::sync::atomic::AtomicU64,
    /// Replaces the free space that a disk must have.
    #[cfg(test)]
    reserve: std::sync::atomic::AtomicU64,
    /// Replaces the internal disk's free space, unless it is `u64::MAX`.
    #[cfg(test)]
    free: std::sync::atomic::AtomicU64,
    /// Replaces each space's free space, unless it is `u64::MAX`.
    #[cfg(test)]
    space_free: std::sync::atomic::AtomicU64,
    /// Whether a space on the internal disk counts as one. Test spaces are
    /// on it, but their free space is replaced apart from the internal
    /// disk's.
    #[cfg(test)]
    same_disk: std::sync::atomic::AtomicBool,
    /// Leases whose walks run out of time, by ID, after this many walks
    /// that do not. A place's key here makes measuring it run out of time.
    #[cfg(test)]
    slow: std::sync::Mutex<HashMap<String, usize>>,
    /// Runs once in `reap_one`, between the walk without the lock and
    /// taking it.
    #[cfg(test)]
    before_lock: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
    /// If set, gets each walk's limit, and whether the lock that `lease`
    /// waits for was held.
    #[cfg(test)]
    walks: std::sync::Mutex<Option<Walks>>,
}

impl Store {
    /// The store at `SUBLET_HOME`, or `~/.sublet`.
    pub fn open() -> Result<Self> {
        let root = Self::configured()?;
        Self::at(&root).map_err(|e| explain_denied(e, &root))
    }

    fn configured() -> Result<PathBuf> {
        Ok(match env::var_os("SUBLET_HOME").filter(|v| !v.is_empty()) {
            Some(root) => PathBuf::from(root),
            None => home()?.join(".sublet"),
        })
    }

    /// Opens the store only if it exists, so that looking creates nothing.
    pub fn open_existing() -> Result<Option<Self>> {
        let root = Self::configured()?;
        if !Self::is_present(&root)? {
            return Ok(None);
        }
        Self::open().map(Some)
    }

    /// Whether a store exists. Another kind of folder is an error.
    fn is_present(root: &Path) -> Result<bool> {
        ensure!(
            root.is_absolute(),
            "the sublet folder must be an absolute path"
        );
        match fs::read_dir(root) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e).with_context(|| format!("read {}", root.display())),
            Ok(entries) => {
                let is_ours =
                    || fs::read_to_string(root.join(MARKER)).is_ok_and(|text| text == MARKER_TEXT);
                for entry in entries {
                    let name = entry?.file_name();
                    // Checked again, because another process may create it now.
                    ensure!(
                        is_before_marker(&name.to_string_lossy()) || is_ours(),
                        "{} exists and is not a sublet folder",
                        root.display()
                    );
                }
                Ok(is_ours())
            }
        }
    }

    /// Opens a store, creating it when the folder is missing or empty. Any
    /// other folder is refused, so a wrong path cannot be taken over.
    pub fn at(root: &Path) -> Result<Self> {
        ensure!(
            root.is_absolute(),
            "the sublet folder must be an absolute path"
        );
        let parent = root.parent().context("the sublet folder cannot be /")?;
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
        make_dir(root)?;
        let root = root.canonicalize()?;
        let marker = root.join(MARKER);
        let is_ours = || fs::read_to_string(&marker).is_ok_and(|text| text == MARKER_TEXT);
        if !is_ours() {
            // Only names this function writes before the marker may be present.
            for entry in fs::read_dir(&root)? {
                let name = entry?.file_name();
                // Another process may be creating the store.
                if is_ours() {
                    break;
                }
                ensure!(
                    is_before_marker(&name.to_string_lossy()),
                    "{} exists and is not a sublet folder",
                    root.display()
                );
            }
            write_atomic(&marker, MARKER_TEXT.as_bytes(), 0o600)?;
            // This takes about ten seconds, so do not wait for it.
            let _ = Command::new("/usr/bin/tmutil")
                .arg("addexclusion")
                .arg(&root)
                // It must not keep the disk of the current folder busy.
                .current_dir("/")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
        // An agent's sandbox may forbid this even when it would change nothing.
        if fs::metadata(&root)?.permissions().mode() & 0o7777 != 0o700 {
            fs::set_permissions(&root, Permissions::from_mode(0o700))
                .with_context(|| format!("make {} private", root.display()))?;
        }
        let spotlight = root.join(".metadata_never_index");
        if !spotlight.exists() {
            write_atomic(&spotlight, b"", 0o600)
                .with_context(|| format!("write {}", spotlight.display()))?;
        }
        let store = Self {
            root,
            idle_cap: None,
            only: None,
            limits: None,
            stop: None,
            walked: Default::default(),
            #[cfg(test)]
            skew: 0.into(),
            #[cfg(test)]
            reserve: 0.into(),
            #[cfg(test)]
            free: u64::MAX.into(),
            #[cfg(test)]
            space_free: u64::MAX.into(),
            #[cfg(test)]
            same_disk: false.into(),
            #[cfg(test)]
            slow: Default::default(),
            #[cfg(test)]
            before_lock: Default::default(),
            #[cfg(test)]
            walks: Default::default(),
        };
        for dir in [store.leases(), store.records(), store.left(), store.trash()] {
            make_dir(&dir)?;
        }
        Ok(store)
    }

    /// Treats every lease as if its lifespan were at most `idle`, so that
    /// `reap` ends folders unused for that long.
    pub fn cap_idle(mut self, idle: u64) -> Self {
        self.idle_cap = Some(idle);
        self
    }

    /// The same store, with lifespans capped as `cap_idle` does.
    pub fn capped(&self, idle: u64) -> Self {
        Self {
            root: self.root.clone(),
            idle_cap: Some(idle),
            only: self.only.clone(),
            limits: self.limits,
            stop: self.stop.clone(),
            walked: Default::default(),
            #[cfg(test)]
            skew: self.skew.load(Ordering::Relaxed).into(),
            #[cfg(test)]
            reserve: self.reserve.load(Ordering::Relaxed).into(),
            #[cfg(test)]
            free: self.free.load(Ordering::Relaxed).into(),
            #[cfg(test)]
            space_free: self.space_free.load(Ordering::Relaxed).into(),
            #[cfg(test)]
            same_disk: self.same_disk.load(Ordering::Relaxed).into(),
            #[cfg(test)]
            slow: self.slow.lock().unwrap().clone().into(),
            #[cfg(test)]
            before_lock: Default::default(),
            #[cfg(test)]
            walks: Default::default(),
        }
    }

    /// Limits `reap` to these folders, such as those a dry run found. Each
    /// is still checked, and stays unless it is still due.
    pub fn only(mut self, folders: HashSet<Target>) -> Self {
        self.only = Some(folders);
        self
    }

    /// Lets `stop` end a dry run early, with an error.
    pub fn stopped_by(mut self, stop: std::sync::Arc<std::sync::atomic::AtomicBool>) -> Self {
        self.stop = Some(stop);
        self
    }

    fn check_stop(&self) -> Result<()> {
        let stop = self.stop.as_ref();
        ensure!(
            !stop.is_some_and(|stop| stop.load(std::sync::atomic::Ordering::Relaxed)),
            "canceled"
        );
        Ok(())
    }

    /// Whether another cleanup runs now, so that nothing else can delete.
    pub fn is_reaping(&self) -> bool {
        self.lock_file("reap.lock")
            .is_ok_and(|file| matches!(file.try_lock(), Err(TryLockError::WouldBlock)))
    }

    /// Gives cleanup these measuring limits instead of the usual ones.
    pub fn with_limits(mut self, limits: Limits) -> Self {
        self.limits = Some(limits);
        self
    }

    /// The store for `sublet reap`: a scheduled run gets cleanup's longer
    /// limits, and one that someone started keeps the usual ones. A
    /// scheduled run also leaves alone the spaces that macOS may be holding,
    /// as `pending` says.
    pub fn for_reap(self, scheduled: bool) -> Self {
        match scheduled {
            true => {
                // Without the spaces, no space is used at all.
                if let Ok(spaces) = self.spaces() {
                    pending::watch(&self.root, &spaces, self.now());
                }
                self.with_limits(Limits::scheduled())
            }
            false => self,
        }
    }

    /// Whether scheduled cleanup has used up its time for this run.
    fn out_of_time(&self) -> bool {
        self.limits
            .is_some_and(|limits| Instant::now() >= limits.end)
    }

    /// How long cleanup may walk a lease's folder now, as `scan_limited`
    /// takes it. A folder in the sublet folder keeps having no limit.
    fn cleanup_walk(&self, lease: &Lease) -> Option<Duration> {
        let limits = self.limits.filter(|_| lease.space.is_some())?;
        Some(Limits::now(limits.folder, SCAN_LIMIT, limits.until))
    }

    /// How long measuring all folders of a place, by space ID or
    /// `usage::LOCAL_KEY`, may take now. A place that cleanup's longer limit
    /// was not enough for gets it again only after `usage::REFRESH`, so that
    /// a busy disk is not walked in every run.
    fn used_limit(&self, key: &str, now: u64) -> Duration {
        match self.limits {
            Some(_)
                if usage::slow_age(&self.root, key, now)
                    .is_some_and(|age| age < usage::REFRESH) =>
            {
                USED_LIMIT
            }
            Some(limits) => Limits::now(limits.place, USED_LIMIT, limits.until),
            None => USED_LIMIT,
        }
    }

    /// Whether `only` lets a reap consider the lease.
    fn may_reap(&self, lease: &Lease) -> bool {
        self.only.as_ref().is_none_or(|only| {
            only.iter()
                .any(|(id, left, _)| *id == lease.id && *left == lease.left)
        })
    }

    /// Moves the clock forward by `seconds`.
    #[cfg(test)]
    pub fn advance(&self, seconds: u64) {
        self.skew.fetch_add(seconds, Ordering::Relaxed);
    }

    #[cfg(not(test))]
    fn now(&self) -> u64 {
        scan::now()
    }

    #[cfg(test)]
    fn now(&self) -> u64 {
        scan::now() + self.skew.load(Ordering::Relaxed)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn leases(&self) -> PathBuf {
        self.root.join("leases")
    }

    fn records(&self) -> PathBuf {
        self.root.join("records")
    }

    /// Records of folders that their lease no longer uses.
    fn left(&self) -> PathBuf {
        self.root.join("left")
    }

    fn trash(&self) -> PathBuf {
        self.root.join("trash")
    }

    #[cfg(not(test))]
    fn reserve(&self) -> u64 {
        space::RESERVE
    }

    #[cfg(test)]
    fn reserve(&self) -> u64 {
        self.reserve.load(Ordering::Relaxed)
    }

    pub fn spaces(&self) -> Result<Vec<Space>> {
        space::load(&self.root)
    }

    /// The internal disk's free space.
    #[cfg(not(test))]
    fn raw_free(&self) -> Result<u64> {
        space::free(&self.root)
    }

    #[cfg(test)]
    fn raw_free(&self) -> Result<u64> {
        match self.free.load(Ordering::Relaxed) {
            u64::MAX => space::free(&self.root),
            free => Ok(free),
        }
    }

    /// The internal disk's free space, plus what cleanup deleted there, in
    /// the sublet folder or on a space, that Time Machine's local snapshots
    /// may still hold.
    fn local_free(&self, now: u64) -> Result<u64> {
        let free = self.raw_free()?;
        let pending =
            usage::freed(&self.root, usage::LOCAL_KEY).map_or(0, |freed| freed.pending(free, now));
        Ok(free.saturating_add(pending))
    }

    /// A space's free space.
    #[cfg(not(test))]
    fn raw_space_free(&self, space: &Space) -> Result<u64> {
        space.free()
    }

    #[cfg(test)]
    fn raw_space_free(&self, space: &Space) -> Result<u64> {
        match self.space_free.load(Ordering::Relaxed) {
            u64::MAX => space.free(),
            free => Ok(free),
        }
    }

    /// A space's free space, plus what cleanup deleted on its disk that
    /// snapshots may still hold.
    fn space_free(&self, space: &Space, now: u64) -> Result<u64> {
        let free = self.raw_space_free(space)?;
        let key = self.freed_key(space)?;
        let pending = usage::freed(&self.root, key).map_or(0, |freed| freed.pending(free, now));
        Ok(free.saturating_add(pending))
    }

    /// The key under which cleanup saves what it deleted on `space`. A space
    /// on the internal disk shares the sublet folder's, so that each counts
    /// what the other deleted, and a rise in free space is taken from those
    /// bytes only once.
    fn freed_key<'a>(&self, space: &'a Space) -> Result<&'a str> {
        Ok(match self.on_internal_disk(space)? {
            true => usage::LOCAL_KEY,
            false => &space.id,
        })
    }

    #[cfg(not(test))]
    fn on_internal_disk(&self, space: &Space) -> Result<bool> {
        space.guard_light(|| space::same_disk(&space.path, &self.root))
    }

    #[cfg(test)]
    fn on_internal_disk(&self, space: &Space) -> Result<bool> {
        Ok(self.same_disk.load(Ordering::Relaxed) && space::same_disk(&space.path, &self.root)?)
    }

    /// The free space to keep on the internal disk. Tests do not depend on
    /// the machine's free space unless they set a floor.
    fn floor(&self) -> Result<u64> {
        let local = space::load_local(&self.root)?;
        if cfg!(test) && local.min_free.is_none() {
            return Ok(0);
        }
        Ok(local.min_free(space::disk_size(&self.root)?))
    }

    /// The most bytes the folders in the sublet folder should use.
    pub fn local_limit(&self) -> Result<Option<u64>> {
        Ok(space::load_local(&self.root)?.limit(!self.spaces()?.is_empty()))
    }

    /// Fails unless a folder may be in the sublet folder. The floor applies to
    /// every lease there, and the limit only to one that is new there.
    /// `skipped` says why each space was passed over.
    fn check_local(&self, renewal: bool, skipped: &[String], now: u64) -> Result<()> {
        let others = match skipped.is_empty() {
            true => String::new(),
            false => format!(", and {}", skipped.join(", and ")),
        };
        let free = self.local_free(now)?;
        let floor = self.floor()?;
        if free < floor {
            bail!(
                "nothing was leased, because the internal disk has {} free and Sublet keeps {} \
                 free there{others}. Tell the user",
                text::bytes(free),
                text::bytes(floor)
            );
        }
        if renewal {
            return Ok(());
        }
        let Some(limit) = self.local_limit()? else {
            return Ok(());
        };
        // A folder that cannot be measured does not make it full.
        let Some(used) = self.total_for_lease(None, now) else {
            return Ok(());
        };
        if used >= limit {
            bail!(
                "nothing was leased, because leases on the internal disk use {} and their limit \
                 is {}{others}. Tell the user",
                text::bytes(used),
                text::bytes(limit)
            );
        }
        Ok(())
    }

    /// The space that has the lease's folder, or `None` for the sublet folder.
    pub fn space(&self, lease: &Lease) -> Result<Option<Space>> {
        let Some(id) = &lease.space else {
            return Ok(None);
        };
        self.spaces()?
            .into_iter()
            .find(|space| space.id == *id)
            .map(Some)
            .with_context(|| format!("the storage space of {} is not known", lease.id))
    }

    /// The folder of leased folders that has this lease.
    pub fn leases_of(&self, lease: &Lease) -> Result<PathBuf> {
        Ok(match self.space(lease)? {
            Some(space) => space.leases(),
            None => self.leases(),
        })
    }

    fn trash_of(&self, lease: &Lease) -> Result<PathBuf> {
        Ok(match self.space(lease)? {
            Some(space) => space.trash(),
            None => self.trash(),
        })
    }

    pub fn path(&self, lease: &Lease) -> Result<PathBuf> {
        Ok(self.leases_of(lease)?.join(&lease.id))
    }

    /// Fails unless the lease's disk is there. Without this, a disconnected
    /// disk looks like a deleted folder.
    pub fn verify(&self, lease: &Lease) -> Result<()> {
        match self.space(lease)? {
            Some(space) => space.check(),
            None => Ok(()),
        }
    }

    fn record(&self, lease: &Lease) -> PathBuf {
        match lease.left {
            true => self.left_record(lease.space.as_deref(), &lease.id),
            false => self.records().join(format!("{}.json", lease.id)),
        }
    }

    /// The record of a folder left on a space, or in the sublet folder when
    /// `space` is `None`.
    fn left_record(&self, space: Option<&str>, id: &str) -> PathBuf {
        let place = space.unwrap_or(LOCAL);
        self.left().join(format!("{place}-{id}.json"))
    }

    /// What the leased folders and the trash on a space use, or on the sublet
    /// folder when `space` is `None`. Fails on the first folder that cannot
    /// be measured within `USED_LIMIT` overall, or cleanup's own limit.
    pub fn used(&self, space: Option<&Space>, now: u64) -> Result<u64> {
        let (mut leases, _) = self.list()?;
        leases.extend(self.list_left()?.0);
        let place = space.map(|space| &space.id);
        let dir = space.map_or_else(|| self.leases(), Space::leases);
        // What could not be removed still takes up space.
        let trash = space.map_or_else(|| self.trash(), Space::trash);
        let mut paths: Vec<(PathBuf, bool)> = leases
            .iter()
            .filter(|lease| lease.space.as_ref() == place)
            .map(|lease| (dir.join(&lease.id), true))
            .collect();
        paths.push((trash, false));
        let key = space.map_or(usage::LOCAL_KEY, |space| &space.id);
        let limit = self.used_limit(key, now);
        let deadline = Instant::now() + limit;
        let on_space = space.is_some();
        let (mut bytes, mut error) = (0_u64, None);
        #[cfg(test)]
        if self.slow.lock().unwrap().contains_key(key) {
            error = Some(anyhow::Error::new(scan::TooSlow::default()));
            paths.clear();
        }
        run::each(
            &paths,
            run::MEASURERS,
            |(path, may_be_missing)| {
                on(place, || {
                    measure(path, *may_be_missing, now, deadline, on_space)
                })
            },
            |_, result| match result {
                Ok(size) => {
                    bytes = bytes.saturating_add(size);
                    true
                }
                Err(e) => {
                    error = Some(e);
                    false
                }
            },
        );
        match error {
            Some(e) => {
                if limit > USED_LIMIT && scan::is_too_slow(&e) {
                    usage::record_slow(&self.root, key, now);
                }
                Err(e)
            }
            None => Ok(bytes),
        }
    }

    /// Measures a folder for a list. One that takes long gives its last walk
    /// and when that was, if there is one.
    pub fn scan_for_list(
        &self,
        lease: &Lease,
        saved: &BTreeMap<String, Saved>,
        now: u64,
    ) -> Result<(Scan, Option<u64>)> {
        let saved = saved.get(&lease.id).filter(|saved| {
            let folder = self.folder(lease).ok().flatten();
            !lease.left && !saved.partial && is_same_folder(saved.folder, folder)
        });
        let Some(saved) = saved else {
            return Ok((self.scan(lease, now)?, None));
        };
        match self.scan_within(lease, now, Some(LIST_WALK)) {
            Ok(scan) => Ok((scan, None)),
            Err(e) if scan::is_too_slow(&e) => {
                let seen = scan::seen_before_stop(&e).unwrap_or(0);
                let scan = Scan {
                    bytes: saved.bytes,
                    own: saved.bytes,
                    newest: saved.newest.max(seen),
                };
                Ok((scan, Some(saved.at)))
            }
            Err(e) => Err(e),
        }
    }

    /// Whether a space can take a new folder. The error says why not.
    fn has_room(&self, space: &Space, now: u64) -> Result<(), String> {
        check_space(space).map_err(|e| short(space, &e))?;
        let floor = space.min_free(self.reserve());
        if self.space_free(space, now).map_err(|e| short(space, &e))? < floor {
            return Err(format!(
                "storage space {} is below its floor of {} free",
                space.name,
                text::bytes(floor)
            ));
        }
        let Some(limit) = space.limit else {
            return Ok(());
        };
        // Its folders cannot use more than the whole disk does.
        if space
            .guard_light(|| space::disk_used(&space.path))
            .is_ok_and(|used| used < limit)
        {
            return Ok(());
        }
        let over = || {
            Err(format!(
                "storage space {} is over its limit of {}",
                space.name,
                text::bytes(limit)
            ))
        };
        match self.total_for_lease(Some(space), now) {
            Some(used) if used >= limit => over(),
            // A folder that cannot be measured does not make it full.
            _ => Ok(()),
        }
    }

    /// What the folders of a place use, for a `lease` call, which an agent
    /// waits for. `None` means that it is not known.
    fn total_for_lease(&self, space: Option<&Space>, now: u64) -> Option<u64> {
        let key = space.map_or(usage::LOCAL_KEY, |space| &space.id);
        if let Some(used) = usage::place(&self.root, key, now) {
            return Some(used);
        }
        let old = || {
            usage::last_place(&self.root, key)
                .filter(|(_, at)| now.saturating_sub(*at) < OLD_TOTAL)
                .map(|(bytes, _)| bytes)
        };
        // An earlier call or cleanup just ran out of time.
        if usage::slow_age(&self.root, key, now).is_some_and(|age| age < usage::REFRESH) {
            return old();
        }
        let (measuring, started) = (usage::mark(&self.root), Instant::now());
        match self.used(space, now) {
            Ok(used) => {
                if started.elapsed() > SLOW_TOTAL {
                    usage::record(&self.root, measuring, &[(key.into(), used)], &[], now);
                }
                Some(used)
            }
            Err(e) => {
                if scan::is_too_slow(&e) {
                    usage::record_slow(&self.root, key, now);
                }
                old()
            }
        }
    }

    /// Where a folder goes: the first space that is available and not full, or
    /// the sublet folder. `current` is where the folder of `lease_id` is now.
    fn pick(&self, lease_id: &str, current: Option<&Option<String>>) -> Result<Placement> {
        let spaces = self.spaces()?;
        let mut moved = None;
        let mut skipped = Vec::new();
        if let Some(current) = current {
            let Some(id) = current else {
                let placement = self.pick_from_local(lease_id, &spaces);
                if placement.space.is_none() {
                    self.check_local(true, &placement.skipped, self.now())?;
                }
                return Ok(placement);
            };
            let space = spaces
                .iter()
                .find(|space| space.id == *id)
                .context("the storage space of this lease is not known")?;
            // A lease leaves a space only when the space would not take a
            // new folder either, and a floor above 1 GB does not move it:
            // cleanup frees that space from quiet folders instead.
            let keep = self.reserve().min(space.min_free(self.reserve()));
            let ready = check_space(space)
                .map_err(|e| short(space, &e))
                .and_then(|()| match self.space_free(space, self.now()) {
                    Ok(free) if free >= keep => Ok(()),
                    Ok(_) => Err(format!("storage space {} is almost full", space.name)),
                    Err(e) => Err(short(space, &e)),
                });
            match ready {
                Ok(()) => {
                    return Ok(Placement {
                        space: Some(id.clone()),
                        moved: None,
                        skipped,
                    });
                }
                Err(why) => {
                    skipped.push(why.clone());
                    moved = Some(why);
                }
            }
        }
        let now = self.now();
        for space in &spaces {
            if moved.is_some() && current.is_some_and(|id| id.as_deref() == Some(&space.id)) {
                continue;
            }
            match self.has_room(space, now) {
                Ok(()) => {
                    return Ok(Placement {
                        space: Some(space.id.clone()),
                        moved,
                        skipped: Vec::new(),
                    });
                }
                Err(why) => skipped.push(why),
            }
        }
        // Moving to a disk that is just as full would only lose the files.
        if let Some(Some(id)) = current
            && self.raw_free()? < self.reserve().max(self.floor()?)
            && spaces
                .iter()
                .any(|space| space.id == *id && space.check_writable().is_ok())
        {
            return Ok(Placement {
                space: Some(id.clone()),
                moved: None,
                skipped: Vec::new(),
            });
        }
        // Taking back the folder it left here adds nothing.
        let taken_back = current.is_some() && self.left_record(None, lease_id).exists();
        self.check_local(taken_back, &skipped, now)?;
        Ok(Placement {
            space: None,
            moved,
            skipped,
        })
    }

    /// Where a lease in the sublet folder goes: the first space with room,
    /// unless a process uses its folder or it holds a git checkout. Otherwise
    /// it stays.
    fn pick_from_local(&self, id: &str, spaces: &[Space]) -> Placement {
        let now = self.now();
        let mut skipped = Vec::new();
        let old = self.leases().join(id);
        for space in spaces {
            if let Err(why) = self.has_room(space, now) {
                skipped.push(why);
                continue;
            }
            // A checkout can hold work that exists nowhere else.
            if has_checkout(&old) {
                skipped.push(format!(
                    "it has a git checkout, so it does not move to storage space {} by itself; \
                     push its work and release it to start over there",
                    space.name
                ));
                break;
            }
            match procs::in_use(&self.leases()) {
                Ok(busy) => match busy.get(id) {
                    None => {
                        return Placement {
                            space: Some(space.id.clone()),
                            moved: Some(format!(
                                "it moved from the internal disk to storage space {}. The old \
                                 folder, {}, is deleted after an hour without use",
                                space.name,
                                old.display()
                            )),
                            skipped,
                        };
                    }
                    Some(process) => skipped.push(format!(
                        "it is in use by {process}, so it moves to storage space {} at a later \
                         lease call",
                        space.name
                    )),
                },
                Err(e) => {
                    skipped.push(format!(
                        "Sublet could not check whether it is in use: {e:#}"
                    ));
                }
            }
            break;
        }
        Placement {
            space: None,
            moved: None,
            skipped,
        }
    }

    /// Drops the records of a space's folders. The caller holds the lock.
    pub fn forget_space(&self, id: &str, forget: bool) -> Result<usize> {
        let (mut leases, bad) = self.list()?;
        let (left, bad_left) = self.list_left()?;
        ensure!(
            bad.is_empty() && bad_left.is_empty(),
            "some records cannot be read, so it is not known which space they use"
        );
        let here = |lease: &Lease| lease.space.as_deref() == Some(id);
        leases.retain(here);
        let waiting = left.iter().filter(|lease| here(lease)).count();
        ensure!(
            forget || leases.is_empty(),
            "it has leases; release them first, or use --forget to leave the folders there"
        );
        ensure!(
            forget || waiting == 0,
            "it has old folders that cleanup will delete after an hour without use; try again \
             then, or use --forget to leave them there"
        );
        for lease in &leases {
            fs::remove_file(self.record(lease))?;
        }
        // Also those that a lease made invisible.
        for entry in fs::read_dir(self.left())? {
            let entry = entry?;
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with(&format!("{id}-"))
            {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(leases.len() + waiting)
    }

    fn lock_file(&self, name: &str) -> Result<File> {
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(self.root.join(name))
            .with_context(|| format!("open {name}"))
            .map_err(|e| explain_denied(e, &self.root))
    }

    /// The lock that orders leasing and deletion. Dropping it unlocks.
    pub fn lock(&self) -> Result<File> {
        let file = self.lock_file("lock")?;
        file.lock()?;
        Ok(file)
    }

    /// The same lock, if it comes free within `limit`.
    fn lock_within(&self, limit: Duration) -> Result<Option<File>> {
        let file = self.lock_file("lock")?;
        let deadline = Instant::now() + limit;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Some(file)),
                Err(TryLockError::WouldBlock) if Instant::now() >= deadline => return Ok(None),
                Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(10)),
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
        }
    }

    /// The project that contains `cwd`, and the name of the lease that contains
    /// it, if any. Inside a leased folder, that is the lease's own project,
    /// except inside a repository that was cloned there.
    fn project(&self, cwd: &Path) -> Result<(PathBuf, Option<String>)> {
        let cwd = cwd.canonicalize().context("read the current folder")?;
        let spaces = self.spaces()?;
        let root = [&self.root]
            .into_iter()
            .chain(spaces.iter().map(|space| &space.path))
            .find(|root| cwd.starts_with(root));
        let Some(root) = root else {
            return Ok((project_root(&cwd)?, None));
        };
        let leases = root.join("leases");
        let inside = cwd.strip_prefix(&leases).ok();
        let id = inside
            .and_then(|path| path.iter().next())
            .and_then(|id| id.to_str())
            .context("this folder belongs to sublet itself")?;
        if let Some(clone) = git_root(&cwd).filter(|dir| dir.starts_with(leases.join(id))) {
            return Ok((clone.to_path_buf(), None));
        }
        let lease = self.load(id)?;
        Ok((lease.project, Some(lease.name)))
    }

    /// The project that contains `cwd`, and the name of the lease there,
    /// for a run.
    pub fn project_of(&self, cwd: &Path) -> Result<(PathBuf, Option<String>)> {
        // A command can run in a folder of sublet's that has no record, so
        // that folder is then its project.
        self.project(cwd).or_else(|e| match cwd.canonicalize() {
            Ok(cwd) => Ok((cwd, None)),
            Err(_) => Err(e),
        })
    }

    /// The ID for a name in the project that contains `cwd`.
    pub fn find(&self, cwd: &Path, name: &str) -> Result<String> {
        let (project, _) = self.project(cwd)?;
        let id = make_id(&project, name);
        match self.load(&id) {
            Err(e) if is_missing(&e) => {
                bail!("no lease named {name:?} for {}", project.display())
            }
            result => result.map(|_| id),
        }
    }

    /// Leases a folder for the project that contains `cwd`.
    #[cfg(test)]
    pub fn lease(
        &self,
        cwd: &Path,
        name: Option<&str>,
        idle: Option<u64>,
        until: Option<Until>,
    ) -> Result<(Lease, PathBuf)> {
        let leased = self.lease_as(cwd, name, idle, until, None, None)?;
        Ok((leased.lease, leased.path))
    }

    /// Leases a folder.
    pub fn lease_as(
        &self,
        cwd: &Path,
        name: Option<&str>,
        idle: Option<u64>,
        until: Option<Until>,
        max: Option<u64>,
        agent: Option<String>,
    ) -> Result<Leased> {
        let (project, inside) = self.project(cwd)?;
        let name = name.or(inside.as_deref()).unwrap_or("default");
        ensure!(
            (1..=64).contains(&name.chars().count()) && !name.chars().any(char::is_control),
            "a name must have 1 to 64 characters and no control characters"
        );
        ensure!(!name.trim().is_empty(), "a name must not be blank");
        ensure!(max != Some(0), "a max must be more than 0");
        ensure!(
            project.to_str().is_some(),
            "the project path is not valid UTF-8"
        );
        let id = make_id(&project, name);
        // Read the branch before taking the lock, which others wait for.
        let mut wanted = match until {
            Some(until) => until == Until::Merge,
            None => self.load(&id).is_ok_and(|lease| lease.merge.is_some()),
        };
        let mut tries = 0;
        let (_lock, existing, bound, picked) = loop {
            let bound = wanted.then(|| merge::bind(&project, self.now()));
            // Looking at disks can be slow too.
            let before = self.load(&id).ok().map(|lease| lease.space);
            let picked = self.pick(&id, before.as_ref())?;
            let lock = self.lock()?;
            let existing = match self.load(&id) {
                Ok(lease) => Some(lease),
                Err(e) if is_missing(&e) => None,
                Err(e) => return Err(e),
            };
            let is_merge = match until {
                Some(until) => until == Until::Merge,
                None => existing.as_ref().is_some_and(|lease| lease.merge.is_some()),
            };
            // Another call turned merges on meanwhile.
            if is_merge && bound.is_none() {
                wanted = true;
                continue;
            }
            // Another call leased or moved it, or removed the space.
            let known = match &picked.space {
                Some(id) => self.spaces()?.iter().any(|space| space.id == *id),
                None => true,
            };
            if existing.as_ref().map(|lease| lease.space.clone()) != before || !known {
                continue;
            }
            // The disk went away meanwhile, so choose again.
            if tries < 3
                && let Some(id) = &picked.space
                && let Some(space) = self.spaces()?.iter().find(|space| space.id == *id)
                && space.check().is_err()
            {
                tries += 1;
                continue;
            }
            break (lock, existing, bound.filter(|_| is_merge), picked);
        };
        let was_merge = existing.as_ref().is_some_and(|lease| lease.merge.is_some());
        let mut note = None;
        let merge = match bound {
            None => None,
            Some(Ok(mut binding)) => {
                let old = existing
                    .as_ref()
                    .and_then(|l| l.merge.as_ref()?.binding.as_ref());
                if let Some(old) = old.filter(|old| old.same_branch(&binding)) {
                    binding.since = old.since;
                }
                if let Some(old) = old {
                    // The clock can repeat itself.
                    binding.stamp = binding.stamp.max(old.stamp.saturating_add(1));
                }
                Some(Some(binding))
            }
            Some(Err(e)) => {
                note = Some(format!("{e:#}"));
                // A lease that tracks merges goes on to, once it can again.
                was_merge.then_some(None)
            }
        };
        let kept = existing.as_ref().map(|lease| lease.idle);
        let old_before = existing.as_ref().and_then(|l| l.merge.as_ref()?.before);
        let current = kept.unwrap_or(duration::DEFAULT);
        // A merge lease has a longer default, which ends with it.
        let (idle, before) = match (idle, was_merge, merge.is_some()) {
            (Some(idle), _, _) => (idle, None),
            (None, false, true) => (current.max(MERGE_DEFAULT), Some(current)),
            (None, true, true) => (current, old_before),
            (None, true, false) => (old_before.unwrap_or(current), None),
            (None, false, false) => (current, None),
        };
        let merge = merge.map(|binding| Merge { before, binding });
        let lease = Lease {
            version: VERSION,
            id,
            project,
            name: name.into(),
            idle,
            last_lease: self.now(),
            agent: agent.or(existing.as_ref().and_then(|lease| lease.agent.clone())),
            merge,
            space: picked.space,
            max: max.or(existing.as_ref().and_then(|lease| lease.max)),
            left: false,
        };
        self.verify(&lease)?;
        let path = self.path(&lease)?;
        // This folder may have been left there earlier.
        let left = Lease {
            left: true,
            ..lease.clone()
        };
        let left = self.record(&left).exists();
        let is_here = existing
            .as_ref()
            .is_some_and(|old| old.space == lease.space);
        let known = left || is_here;
        let has_files = left && self.folder(&lease)?.is_some();
        let target = path.clone();
        let prepare = move || {
            make_dir(&target)?;
            // Without a record, sublet cannot know who made a folder. An empty
            // one can be left by an interrupted call and has nothing to lose.
            ensure!(
                known || fs::read_dir(&target)?.next().is_none(),
                "{} has files but no lease record; move it away or use another --name",
                target.display()
            );
            Ok(())
        };
        match lease.space {
            Some(_) => run::limited(space::LIMIT, prepare)?,
            None => prepare()?,
        }
        let moving = existing.as_ref().filter(|old| old.space != lease.space);
        if let Some(old) = moving {
            // First, so that a crash cannot lose track of the old folder.
            self.save(&self.leave(old))?;
        }
        if !known {
            if let Err(e) = self.save(&lease) {
                // Only succeeds when the folder is still empty.
                let remove = move || Ok(fs::remove_dir(path)?);
                let _ = run::limited(space::LIMIT, remove);
                return Err(e);
            }
        } else {
            self.save(&lease)?;
        }
        if left {
            // The folder is in use again. If this fails, the record is ignored.
            let _ = fs::remove_file(self.record(&Lease {
                left: true,
                ..lease.clone()
            }));
        }
        let skipped = match lease.space {
            None => picked.skipped,
            Some(_) => Vec::new(),
        };
        // Only cleanup measures folders. A new folder has no size yet. A size
        // is saved by lease ID, so a folder taken back from another place
        // would get the size of the folder the lease just left.
        let size = is_here
            .then(|| usage::lease(&self.root, &lease.id, self.now()))
            .flatten();
        Ok(Leased {
            max: self.max_of(&lease).ok().flatten(),
            size,
            lease,
            path,
            untracked: note,
            moved: picked.moved,
            taken_back: has_files && !is_here,
            skipped,
        })
    }

    /// The record for a folder that its lease stops using now.
    fn leave(&self, lease: &Lease) -> Lease {
        Lease {
            left: true,
            idle: QUIET,
            last_lease: self.now(),
            merge: None,
            max: None,
            ..lease.clone()
        }
    }

    /// The cap that applies to a folder: the smaller of the lease's own and
    /// the default of its place. None for a folder its lease left.
    pub fn max_of(&self, lease: &Lease) -> Result<Option<u64>> {
        if lease.left {
            return Ok(None);
        }
        let place = match self.space(lease)? {
            Some(space) => space.max,
            None => space::load_local(&self.root)?.max(),
        };
        Ok(match (lease.max, place) {
            (Some(own), Some(place)) => Some(own.min(place)),
            (own, place) => own.or(place),
        })
    }

    /// Changes a lifespan if the lease still has the folder that was shown.
    pub fn set_idle(&self, id: &str, shown: Folder, idle: u64) -> Result<()> {
        ensure!(duration::is_valid(idle), "invalid lifespan");
        let _lock = self.lock()?;
        let mut lease = self.load(id)?;
        self.expect(&lease, shown)?;
        lease.idle = idle;
        if let Some(merge) = &mut lease.merge {
            merge.before = None;
        }
        lease.last_lease = self.now();
        self.save(&lease)
    }

    pub fn folder(&self, lease: &Lease) -> Result<Folder> {
        let path = self.path(lease)?;
        let meta = match lease.space {
            Some(ref id) => pending::guard_light(id, || {
                run::limited(space::LIMIT, move || Ok(fs::symlink_metadata(path)))
            })?,
            None => fs::symlink_metadata(path),
        };
        match meta {
            Ok(meta) => Ok(folder_of(&meta)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.verify(lease)?;
                Ok(None)
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Refuses to act on a folder that replaced the one shown.
    fn expect(&self, lease: &Lease, shown: Folder) -> Result<()> {
        ensure!(
            self.folder(lease)? == shown,
            "{} was replaced meanwhile; look again",
            lease.id
        );
        Ok(())
    }

    /// Every lease with what a person needs to recognize it.
    pub fn show(&self) -> Result<(Vec<Shown>, BadRecords)> {
        let mut away: HashSet<_> = self
            .spaces()?
            .into_iter()
            .filter(|space| space.check().is_err())
            .map(|space| Some(space.id))
            .collect();
        // The lock keeps a record and its folder together. Cleanup can hold it
        // for seconds, and a list that is wrong for a moment beats none: each
        // change checks the folder again.
        let (found, bad) = {
            let _lock = self.lock_within(SHOW_WAIT)?;
            let (leases, bad) = self.list()?;
            let mut found = Vec::new();
            for lease in leases {
                let folder = match away.contains(&lease.space) {
                    true => None,
                    false => self.folder(&lease).unwrap_or_else(|_| {
                        // Wait for each disk only once.
                        if self.verify(&lease).is_err() {
                            away.insert(lease.space.clone());
                        }
                        None
                    }),
                };
                found.push((folder, lease));
            }
            (found, bad)
        };
        let shown = found.into_iter().map(|(folder, lease)| Shown {
            folder,
            orphan: lease.is_orphan(),
            max: self.max_of(&lease).ok().flatten(),
            lease,
        });
        Ok((shown.collect(), bad))
    }

    fn save(&self, lease: &Lease) -> Result<()> {
        write_atomic(
            &self.record(lease),
            &serde_json::to_vec_pretty(lease)?,
            0o600,
        )
    }

    /// Reads a record and checks that it describes exactly this ID.
    fn load(&self, id: &str) -> Result<Lease> {
        ensure!(is_id(id), "{id:?} is not a lease ID");
        let path = self.records().join(format!("{id}.json"));
        let text = fs::read(&path).with_context(|| format!("no lease {id}"))?;
        Self::parse(id, &text).with_context(|| start_over(&path))
    }

    /// Reads the record of a folder that was left on a space, or in the sublet
    /// folder when `space` is `None`. One whose folder its lease uses again
    /// counts as missing.
    fn load_left(&self, space: Option<&str>, id: &str) -> Result<Lease> {
        ensure!(
            is_id(id) && space.is_none_or(is_id),
            "{id:?} is not a lease ID"
        );
        let path = self.left_record(space, id);
        let text = fs::read(&path).with_context(|| format!("no folder {id} was left"))?;
        let mut lease = Self::parse(id, &text).with_context(|| start_over(&path))?;
        ensure!(
            lease.space.as_deref() == space && lease.merge.is_none(),
            "the record for {id} is not valid"
        );
        match self.load(id) {
            Ok(current) if current.space == lease.space => {
                return Err(io::Error::from(io::ErrorKind::NotFound).into());
            }
            Ok(_) => {}
            Err(e) if is_missing(&e) => {}
            Err(e) => return Err(e),
        }
        lease.left = true;
        Ok(lease)
    }

    fn reload(&self, lease: &Lease) -> Result<Lease> {
        match lease.left {
            true => self.load_left(lease.space.as_deref(), &lease.id),
            false => self.load(&lease.id),
        }
    }

    fn parse(id: &str, text: &[u8]) -> Result<Lease> {
        let lease: Lease =
            serde_json::from_slice(text).with_context(|| format!("unreadable record for {id}"))?;
        ensure!(
            lease.version == VERSION
                && lease.id == id
                && make_id(&lease.project, &lease.name) == id
                && duration::is_valid(lease.idle)
                && lease.agent.as_deref().is_none_or(agent::is_valid)
                && lease.space.as_deref().is_none_or(is_id)
                && lease.max.is_none_or(|max| max > 0)
                && lease
                    .merge
                    .as_ref()
                    .and_then(|merge| merge.binding.as_ref())
                    .is_none_or(Binding::is_valid)
                && lease
                    .merge
                    .as_ref()
                    .and_then(|merge| merge.before)
                    .is_none_or(duration::is_valid),
            "the record for {id} is not valid"
        );
        Ok(lease)
    }

    /// Every lease, with unreadable records reported separately.
    pub fn list(&self) -> Result<(Vec<Lease>, BadRecords)> {
        Self::list_in(&self.records(), |id| self.load(id))
    }

    /// Every folder that its lease no longer uses.
    fn list_left(&self) -> Result<(Vec<Lease>, BadRecords)> {
        Self::list_in(&self.left(), |name| {
            if let Some(id) = name.strip_prefix(LOCAL).and_then(|id| id.strip_prefix('-')) {
                return self.load_left(None, id);
            }
            let (space, id) = name.split_at_checked(16).unwrap_or_default();
            self.load_left(Some(space), id.strip_prefix('-').unwrap_or_default())
        })
    }

    fn list_in(
        dir: &Path,
        load: impl Fn(&str) -> Result<Lease>,
    ) -> Result<(Vec<Lease>, BadRecords)> {
        let (mut leases, mut bad) = (Vec::new(), Vec::new());
        for entry in fs::read_dir(dir)? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if name.starts_with(".new-") || name == ".DS_Store" {
                continue;
            }
            let loaded = match name.strip_suffix(".json") {
                Some(id) => load(id),
                None => Err(anyhow!("not a lease record")),
            };
            match loaded {
                Ok(lease) => leases.push(lease),
                Err(e) if is_missing(&e) => {}
                Err(e) => bad.push((name, e)),
            }
        }
        leases.sort_by(|a, b| (&a.project, &a.name).cmp(&(&b.project, &b.name)));
        Ok((leases, bad))
    }

    /// Scans a lease's folder. A missing folder is empty.
    pub fn scan(&self, lease: &Lease, now: u64) -> Result<Scan> {
        self.scan_within(lease, now, None)
    }

    /// Like `scan`, but a walk that takes longer than `quick` fails with an
    /// error that `scan::is_too_slow` knows, even on the sublet folder.
    pub fn scan_within(&self, lease: &Lease, now: u64, quick: Option<Duration>) -> Result<Scan> {
        let walk = match lease.space {
            Some(_) => Some(quick.unwrap_or(SCAN_LIMIT).min(SCAN_LIMIT)),
            None => quick,
        };
        self.scan_limited(lease, now, walk)
    }

    /// Scans a lease's folder. A walk that takes longer than `walk` fails
    /// with an error that `scan::is_too_slow` knows. Without `walk`, a walk
    /// on a space has `SCAN_LIMIT`, and one in the sublet folder has none.
    fn scan_limited(&self, lease: &Lease, now: u64, walk: Option<Duration>) -> Result<Scan> {
        let path = self.path(lease)?;
        #[cfg(test)]
        if let Some(walks) = self.walks.lock().unwrap().as_mut() {
            let held = matches!(
                self.lock_file("lock")?.try_lock(),
                Err(TryLockError::WouldBlock)
            );
            let limit = match lease.space {
                Some(_) => Some(walk.unwrap_or(SCAN_LIMIT)),
                None => walk,
            };
            walks.push((limit, held));
        }
        #[cfg(test)]
        if let Some(left) = self.slow.lock().unwrap().get_mut(&lease.id) {
            match left.checked_sub(1) {
                Some(fewer) => *left = fewer,
                None => {
                    return Err(anyhow::Error::new(scan::TooSlow::default()))
                        .with_context(|| format!("measure {}", lease.id));
                }
            }
        }
        match self.folder(lease) {
            Ok(None) => Ok(Scan::default()),
            Err(e) => Err(e),
            _ if lease.space.is_some() => {
                self.verify(lease)?;
                {
                    let walk = walk.unwrap_or(SCAN_LIMIT);
                    let deadline = Instant::now() + walk;
                    // The walk's own deadline comes first, so that a slow walk
                    // is told apart from a disk that stopped answering.
                    let limit = walk + space::LIMIT;
                    on(lease.space.as_ref(), || {
                        run::limited(limit, move || scan::scan_until(&path, now, deadline))
                    })
                }
                .with_context(|| format!("measure {}", lease.id))
            }
            _ => match walk {
                Some(walk) => scan::scan_until(&path, now, Instant::now() + walk)
                    .with_context(|| format!("measure {}", lease.id)),
                None => scan::scan(&path, now),
            },
        }
    }

    /// Deletes one lease now.
    pub fn release(&self, id: &str) -> Result<Released> {
        self.release_if(id, |_, _| Ok(()))
    }

    /// Deletes one lease if it still has the folder that was shown.
    pub fn release_shown(&self, id: &str, shown: Folder) -> Result<Released> {
        self.release_if(id, |lease, is_away| match is_away {
            // Which folder it has cannot be seen.
            true => bail!("its storage space is not available; use `sublet release`"),
            false => self.expect(lease, shown),
        })
    }

    fn release_if(&self, id: &str, check: impl Fn(&Lease, bool) -> Result<()>) -> Result<Released> {
        let (bytes, trashed, space) = {
            let _lock = self.lock()?;
            let lease = self.load(id)?;
            if let Some(space) = self.space(&lease)?
                && let Err(e) = space.check()
            {
                check(&lease, true)?;
                self.save(&self.leave(&lease))?;
                fs::remove_file(self.record(&lease))?;
                return Ok(Released::Later(format!("{e:#}")));
            }
            let folder = self.folder(&lease)?;
            check(&lease, false)?;
            // Its size is only shown, so a folder that is too big to measure
            // quickly, or that has a subfolder nobody may read, still goes,
            // and its last size stands in.
            let bytes = match self.scan_limited(&lease, self.now(), Some(LOCKED_LIMIT)) {
                Ok(scan) => Some(scan.bytes),
                Err(e) if scan::is_too_slow(&e) || is_denied(&e) => None,
                // Such as another disk that is mounted in it.
                Err(e) => return Err(e),
            };
            if let Some(process) = procs::in_use(&self.leases_of(&lease)?)?.get(id) {
                bail!("{id} is in use by {process}");
            }
            (bytes, self.discard(&lease, folder)?, self.space(&lease)?)
        };
        Ok(match trashed {
            None => Released::Forgotten,
            Some(trashed) => match remove_on(space.as_ref(), &trashed) {
                Ok(()) => {
                    let key = space.as_ref().map_or(usage::LOCAL_KEY, |space| &space.id);
                    usage::forget(&self.root, key, Some(id), bytes, self.now());
                    Released::Deleted(bytes.unwrap_or_else(|| {
                        let saved = scans::load(&self.root);
                        saved.get(id).map_or(0, |saved| saved.bytes)
                    }))
                }
                Err(e) => Released::Trashed(format!("{e:#}")),
            },
        })
    }

    /// Deletes idle folders, and folders whose branch was merged. `report`
    /// receives each outcome as it happens.
    pub fn reap(
        &self,
        dry_run: bool,
        github: &mut GitHub,
        mut report: impl FnMut(Outcome),
    ) -> Result<()> {
        let _one_reap = if dry_run {
            None
        } else {
            let file = self.lock_file("reap.lock")?;
            match file.try_lock() {
                Ok(()) => Some(file),
                Err(TryLockError::WouldBlock) => bail!(REAP_BUSY),
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
        };
        self.take_back_runs(dry_run, &mut report);
        // Sizes measured from here on are saved unless a release changes them.
        let since = usage::mark(&self.root);
        let listed_at = self.now();
        // The sublet folder is finished before other disks are touched.
        let mut sizes = Vec::new();
        let mut gone = Gone::default();
        let start = self.raw_free().ok();
        let mut note = |outcome: Outcome| {
            gone.note(&outcome);
            report(outcome);
        };
        self.reap_part(false, dry_run, github, &mut sizes, &mut note)?;
        // Spaces must still be cleaned up.
        if let Err(e) = self.relieve(dry_run, start, &mut gone, &mut report) {
            report(kept(self.leases().display(), &e));
        }
        let mut note = |outcome: Outcome| {
            gone.note(&outcome);
            report(outcome);
        };
        let answered = self.reap_part(true, dry_run, github, &mut sizes, &mut note)?;
        // The usage totals must still be saved.
        if let Err(e) = self.relieve_spaces(dry_run, &answered, &mut gone, &mut report) {
            report(kept("storage spaces", &e));
        }
        // A deleted folder must not pass its size to a new one with its ID.
        sizes.retain(|(id, _)| !gone.has_current(id));
        let mut walked = std::mem::take(&mut *self.walked.lock().unwrap());
        if !dry_run {
            self.refresh_usage(since, &sizes, &gone.places);
            walked.retain(|id, _| !gone.has_current(id));
            if !walked.is_empty()
                && let Ok((leases, _)) = self.list()
            {
                let live = leases.iter().map(|lease| lease.id.as_str()).collect();
                // Only a head start is lost if this fails.
                let _ = scans::save(&self.root, walked, &live, listed_at);
            }
        }
        if let Some(reason) = &github.stopped {
            report(Outcome::Unchecked(reason.clone()));
        }
        Ok(())
    }

    /// Takes back runs whose processes are all gone. It holds only
    /// `runs.lock`, never the store's lock, so the two never wait on each
    /// other.
    fn take_back_runs(&self, dry_run: bool, report: &mut impl FnMut(Outcome)) {
        // Looking creates nothing.
        if !self.root.join(runs::DIR).is_dir() {
            return;
        }
        // It holds `runs.lock` for milliseconds, unless its holder was
        // stopped. Then the runs wait for the next cleanup, which is no
        // problem with any folder.
        let taken = Runs::open(&self.root).and_then(|runs| {
            match runs.try_lock(Duration::from_secs(5))? {
                Some(lock) => runs.tidy(&lock, self.now(), dry_run),
                None => Ok(Vec::new()),
            }
        });
        match taken {
            Ok(taken) => {
                for run in taken {
                    report(Outcome::TookBack { run, dry_run });
                }
            }
            Err(e) => report(kept("runs", &e)),
        }
    }

    /// Measures each place with a limit again once its total is old, so that
    /// a lease call rarely has to. Saves those totals with `sizes`, the sizes
    /// of leases measured in this run since `since`. `changed` has the places
    /// where folders were deleted, by space ID or `None`, so their totals are
    /// old now.
    fn refresh_usage(
        &self,
        since: usage::Mark,
        sizes: &[(String, u64)],
        changed: &HashMap<Option<String>, Bytes>,
    ) {
        let now = self.now();
        let measuring = usage::mark(&self.root);
        let spaces = self.spaces().unwrap_or_default();
        let local = self.local_limit().ok().flatten();
        let limited = spaces
            .iter()
            .filter(|space| {
                let Some(limit) = space.limit else {
                    return false;
                };
                // Its folders cannot use more than the whole disk does, so
                // below the limit nothing needs their total.
                let below = space.guard_light(|| space::disk_used(&space.path));
                space.check().is_ok() && !below.is_ok_and(|used| used < limit)
            })
            .map(|space| (space.id.clone(), Some(space)));
        let local = local.map(|_| (usage::LOCAL_KEY.to_string(), None));
        let mut measured = Vec::new();
        // A run out of time saves only the sizes it has.
        let places = local.into_iter().chain(limited);
        for (key, space) in places.filter(|_| !self.out_of_time()) {
            let changed = changed.contains_key(&space.map(|space| space.id.clone()));
            if !changed
                && usage::place_age(&self.root, &key, now).is_some_and(|age| age < usage::REFRESH)
            {
                continue;
            }
            if let Ok(bytes) = self.used(space, now) {
                measured.push((key, bytes));
            }
        }
        if !measured.is_empty() {
            usage::record(&self.root, measuring, &measured, &[], now);
        }
        if !sizes.is_empty() {
            usage::record(&self.root, since, &[], sizes, now);
        }
    }

    /// Deletes folders in the sublet folder while the internal disk is below
    /// its floor or over its limit. Only folders that are not in use and were
    /// not used for an hour go: left folders first, then the least recently
    /// used. `start` is the free space before the pass before, and `gone` is
    /// what that pass deleted, or would delete. `gone` gets what this
    /// deletes.
    ///
    /// Free space is not read again after a deletion, because Time Machine's
    /// local snapshots can keep deleted files for a day. So the bytes that
    /// free space does not show yet are saved for the next runs. Only bytes
    /// that deleting gives back count: not those of files linked from
    /// outside the folder or cloned from elsewhere, such as from a package
    /// cache.
    fn relieve(
        &self,
        dry_run: bool,
        start: Option<u64>,
        gone: &mut Gone,
        report: &mut impl FnMut(Outcome),
    ) -> Result<()> {
        let now = self.now();
        let free = self.raw_free()?;
        let saved = usage::freed(&self.root, usage::LOCAL_KEY);
        let earlier = saved.as_ref().map_or(0, |freed| freed.pending(free, now));
        // What the pass before deleted, beyond what free space rose by since.
        let before = gone
            .at(None)
            .freed
            .saturating_sub(free.saturating_sub(start.unwrap_or(free)));
        let free0 = free.saturating_add(earlier).saturating_add(before);
        let freed = self.relieve_from(None, dry_run, free0, gone, report)?;
        if !dry_run {
            // Each deletion counts for a day from when it happened.
            let record =
                usage::Freed::next(saved.as_ref(), free, now, before.saturating_add(freed));
            usage::record_freed(&self.root, usage::LOCAL_KEY, record);
        }
        Ok(())
    }

    /// Deletes folders on each space that answered in the pass before, while
    /// it is below its floor or over its limit, as `relieve` does in the
    /// sublet folder. `answered` has the free space of each of those spaces
    /// before that pass, by ID. A space that stops answering is skipped, as
    /// in the pass before.
    fn relieve_spaces(
        &self,
        dry_run: bool,
        answered: &HashMap<String, u64>,
        gone: &mut Gone,
        report: &mut impl FnMut(Outcome),
    ) -> Result<()> {
        for space in self.spaces()? {
            let Some(&start) = answered.get(&space.id) else {
                continue;
            };
            let Err(e) = self.relieve_space(&space, dry_run, start, gone, report) else {
                continue;
            };
            match space.check() {
                Err(away) => report(Outcome::Unavailable(format!("{away:#}"))),
                // A walk that ran out of time had a disk that answered.
                // `relieve_space` reports those itself now, but one that
                // gets here must still not read as a stall.
                Ok(()) if is_stalled(&e) && !scan::is_too_slow(&e) => {
                    let e = e.context(format!("storage space {} is not available", space.name));
                    report(Outcome::Unavailable(format!("{e:#}")));
                }
                Ok(()) => report(kept(space.leases().display(), &e)),
            }
        }
        Ok(())
    }

    /// Deletes as `relieve` does, on `space`, which had `start` free before
    /// the pass before. Time Machine also keeps local snapshots of other APFS
    /// disks that it backs up, so the bytes that free space does not show
    /// yet are saved for each space too: with the sublet folder's for a space
    /// on the internal disk.
    fn relieve_space(
        &self,
        space: &Space,
        dry_run: bool,
        start: u64,
        gone: &mut Gone,
        report: &mut impl FnMut(Outcome),
    ) -> Result<()> {
        let now = self.now();
        let free = self.raw_space_free(space)?;
        let key = self.freed_key(space)?;
        let saved = usage::freed(&self.root, key);
        let earlier = saved.as_ref().map_or(0, |freed| freed.pending(free, now));
        // What the pass before deleted, beyond what free space rose by since.
        let before = gone
            .at(Some(&space.id))
            .freed
            .saturating_sub(free.saturating_sub(start));
        // A space on the internal disk also gets back what the sublet folder
        // freed. A dry run saved none of that, so count what it would have.
        let local = match key == usage::LOCAL_KEY && dry_run {
            true => gone.at(None).freed,
            false => 0,
        };
        let free0 = free
            .saturating_add(earlier)
            .saturating_add(before)
            .saturating_add(local);
        let freed = self.relieve_from(Some(space), dry_run, free0, gone, report)?;
        if !dry_run {
            // Each deletion counts for a day from when it happened.
            let record =
                usage::Freed::next(saved.as_ref(), free, now, before.saturating_add(freed));
            usage::record_freed(&self.root, key, record);
        }
        Ok(())
    }

    /// Deletes as `relieve` does, in the sublet folder or on `space`, from
    /// the free space `free0`, and returns the bytes that the deletions give
    /// back.
    fn relieve_from(
        &self,
        space: Option<&Space>,
        dry_run: bool,
        free0: u64,
        gone: &mut Gone,
        report: &mut impl FnMut(Outcome),
    ) -> Result<u64> {
        let now = self.now();
        let place = space.map(|space| &space.id);
        let (floor, limit) = match space {
            Some(space) => (space.min_free(self.reserve()), space.limit),
            None => (self.floor()?, self.local_limit()?),
        };
        let key = place.map_or(usage::LOCAL_KEY, String::as_str);
        let disk = space.map_or(&*self.root, |space| &space.path);
        let dir = space.map_or_else(|| self.leases(), Space::leases);
        let trash = space.map_or_else(|| self.trash(), Space::trash);
        let name = match space {
            Some(space) => format!("storage space {}", space.name),
            None => "the internal disk".into(),
        };
        // A deletion takes its folder out of the saved total, but a dry run
        // deleted nothing, so count what it would have deleted.
        let pending = if dry_run { gone.at(place).bytes } else { 0 };
        // Whether a measurement ran out of time and that was reported.
        let mut too_slow = false;
        // Whether cleanup ran out of time and that was reported.
        let mut late = false;
        let used0 = match limit {
            None => None,
            // Its folders cannot use more than the whole disk does.
            Some(limit) if on(place, || space::disk_used(disk)).is_ok_and(|used| used < limit) => {
                None
            }
            Some(limit) => {
                let saved = usage::place(&self.root, key, now).map(|u| u.saturating_sub(pending));
                // A total saved in the last hour is used as it is, so that a
                // slow disk is read about once an hour while it stays over.
                let recent = !gone.emptied.contains(&trash)
                    && usage::place_age(&self.root, key, now)
                        .is_some_and(|age| age < usage::REFRESH);
                match saved {
                    Some(used) if used <= limit || recent => Some(used),
                    // The floor can still be checked.
                    _ if space.is_some() && self.out_of_time() => {
                        report(kept(dir.display(), &anyhow!(OUT_OF_TIME)));
                        late = true;
                        None
                    }
                    // An older total, or one that counts a trash emptied
                    // since, may be too high, and no folder goes for that.
                    _ => match self.measure_place(space, key, dry_run, now) {
                        Ok(used) => Some(used.saturating_sub(pending)),
                        // The floor can still be checked.
                        Err(e) if scan::is_too_slow(&e) => {
                            report(kept(dir.display(), &anyhow!(SLOW_PLACE)));
                            too_slow = true;
                            None
                        }
                        Err(_) => None,
                    },
                }
            }
        };
        let over = match (limit, used0) {
            (Some(limit), Some(used)) => used.saturating_sub(limit),
            _ => 0,
        };
        // Free space rises only by what deletions give back, while the limit
        // counts every byte of the folders.
        let lacking = floor.saturating_sub(free0);
        let (mut freed, mut dropped) = (0_u64, 0_u64);
        let done = |freed: u64, dropped: u64| freed >= lacking && dropped >= over;
        if done(0, 0) {
            return Ok(0);
        }
        let (mut leases, _) = self.list()?;
        leases.extend(self.list_left()?.0);
        let mut quiet: Vec<(Lease, u64, bool)> = Vec::new();
        for lease in leases {
            if lease.space.as_ref() != place || gone.has(&lease) || !self.may_reap(&lease) {
                continue;
            }
            if space.is_some() && self.out_of_time() {
                if !late {
                    report(kept(dir.display(), &anyhow!(OUT_OF_TIME)));
                }
                break;
            }
            let scan = match self.folder(&lease) {
                Ok(Some(_)) => self.scan_limited(&lease, now, self.cleanup_walk(&lease)),
                Ok(None) => continue,
                Err(e) => Err(e),
            };
            let scan = match scan {
                Ok(scan) => scan,
                // The disk answered, so the other folders are still measured.
                Err(e) if scan::is_too_slow(&e) => {
                    if !too_slow {
                        report(kept(dir.display(), &anyhow!(SLOW_PLACE)));
                        too_slow = true;
                    }
                    continue;
                }
                Err(_) => {
                    // A disk that stopped answering would make each folder wait.
                    if let Some(Err(e)) = space.map(Space::check) {
                        return Err(e);
                    }
                    continue;
                }
            };
            let last_used = lease.last_used(&scan, now);
            if now.saturating_sub(last_used) >= QUIET {
                quiet.push((lease, last_used, gives_little(&scan)));
            }
        }
        quiet.sort_by_key(|(lease, last_used, _)| (!lease.left, *last_used));
        let busy = match on(place, || procs::in_use(&dir)) {
            Ok(busy) => busy,
            Err(e) => {
                report(kept(dir.display(), &e));
                return Ok(0);
            }
        };
        let mut shared = false;
        for (lease, _, little) in quiet {
            if done(freed, dropped) {
                break;
            }
            if busy.contains_key(&lease.id) {
                continue;
            }
            // Only the floor is left, and deleting this folder would not raise
            // free space, such as one linked from a package store.
            if little && dropped >= over {
                shared = true;
                continue;
            }
            let reason = Reason::Pressure {
                place: space.map(|space| space.name.clone()),
                limit: dropped < over,
            };
            let result = self.reap_one(&lease, dry_run, Some(reason));
            // A walk that ran out of time had a disk that answered.
            let failed = match &result {
                Err(e) => !scan::is_too_slow(e),
                Ok(outcome) => matches!(outcome, Some(Outcome::Trashed { .. })),
            };
            let outcome = match result {
                Ok(Some(outcome)) => outcome,
                Ok(None) => continue,
                Err(e) => kept(&lease.id, &e),
            };
            if let Outcome::Deleted(deleted) | Outcome::WouldDelete(deleted) = &outcome {
                freed = freed.saturating_add(deleted.freed);
                dropped = dropped.saturating_add(deleted.bytes);
            }
            gone.note(&outcome);
            report(outcome);
            // A disk that stopped answering would make each folder wait.
            if failed && let Some(Err(e)) = space.map(Space::check) {
                return Err(e);
            }
        }
        if done(freed, dropped) {
            return Ok(freed);
        }
        let free = free0.saturating_add(freed);
        let message = match (limit, used0) {
            (Some(limit), Some(used)) if free >= floor => format!(
                "leases on {name} use {}, over their limit of {}, and the others are in use or \
                 were used in the last hour",
                text::bytes(used.saturating_sub(dropped)),
                text::bytes(limit)
            ),
            _ => format!(
                "{name} has {} free, below the {} that Sublet keeps free, and the other leases \
                 there are in use, were used in the last hour{}",
                text::bytes(free),
                text::bytes(floor),
                match shared {
                    true => ", or share most of their files with folders outside them",
                    false => "",
                }
            ),
        };
        report(Outcome::LowSpace(message));
        Ok(freed)
    }

    /// Measures a place, and saves its total unless this is a dry run.
    fn measure_place(
        &self,
        space: Option<&Space>,
        key: &str,
        dry_run: bool,
        now: u64,
    ) -> Result<u64> {
        let measuring = usage::mark(&self.root);
        let used = self.used(space, now)?;
        if !dry_run {
            usage::record(&self.root, measuring, &[(key.into(), used)], &[], now);
        }
        Ok(used)
    }

    /// Cleans up the sublet folder, or the spaces. Adds the sizes of the
    /// folders it measured and kept to `sizes`. Returns the free space of
    /// each space that answered, from before it deleted anything, by ID.
    fn reap_part(
        &self,
        on_spaces: bool,
        dry_run: bool,
        github: &mut GitHub,
        sizes: &mut Vec<(String, u64)>,
        mut report: &mut impl FnMut(Outcome),
    ) -> Result<HashMap<String, u64>> {
        let mut away = HashSet::new();
        let mut ready = Vec::new();
        let mut answered = HashMap::new();
        let spaces = match on_spaces {
            true => self.spaces()?,
            false => Vec::new(),
        };
        for space in spaces {
            let free = || {
                self.raw_space_free(&space)
                    .with_context(|| format!("storage space {} is not available", space.name))
            };
            match space.check().and_then(|()| free()) {
                Ok(free) => {
                    answered.insert(space.id.clone(), free);
                    ready.push(space);
                }
                Err(e) => {
                    report(Outcome::Unavailable(format!("{e:#}")));
                    away.insert(space.id);
                }
            }
        }
        if !dry_run && !on_spaces {
            empty(None, &self.trash(), &mut report)?;
        }
        let (mut leases, mut bad) = self.list()?;
        let (left, bad_left) = self.list_left()?;
        leases.extend(left);
        bad.extend(bad_left);
        for (name, error) in bad.into_iter().filter(|_| !on_spaces) {
            report(kept(name, &error));
        }
        leases.retain(|lease| lease.space.is_some() == on_spaces && self.may_reap(lease));
        let local = (!on_spaces).then_some(None);
        for space in local.into_iter().chain(ready.iter().map(Some)) {
            match self.unrecorded(space) {
                Ok(names) => {
                    for name in names {
                        report(kept(name, &anyhow!("it has no lease record")));
                    }
                }
                Err(e) => {
                    away.extend(space.filter(|s| s.check().is_err()).map(|s| s.id.clone()));
                    let dir = space.map_or_else(|| self.leases(), Space::leases);
                    report(kept(dir.display(), &e));
                }
            }
        }
        let (gone, leases): (Vec<_>, Vec<_>) = leases
            .into_iter()
            .partition(|lease| lease.space.as_ref().is_some_and(|id| away.contains(id)));
        for lease in gone {
            report(Outcome::Fresh {
                what: lease.id,
                reason: "its storage space is not available".into(),
            });
        }
        // Skip most folders before taking the lock that `lease` waits for.
        let mut due = Vec::new();
        let mut late = false;
        let saved = scans::load(&self.root);
        for mut lease in leases {
            self.check_stop()?;
            if lease.space.as_ref().is_some_and(|id| away.contains(id)) {
                report(Outcome::Fresh {
                    what: lease.id,
                    reason: "its storage space is not available".into(),
                });
                continue;
            }
            if lease.space.is_some() && self.out_of_time() {
                late = true;
                report(Outcome::Fresh {
                    what: lease.id,
                    reason: OUT_OF_TIME.into(),
                });
                continue;
            }
            let checked = self.check_merge(&mut lease, dry_run, github, &mut report);
            let walk = self.cleanup_walk(&lease);
            let due_now = checked.and_then(|note| {
                let known = saved.get(&lease.id).and_then(|s| self.not_due(&lease, s));
                let due = match known {
                    Some(not_due) => Due::No(not_due),
                    None => self.due(&lease, true, None, walk)?,
                };
                Ok((note, due))
            });
            match due_now {
                // Every deletion after a merge needs an answer from this run.
                Ok((Some(reason), Due::Yes(found)))
                    if matches!(found.reason, Reason::Merged(_)) =>
                {
                    report(Outcome::Busy {
                        what: lease.id,
                        reason,
                    });
                }
                Ok((_, Due::Yes(found))) => due.push((lease, found.bytes)),
                Ok((_, Due::Blocked(reason))) => report(Outcome::Busy {
                    what: lease.id,
                    reason,
                }),
                Ok((note, Due::No(not_due))) => {
                    let mut reason = format!("{} left", duration::format(not_due.left));
                    if not_due.at_least {
                        reason = format!("at least {reason}");
                    }
                    if let Some(note) = note.or_else(|| lease.merge_note()) {
                        reason = format!("{reason}; {note}");
                    }
                    if let Some(note) = not_due.note {
                        reason = format!("{reason}; {note}");
                    }
                    if let Some(bytes) = not_due.bytes.filter(|_| !lease.left) {
                        sizes.push((lease.id.clone(), bytes));
                    }
                    report(Outcome::Fresh {
                        what: lease.id,
                        reason,
                    });
                }
                Err(e) => {
                    // Wait for a disk only once. A folder that took too long to
                    // measure does not mean that the disk is away.
                    if !scan::is_too_slow(&e)
                        && let Ok(Some(space)) = self.space(&lease)
                        && space.check().is_err()
                    {
                        away.insert(space.id);
                    }
                    report(kept(&lease.id, &e));
                }
            }
        }
        if late {
            report(kept("storage spaces", &anyhow!(OUT_OF_TIME)));
        }
        let mut checked: HashMap<Option<String>, Result<procs::InUse, String>> = HashMap::new();
        for (lease, bytes) in due {
            self.check_stop()?;
            // A folder that stays keeps its size. One that goes must not pass
            // its size to a new folder with the same ID.
            let mut stays = |lease: &Lease| {
                if !lease.left {
                    sizes.push((lease.id.clone(), bytes));
                }
            };
            if lease.space.as_ref().is_some_and(|id| away.contains(id)) {
                report(Outcome::Fresh {
                    what: lease.id,
                    reason: "its storage space is not available".into(),
                });
                continue;
            }
            if !checked.contains_key(&lease.space) {
                let busy = self.leases_of(&lease).and_then(|dir| {
                    on(lease.space.as_ref(), || {
                        // A busy Mac can be slow once, and without an
                        // answer every due folder here stays.
                        procs::in_use(&dir).or_else(|_| procs::in_use(&dir))
                    })
                });
                let busy = match busy {
                    // Other disks may still be fine.
                    Err(e) => {
                        if self.verify(&lease).is_err() {
                            away.extend(lease.space.clone());
                        }
                        Err(format!("{e:#}"))
                    }
                    Ok(busy) => Ok(busy),
                };
                checked.insert(lease.space.clone(), busy);
            }
            let busy = match checked.get(&lease.space) {
                Some(Ok(busy)) => busy,
                Some(Err(e)) => {
                    report(kept(&lease.id, &anyhow!("{e}")));
                    continue;
                }
                None => continue,
            };
            if let Some(process) = busy.get(&lease.id) {
                stays(&lease);
                report(Outcome::Busy {
                    what: lease.id,
                    reason: format!("in use by {process}"),
                });
                continue;
            }
            let result = self.reap_one(&lease, dry_run, None);
            if matches!(&result, Ok(None | Some(Outcome::Busy { .. }))) {
                stays(&lease);
            }
            if matches!(&result, Err(_) | Ok(Some(Outcome::Trashed { .. })))
                && let Ok(Some(space)) = self.space(&lease)
                && space.check().is_err()
            {
                away.insert(space.id);
            }
            match result {
                Ok(Some(outcome)) => report(outcome),
                Ok(None) => {}
                Err(e) => report(kept(&lease.id, &e)),
            }
        }
        // Last, because a disk that stops responding must not delay the rest.
        ready.retain(|space| !away.contains(&space.id));
        for space in ready.iter().filter(|_| !dry_run) {
            if let Err(e) = empty(Some(space), &space.trash(), &mut report) {
                report(kept(space.trash().display(), &e));
            }
        }
        answered.retain(|id, _| !away.contains(id));
        Ok(answered)
    }

    /// Asks whether a lease's branch was merged, and records the answer unless
    /// this is a dry run. Returns why it does not count as merged.
    fn check_merge(
        &self,
        lease: &mut Lease,
        dry_run: bool,
        github: &mut GitHub,
        report: &mut impl FnMut(Outcome),
    ) -> Result<Option<String>> {
        let Some(binding) = lease.merge.as_ref().and_then(|m| m.binding.clone()) else {
            return Ok(None);
        };
        let mut found = binding.clone();
        // Failures leave only the idle lifespan, so they are not errors, but
        // they are reported so that `sublet service status` shows them.
        match merge::latest(&binding) {
            Err(e) => {
                let why = format!("{e:#}");
                // A deleted or replaced repository would be reported on every
                // run until the idle lifespan ends, so it is left to --explain.
                if !merge::is_replaced(&binding) {
                    report(Outcome::Unchecked(format!("{}: {why}", lease.id)));
                }
                return Ok(Some(why));
            }
            Ok(tip) => found.tip = tip,
        }
        let note = match github.ask(&binding, &found.tip) {
            Answer::Merged { pull } => {
                // Newer commits restart the quiet hour.
                let at = match &binding.ended {
                    Some(ended) if found.tip == binding.tip => ended.at,
                    _ => self.now(),
                };
                found.ended = Some(Ended { at, pull });
                None
            }
            Answer::NotMerged(why) => {
                found.ended = None;
                Some(why)
            }
            Answer::Unknown(why) => {
                if found.tip != binding.tip {
                    found.ended = None;
                }
                if github.stopped.is_none() {
                    report(Outcome::Unchecked(why.clone()));
                }
                Some(why)
            }
        };
        if found == binding {
            return Ok(note);
        }
        let ended = found.ended.is_some() && binding.ended.is_none();
        let merge = Merge {
            before: lease.merge.as_ref().and_then(|merge| merge.before),
            binding: Some(found),
        };
        if !dry_run {
            let _lock = self.lock()?;
            let mut latest = match self.load(&lease.id) {
                Err(e) if is_missing(&e) => return Ok(None),
                result => result?,
            };
            // A lease call meanwhile started over.
            if latest.merge != lease.merge {
                *lease = latest;
                return Ok(None);
            }
            latest.merge = Some(merge.clone());
            self.save(&latest)?;
        }
        lease.merge = Some(merge);
        if ended {
            report(Outcome::Merged {
                lease: lease.clone(),
                dry_run,
            });
        }
        Ok(note)
    }

    /// Entries among the leased folders that no record describes.
    fn unrecorded(&self, space: Option<&Space>) -> Result<Vec<String>> {
        let dir = match space {
            Some(space) => space.leases(),
            None => self.leases(),
        };
        let list = {
            let dir = dir.clone();
            // Sublet only makes folders here, and never deletes a file, so a
            // stray file such as a log is not a problem to report.
            move || -> Result<Vec<String>> {
                let mut names = Vec::new();
                for entry in fs::read_dir(dir)? {
                    let entry = entry?;
                    if !entry.file_type()?.is_file() {
                        names.push(entry.file_name().to_string_lossy().into_owned());
                    }
                }
                Ok(names)
            }
        };
        // Only a folder that is there before and after the records are read is
        // unknown, so the lock need not be held while a disk is read.
        let id = space.map(|space| &space.id);
        let found = on(id, || run::limited(space::LIMIT, list.clone()))?;
        let lock = self.lock()?;
        let mut names = Vec::new();
        for name in found {
            if name == ".DS_Store" || name.starts_with(space::PROBE) {
                continue;
            }
            let main = self.records().join(format!("{name}.json")).exists();
            let id = space.map(|space| &space.id);
            // A record that cannot be read is reported already.
            let here = main && self.load(&name).map_or(true, |l| l.space.as_ref() == id)
                || self.left_record(id.map(String::as_str), &name).exists();
            if !here {
                names.push(name);
            }
        }
        drop(lock);
        if !names.is_empty() {
            let after = on(id, || run::limited(space::LIMIT, list))?;
            let after: HashSet<_> = after.into_iter().collect();
            names.retain(|name| after.contains(name));
        }
        let full = |name| dir.join(name).display().to_string();
        Ok(names.into_iter().map(full).collect())
    }

    /// The lease with the shorter lifespan that applies to it now, and
    /// whether its project is gone.
    fn with_caps(&self, lease: &Lease) -> (Lease, bool) {
        let orphan = !lease.left && lease.is_orphan();
        let mut idle = self.idle_cap.map_or(lease.idle, |cap| cap.min(lease.idle));
        if orphan {
            idle = idle.min(QUIET);
        }
        let lease = Lease {
            idle,
            ..lease.clone()
        };
        (lease, orphan)
    }

    /// Shows from an earlier walk that a lease is not due, without another
    /// one. The last use of a folder only moves forward, so a folder that was
    /// used too recently at the time of that walk still is. `None` means that
    /// the folder must be walked: a saved walk can keep a folder, but never
    /// end one.
    fn not_due(&self, lease: &Lease, saved: &Saved) -> Option<NotDue> {
        let now = self.now();
        // A left folder can have the ID of a lease. After a clock change the
        // times say nothing.
        if lease.left || saved.at > now || saved.newest > now {
            return None;
        }
        let (lease, orphan) = self.with_caps(lease);
        let last_used = lease.leased_at(now).max(saved.newest);
        if lease.is_due(last_used, now) {
            return None;
        }
        // Only a folder that was quiet for a while ends for its size.
        if let Some(max) = self.max_of(&lease).ok()?
            && now.saturating_sub(last_used) >= OVERSIZE_QUIET
        {
            // A walk that ran out of time did not get its size. One that had
            // all the time cleanup gives would only run out again.
            if saved.partial && u128::from(saved.took_ms) < CLEANUP_SCAN_LIMIT.as_millis() {
                return None;
            }
            let often = match saved.bytes > max / 2 {
                true => LARGE_AGE,
                false => SIZE_AGE,
            };
            if saved.bytes > max || now - saved.at >= often {
                return None;
            }
        }
        if !is_same_folder(saved.folder, self.folder(&lease).ok()?) {
            return None;
        }
        Some(NotDue {
            left: lease.due_at(last_used).saturating_sub(now),
            at_least: true,
            note: orphan.then(|| "its project is gone".to_string()),
            bytes: None,
        })
    }

    /// Keeps a walk for `reap` to save.
    fn note_walk(&self, lease: &Lease, folder: Folder, scan: &Result<Scan>, started: Instant) {
        if lease.left || folder.is_none() || self.folder(lease).ok() != Some(folder) {
            return;
        }
        let (bytes, newest, partial) = match scan {
            Ok(scan) => (scan.bytes, scan.newest, false),
            Err(e) => match scan::seen_before_stop(e) {
                Some(newest) => (0, newest, true),
                None => return,
            },
        };
        let walk = Saved {
            folder,
            bytes,
            newest,
            at: self.now(),
            took_ms: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
            partial,
        };
        let mut walked = self.walked.lock().unwrap();
        match walked.get_mut(&lease.id) {
            // The short walk under the lock does not replace a whole one.
            Some(whole) if partial && !whole.partial && whole.folder == folder => {
                whole.newest = whole.newest.max(newest);
            }
            _ => {
                walked.insert(lease.id.clone(), walk);
            }
        }
    }

    /// Whether the lease is due, with the folder's scan, which has `walk` as
    /// `scan_limited` takes it. `check_branch` also looks for newer work
    /// after a merge. With `force`, a folder not used for an hour is due for
    /// that reason.
    fn due(
        &self,
        lease: &Lease,
        check_branch: bool,
        force: Option<Reason>,
        walk: Option<Duration>,
    ) -> Result<Due> {
        let (lease, orphan) = &self.with_caps(lease);
        let orphan = *orphan;
        self.verify(lease)?;
        // Settings that cannot be read fail the run elsewhere. They must not
        // keep idle folders here.
        let max = self.max_of(lease).ok().flatten();
        let now = self.now();
        let left = |last_used| lease.due_at(last_used).saturating_sub(now);
        let mut notes = Vec::new();
        if orphan {
            notes.push("its project is gone".to_string());
        }
        let leased_at = lease.leased_at(now);
        let due_before_scan = lease.is_due(leased_at, now);
        if !due_before_scan && max.is_none() && force.is_none() {
            // Without a scan, newer use of the folder is not counted.
            return Ok(Due::no(left(leased_at), true, notes, None));
        }
        let before = self.folder(lease)?;
        let started = Instant::now();
        let scan = self.scan_limited(lease, now, walk);
        self.note_walk(lease, before, &scan, started);
        let seen = |e: &anyhow::Error| leased_at.max(scan::seen_before_stop(e).unwrap_or(0));
        // Pressure ends a folder long before its lifespan does.
        let was_used =
            |e: &anyhow::Error| due_before_scan && force.is_none() && !lease.is_due(seen(e), now);
        let scan = match scan {
            Ok(scan) => scan,
            // What the walk saw before it ran out of time can be enough to
            // show that the folder was used.
            Err(e) if was_used(&e) => {
                return Ok(Due::no(left(seen(&e)), true, notes, None));
            }
            // It was only measured for its max. Under the lock, `reap_one`
            // has an earlier walk to go by.
            Err(e) if !due_before_scan && check_branch => {
                notes.push(format!("could not measure it: {e:#}"));
                return Ok(Due::no(left(leased_at), true, notes, None));
            }
            Err(e) => return Err(e),
        };
        let last_used = lease.last_used(&scan, now);
        let unused = now.saturating_sub(last_used);
        if let Some(reason) = force {
            if unused < QUIET {
                return Ok(Due::no(QUIET - unused, false, notes, Some(scan.bytes)));
            }
            return Ok(Due::Yes(Found {
                bytes: scan.bytes,
                own: scan.own,
                newest: scan.newest,
                reason,
                folder: self.folder(lease)?,
            }));
        }
        let over = max.filter(|max| scan.bytes > *max);
        let oversize = |max| {
            Ok(Due::Yes(Found {
                bytes: scan.bytes,
                own: scan.own,
                newest: scan.newest,
                reason: Reason::Oversize(max),
                folder: self.folder(lease)?,
            }))
        };
        if !lease.is_due(last_used, now) {
            let mut left = left(last_used);
            if let Some(max) = over {
                if unused >= OVERSIZE_QUIET {
                    return oversize(max);
                }
                left = left.min(OVERSIZE_QUIET - unused);
                notes.push(format!("over its max of {}", text::bytes(max)));
            }
            return Ok(Due::no(left, false, notes, Some(scan.bytes)));
        }
        let reason = match orphan {
            true => Reason::Orphaned,
            false => lease.reason(last_used, now),
        };
        if check_branch && matches!(reason, Reason::Merged(_)) {
            let binding = lease.merge.as_ref().and_then(|m| m.binding.as_ref());
            let blocked = match binding {
                Some(binding) => merge::blocked(binding, &lease.project),
                None => Some("no branch is tracked".into()),
            };
            if let Some(why) = blocked {
                // Its size alone ends it, whatever its branch holds.
                return match over {
                    Some(max) if unused >= OVERSIZE_QUIET => oversize(max),
                    _ => Ok(Due::Blocked(why)),
                };
            }
        }
        Ok(Due::Yes(Found {
            bytes: scan.bytes,
            own: scan.own,
            newest: scan.newest,
            reason,
            folder: self.folder(lease)?,
        }))
    }

    /// Deletes a lease that was found due as `checked`. `force` is passed to
    /// `due`.
    fn reap_one(
        &self,
        checked: &Lease,
        dry_run: bool,
        force: Option<Reason>,
    ) -> Result<Option<Outcome>> {
        // `lease` waits for the lock, and a big folder can take minutes to
        // walk. So everything slow runs before the lock: the walk, the git
        // check after a merge, and the process check.
        let walk = self.cleanup_walk(checked);
        let first = match self.due(checked, true, force.clone(), walk)? {
            Due::Yes(found) => found,
            Due::No(_) => return Ok(None),
            Due::Blocked(reason) => return Ok(Some(busy(checked, reason))),
        };
        #[cfg(test)]
        {
            let hook = self.before_lock.lock().unwrap().take();
            if let Some(hook) = hook {
                hook();
            }
        }
        if let Some(reason) = self.in_use(checked)? {
            return Ok(Some(busy(checked, reason)));
        }
        // A dry run changes nothing, so nobody has to wait for it.
        let lock = match dry_run {
            true => None,
            false => Some(self.lock()?),
        };
        let latest = match self.reload(checked) {
            Err(e) if is_missing(&e) => return Ok(None),
            result => result?,
        };
        // A lease call meanwhile started over. A dry run did not record the
        // merge it found.
        let stamp = |lease: &Lease| Some(lease.merge.as_ref()?.binding.as_ref()?.stamp);
        let unmerged = |lease: &Lease| Lease {
            merge: None,
            ..lease.clone()
        };
        let same = latest == *checked
            || (dry_run
                && unmerged(&latest) == unmerged(checked)
                && stamp(&latest) == stamp(checked));
        if !same {
            return Ok(None);
        }
        let lease = checked.clone();
        let found = match dry_run {
            true => first,
            false => {
                // The process check takes a second, so look for new activity
                // again. `lease` waits for this walk, so it is never
                // throttled, and it is short: a folder that is too big for it
                // goes by the walk that just ended. Every `lease` call
                // changes the record, so one cannot be missed.
                let limit = self.limits.and_then(|limits| limits.locked);
                let limit = Some(limit.unwrap_or(LOCKED_LIMIT));
                let folder = first.folder;
                let found = match scan::urgent(|| self.due(&lease, false, force, limit)) {
                    Ok(Due::Yes(found)) => found,
                    Ok(Due::No(_)) => return Ok(None),
                    Ok(Due::Blocked(reason)) => return Ok(Some(busy(&lease, reason))),
                    Err(e) => match scan::seen_before_stop(&e) {
                        // Something wrote there since the first walk.
                        Some(seen) if seen > first.newest => return Ok(None),
                        // A process may have started there since the first
                        // check, and this walk was too short to show it.
                        Some(_) => match self.in_use(&lease)? {
                            Some(reason) => return Ok(Some(busy(&lease, reason))),
                            None => first,
                        },
                        None => return Err(e),
                    },
                };
                if found.folder != folder {
                    return Ok(None);
                }
                found
            }
        };
        let target = (lease.id.clone(), lease.left, found.folder);
        if self
            .only
            .as_ref()
            .is_some_and(|only| !only.contains(&target))
        {
            return Ok(None);
        }
        let path = self.path(&lease)?;
        let deleted = |lease| Deleted {
            path: path.clone(),
            lease,
            bytes: found.bytes,
            freed: found.own,
            reason: found.reason.clone(),
            folder: found.folder,
        };
        if dry_run {
            return Ok(Some(match found.folder {
                Some(_) => Outcome::WouldDelete(deleted(lease)),
                None => Outcome::WouldForget { lease, path },
            }));
        }
        let space = self.space(&lease)?;
        let trashed = self.discard(&lease, found.folder)?;
        drop(lock);
        Ok(Some(match trashed {
            None => Outcome::Forgotten { lease, path },
            Some(trashed) => match remove_on(space.as_ref(), &trashed) {
                Ok(()) => {
                    // The saved total must not count it until cleanup
                    // measures this place again, which may not happen in
                    // this run. A measurement that began before must not be
                    // saved.
                    let key = space.as_ref().map_or(usage::LOCAL_KEY, |space| &space.id);
                    // A left folder can have the ID of a lease that is in
                    // use somewhere else.
                    let id = (!checked.left).then_some(checked.id.as_str());
                    usage::forget(&self.root, key, id, Some(found.bytes), self.now());
                    Outcome::Deleted(deleted(lease))
                }
                Err(e) => Outcome::Trashed {
                    deleted: Deleted {
                        // Unknown until the rest is gone.
                        bytes: 0,
                        freed: 0,
                        ..deleted(lease)
                    },
                    reason: format!("{e:#}"),
                },
            },
        }))
    }

    /// Why a lease's folder is in use, if it is.
    fn in_use(&self, lease: &Lease) -> Result<Option<String>> {
        let dir = self.leases_of(lease)?;
        let busy = on(lease.space.as_ref(), || procs::in_use(&dir))?;
        Ok(busy
            .get(&lease.id)
            .map(|process| format!("in use by {process}")))
    }

    /// Moves a checked folder to the trash and removes its record. The caller
    /// holds the lock.
    fn discard(&self, lease: &Lease, checked: Folder) -> Result<Option<PathBuf>> {
        let path = self.path(lease)?;
        let trash = self.trash_of(lease)?;
        let target = path.clone();
        let found = match lease.space {
            Some(ref id) => pending::guard_light(id, || {
                run::limited(space::LIMIT, move || Ok(fs::symlink_metadata(target)))
            })?,
            None => fs::symlink_metadata(target),
        };
        let trashed = match found {
            Ok(meta) => {
                ensure!(meta.is_dir(), "{} is not a folder", path.display());
                ensure!(
                    folder_of(&meta) == checked,
                    "{} was replaced meanwhile; look again",
                    lease.id
                );
                let target = path.clone();
                match lease.space {
                    Some(ref id) => pending::guard_light(id, || {
                        run::limited(space::LIMIT, move || check_mounts(&target))
                    })?,
                    None => check_mounts(&target)?,
                }
                // No longer than the ID, so paths inside do not grow too long.
                let mut number = unique_number();
                let dir = trash.clone();
                let mut free = move || loop {
                    let target = dir.join(format!("{number:016x}"));
                    match fs::symlink_metadata(&target) {
                        Ok(_) => {}
                        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(target),
                        Err(e) => return Err(e.into()),
                    }
                    number = number.wrapping_add(1);
                };
                let target = match lease.space {
                    Some(ref id) => pending::guard_light(id, || run::limited(space::LIMIT, free))?,
                    None => free()?,
                };
                // Process checks take a while, and the disk may be another now.
                self.verify(lease)?;
                let mut moved = fs::rename(&path, &target);
                if matches!(&moved, Err(e) if e.kind() == io::ErrorKind::PermissionDenied) {
                    // macOS cannot move a folder that its owner cannot write.
                    fs::set_permissions(&path, Permissions::from_mode(0o700))
                        .with_context(|| format!("move {}", path.display()))?;
                    moved = fs::rename(&path, &target);
                    if moved.is_err() {
                        let _ = fs::set_permissions(&path, meta.permissions());
                    }
                }
                moved.with_context(|| format!("move {}", path.display()))?;
                if lease.space.is_some() {
                    // A disk that is pulled out must not bring the folder back
                    // after its record is gone.
                    on(lease.space.as_ref(), || {
                        run::limited(SCAN_LIMIT, move || {
                            Ok(rustix::fs::fcntl_fullfsync(File::open(&trash)?)?)
                        })
                        .context("flush the disk")
                    })?;
                }
                Some(target)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                self.verify(lease)?;
                None
            }
            Err(e) => return Err(e.into()),
        };
        fs::remove_file(self.record(lease))?;
        // One that the lease made invisible describes the same folder.
        if !lease.left {
            let _ = fs::remove_file(self.record(&Lease {
                left: true,
                ..lease.clone()
            }));
        }
        Ok(trashed)
    }
}

/// Where `pick` puts a folder.
struct Placement {
    /// The space's ID, or `None` for the sublet folder.
    space: Option<String>,
    /// Why the folder cannot stay where it is.
    moved: Option<String>,
    /// Why each space before the chosen place was passed over.
    skipped: Vec<String>,
}

/// A leased folder.
pub struct Leased {
    pub lease: Lease,
    pub path: PathBuf,
    /// Why a merge cannot be tracked, if asked to.
    pub untracked: Option<String>,
    /// Why the folder had to start over in another place.
    pub moved: Option<String>,
    /// The folder was waiting to be deleted, and still has its files.
    pub taken_back: bool,
    /// The cap that applies to the folder.
    pub max: Option<u64>,
    /// The folder's size when cleanup last measured it.
    pub size: Option<u64>,
    /// Why each space was passed over, when the folder is in the sublet
    /// folder while spaces exist.
    pub skipped: Vec<String>,
}

/// Removes what earlier cleanups left in the trash.
fn empty(space: Option<&Space>, trash: &Path, report: &mut impl FnMut(Outcome)) -> Result<()> {
    let dir = trash.to_path_buf();
    let list = move || -> Result<Vec<PathBuf>> {
        fs::read_dir(dir)?.map(|entry| Ok(entry?.path())).collect()
    };
    let paths = match space {
        Some(space) => {
            space.check()?;
            space.guard(|| run::limited(space::LIMIT, list))?
        }
        None => list()?,
    };
    for path in paths {
        match remove_on(space, &path) {
            Ok(()) => report(Outcome::Emptied { path }),
            // The rest would have to wait as long.
            Err(e) if is_stalled(&e) || e.is::<Unfinished>() => return Err(e),
            Err(e) => report(kept(path.display(), &e)),
        }
    }
    Ok(())
}

/// What cleanup deleted, or would delete.
#[derive(Default)]
struct Gone {
    /// What each place lost, by space ID or `None`.
    places: HashMap<Option<String>, Bytes>,
    /// Each folder, by its place and ID, and whether it was a left folder.
    folders: HashSet<(Option<String>, String, bool)>,
    /// Each trash folder that this run emptied anything from.
    emptied: HashSet<PathBuf>,
}

#[derive(Debug, Default, Clone, Copy)]
struct Bytes {
    bytes: u64,
    /// The part of `bytes` that the disk gets back.
    freed: u64,
}

impl Gone {
    fn note(&mut self, outcome: &Outcome) {
        if let Outcome::Emptied { path } = outcome
            && let Some(trash) = path.parent()
        {
            self.emptied.insert(trash.to_path_buf());
        }
        if let Outcome::Deleted(deleted) | Outcome::WouldDelete(deleted) = outcome {
            let lease = &deleted.lease;
            let place = self.places.entry(lease.space.clone()).or_default();
            place.bytes = place.bytes.saturating_add(deleted.bytes);
            place.freed = place.freed.saturating_add(deleted.freed);
            let folder = (lease.space.clone(), lease.id.clone(), lease.left);
            self.folders.insert(folder);
        }
    }

    /// What a place lost, by space ID or `None`.
    fn at(&self, place: Option<&String>) -> Bytes {
        self.places
            .get(&place.cloned())
            .copied()
            .unwrap_or_default()
    }

    fn has(&self, lease: &Lease) -> bool {
        let folder = (lease.space.clone(), lease.id.clone(), lease.left);
        self.folders.contains(&folder)
    }

    /// Whether the folder that the lease `id` uses is gone, wherever it was.
    fn has_current(&self, id: &str) -> bool {
        self.folders
            .iter()
            .any(|(_, gone, left)| !left && gone == id)
    }
}

/// What a check of one lease found.
enum Due {
    No(NotDue),
    Blocked(String),
    Yes(Found),
}

struct NotDue {
    /// Seconds left.
    left: u64,
    /// The time left is only a lower bound, because the folder was not
    /// scanned.
    at_least: bool,
    /// What else affects the folder, such as "its project is gone".
    note: Option<String>,
    /// The folder's size, if it was scanned.
    bytes: Option<u64>,
}

impl Due {
    fn no(left: u64, at_least: bool, notes: Vec<String>, bytes: Option<u64>) -> Self {
        Self::No(NotDue {
            left,
            at_least,
            note: (!notes.is_empty()).then(|| notes.join("; ")),
            bytes,
        })
    }
}

fn busy(lease: &Lease, reason: String) -> Outcome {
    Outcome::Busy {
        what: lease.id.clone(),
        reason,
    }
}

struct Found {
    bytes: u64,
    own: u64,
    /// The latest time that the walk saw.
    newest: u64,
    reason: Reason,
    folder: Folder,
}

/// Whether deleting a folder would give back less than a tenth of its size,
/// because most of its files are also linked or cloned from elsewhere.
fn gives_little(scan: &Scan) -> bool {
    scan.own < scan.bytes / 10
}

/// Whether a new store may already have this file.
fn is_before_marker(name: &str) -> bool {
    name == ".DS_Store" || name.starts_with(".new-")
}

/// Adds advice when an agent's sandbox seems to forbid writing.
fn explain_denied(error: anyhow::Error, root: &Path) -> anyhow::Error {
    let denied = error
        .downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::PermissionDenied);
    if !denied {
        return error;
    }
    error.context(format!(
        "cannot write {}; if an agent's sandbox blocks it, allow that folder there",
        root.display()
    ))
}

fn kept(what: impl ToString, reason: &anyhow::Error) -> Outcome {
    let what = what.to_string();
    let reason = format!("{reason:#}");
    // The line names it already.
    let reason = match reason.strip_prefix(&format!("measure {what}: ")) {
        Some(rest) => rest.to_string(),
        None => reason,
    };
    Outcome::Kept { what, reason }
}

fn is_denied(error: &anyhow::Error) -> bool {
    error
        .chain()
        .filter_map(|e| e.downcast_ref::<io::Error>())
        .any(|e| e.kind() == io::ErrorKind::PermissionDenied)
}

/// What to do about a record that cannot be read.
fn start_over(path: &Path) -> String {
    format!(
        "to start over, move its record {} and its leased folder away",
        path.display()
    )
}

/// Fails if another disk, such as a disk image, is mounted in a folder.
/// Moving the folder would take the mount along, and it could then not be
/// ejected any more. This asks no disk but the folder's own.
fn check_mounts(path: &Path) -> Result<()> {
    let real = path.canonicalize()?;
    for mount in space::mounts()? {
        // The data volume is also shown at its own mount point.
        let mount = mount
            .strip_prefix("/System/Volumes/Data")
            .map_or(mount.clone(), |rest| Path::new("/").join(rest));
        ensure!(
            mount == real || !mount.starts_with(&real),
            "another disk is mounted in it at {}; eject that first",
            mount.display()
        );
    }
    Ok(())
}

fn is_missing(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
}

pub fn home() -> Result<PathBuf> {
    env::home_dir()
        .filter(|home| home.is_absolute())
        .context("cannot find the home folder")
}

/// The nearest folder with a Git marker, or the folder itself.
pub fn project_root(cwd: &Path) -> Result<PathBuf> {
    let cwd = cwd.canonicalize().context("read the current folder")?;
    Ok(git_root(&cwd).unwrap_or(&cwd).to_path_buf())
}

fn git_root(cwd: &Path) -> Option<&Path> {
    cwd.ancestors().find(|dir| {
        let git = dir.join(".git");
        git.is_file() || git.join("HEAD").exists()
    })
}

/// Allows removing deeply nested folders, which opens one file per level.
pub fn raise_file_limit() {
    use rustix::process::{Resource, getrlimit, setrlimit};
    let mut limit = getrlimit(Resource::Nofile);
    if limit.current.is_some_and(|current| current < 4096) {
        limit.current = Some(limit.maximum.map_or(4096, |max| max.min(4096)));
        let _ = setrlimit(Resource::Nofile, limit);
    }
}

/// A readable prefix and a hash of the project and name.
pub fn make_id(project: &Path, name: &str) -> String {
    let project_name = project.file_name().unwrap_or_default().to_string_lossy();
    let mut slug = String::new();
    for c in format!("{project_name}-{name}").chars() {
        if slug.len() == 32 {
            break;
        }
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let mut hash = Sha256::new();
    hash.update(project.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(name.as_bytes());
    let hash: String = hash.finalize()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    match slug.trim_matches('-') {
        "" => hash,
        slug => format!("{slug}-{hash}"),
    }
}

fn is_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Creates a private folder. An existing one must be a real folder.
pub fn make_dir(path: &Path) -> Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let meta = fs::symlink_metadata(path)?;
            ensure!(meta.is_dir(), "{} is not a folder", path.display());
        }
        Err(e) => return Err(e).with_context(|| format!("create {}", path.display())),
    }
    Ok(())
}

/// The time in nanoseconds.
pub fn unique_number() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}

pub fn unique(prefix: &str) -> String {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{nanos}-{}-{count}", std::process::id())
}

/// Replaces a file in one step, and waits until the disk has it.
pub fn write_atomic(path: &Path, contents: &[u8], mode: u32) -> Result<()> {
    replace(path, contents, mode, |file| file.sync_all())
}

/// Replaces a file in one step, without making the disk empty its cache, which
/// can take a second on an external disk. A power failure may lose the file.
/// That is enough for the record of a run, which never outlives a restart.
pub fn write_brief(path: &Path, contents: &[u8], mode: u32) -> Result<()> {
    replace(path, contents, mode, |file| Ok(rustix::fs::fsync(file)?))
}

fn replace(
    path: &Path,
    contents: &[u8],
    mode: u32,
    sync: impl Fn(&File) -> io::Result<()>,
) -> Result<()> {
    let dir = path.parent().context("no parent folder")?;
    let temporary = dir.join(unique(".new-sublet"));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)?;
        file.write_all(contents)?;
        file.set_permissions(Permissions::from_mode(mode))?;
        sync(&file)?;
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.with_context(|| format!("write {}", path.display()))
}

/// Whether a disk stopped answering, or a scheduled run leaves it alone
/// because macOS may be waiting for an answer.
fn is_stalled(error: &anyhow::Error) -> bool {
    format!("{error:#}").contains(run::STALLED) || pending::is_waiting(error)
}

/// Runs `work`, an access to the space with this ID, as `pending::guard`
/// does, or to the sublet folder when there is none.
fn on<T>(space: Option<&String>, work: impl FnOnce() -> Result<T>) -> Result<T> {
    match space {
        Some(id) => pending::guard(id, work),
        None => work(),
    }
}

/// Fails unless a space can take new files. A check that stalls is tried
/// once more, because a disk may be busy or spinning up.
fn check_space(space: &Space) -> Result<()> {
    retry_stall(|| space.check_writable(), RETRY_PAUSE)
}

fn retry_stall(mut check: impl FnMut() -> Result<()>, pause: Duration) -> Result<()> {
    match check() {
        Err(e) if is_stalled(&e) => {
            std::thread::sleep(pause);
            check()
        }
        result => result,
    }
}

/// Why a space cannot be used, in a few words. The survey line already says
/// how to fix a denial.
fn short(space: &Space, error: &anyhow::Error) -> String {
    match access::denial(error) {
        Some(_) => format!(
            "storage space {} is blocked by macOS for {}",
            space.name,
            access::app_name()
        ),
        None => format!("{error:#}"),
    }
}

/// Measures one folder by `deadline`. A missing folder is empty when
/// `may_be_missing` is set.
fn measure(
    path: &Path,
    may_be_missing: bool,
    now: u64,
    deadline: Instant,
    on_space: bool,
) -> Result<u64> {
    let path = path.to_path_buf();
    let shown = path.display().to_string();
    let work = move || match fs::symlink_metadata(&path) {
        Err(e) if may_be_missing && e.kind() == io::ErrorKind::NotFound => Ok(0),
        _ => Ok(scan::scan_until(&path, now, deadline)?.bytes),
    };
    let result = match on_space {
        // A disk that stops responding can block any lookup. The walk's own
        // deadline comes first, as in `scan_within`, so that a slow walk is
        // told apart from a disk that stopped answering.
        true => run::limited(
            deadline.saturating_duration_since(Instant::now()) + space::LIMIT,
            work,
        ),
        false => work(),
    };
    result.with_context(|| format!("measure {shown}"))
}

/// Removes a trashed folder. A disk that goes away meanwhile is an error,
/// because its files look deleted.
fn remove_on(space: Option<&Space>, path: &Path) -> Result<()> {
    let Some(space) = space else {
        return remove(path);
    };
    space.check()?;
    let path = path.to_path_buf();
    // The removal stops by itself at the limit, so one that does not is on a
    // disk that stopped answering.
    let until = Instant::now() + REMOVE_LIMIT;
    let limit = REMOVE_LIMIT + SCAN_LIMIT;
    space.guard(|| run::limited(limit, move || remove_until(&path, Some(until))))?;
    space.check()
}

/// Fails if anything in a folder is on another device. Folders that cannot be
/// read are skipped, because nothing in them can be removed either.
fn stays_on(path: &Path, device: u64) -> Result<()> {
    let mut pending = vec![path.to_path_buf()];
    while let Some(path) = pending.pop() {
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        ensure!(
            meta.dev() == device,
            "{} is on another disk",
            path.display()
        );
        if meta.is_dir() {
            let entries = fs::read_dir(&path).into_iter().flatten().flatten();
            pending.extend(entries.map(|entry| entry.path()));
        }
    }
    Ok(())
}

/// The device of a trash folder, unless another disk is mounted on it.
fn trash_device(trash: &Path) -> Result<u64> {
    let device = fs::metadata(trash)?.dev();
    let home = trash.parent().context("no parent folder")?;
    ensure!(
        fs::metadata(home)?.dev() == device,
        "{} is on another disk",
        trash.display()
    );
    Ok(device)
}

/// A removal that ran out of time. What it removed stays removed, so the next
/// cleanup goes on from there.
#[derive(Debug)]
struct Unfinished;

impl std::fmt::Display for Unfinished {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            "it has too many files to delete in {} minutes; the next cleanup goes on",
            REMOVE_LIMIT.as_secs() / 60
        )
    }
}

impl std::error::Error for Unfinished {}

/// Removes what it can from a folder until `until`, checking the device of
/// each entry on the way. What cannot be removed is left for `remove_until`.
fn clear(path: &Path, device: u64, until: Instant) -> Result<(), Unfinished> {
    for entry in fs::read_dir(path).into_iter().flatten().flatten() {
        if Instant::now() >= until {
            return Err(Unfinished);
        }
        // This does not follow a symlink.
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.dev() != device {
            continue;
        }
        let path = entry.path();
        if meta.is_dir() {
            clear(&path, device, until)?;
            let _ = fs::remove_dir(&path);
        } else {
            let _ = fs::remove_file(&path);
        }
    }
    Ok(())
}

fn remove(path: &Path) -> Result<()> {
    remove_until(path, None)
}

/// Removes a trashed folder, making read-only folders writable if needed.
fn remove_until(path: &Path, until: Option<Instant>) -> Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => result.with_context(|| format!("read {}", path.display()))?,
    };
    let parent = path.parent().context("no parent folder")?;
    let device = trash_device(parent)?;
    if let Some(until) = until
        && meta.is_dir()
        && meta.dev() == device
    {
        // Nothing goes while a disk is mounted in it.
        check_mounts(path)?;
        clear(path, device, until)?;
    }
    // Another disk can be mounted on or in the folder too.
    stays_on(path, device)?;
    let attempt = || match meta.is_dir() {
        true => fs::remove_dir_all(path),
        false => fs::remove_file(path),
    };
    let mut result = attempt();
    if matches!(&result, Err(e) if e.kind() != io::ErrorKind::NotFound) {
        change_owned(path, &["/usr/bin/chflags", "-h", "0"]);
        unlock(path, device);
        // This can look into folders that could not be read before.
        stays_on(path, device)?;
        change_owned(path, &["/bin/chmod", "-h", "-N"]);
        // An access list can keep a folder from being read as well.
        stays_on(path, device)?;
        result = attempt();
    }
    match result {
        Err(e) if e.kind() != io::ErrorKind::NotFound => {
            Err(e).with_context(|| format!("remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

/// Runs a command on folders and files that belong only to this tree. Symlinks
/// and files with other hard links are left alone, because the change would
/// reach outside it.
fn change_owned(path: &Path, command: &[&str]) {
    let _ = Command::new("/usr/bin/find")
        .args(["-P", "-x"])
        .arg(path)
        .args([
            "(", "-type", "d", "-o", "(", "!", "-type", "l", "-links", "1", ")", ")", "-exec",
        ])
        .args(command)
        .args(["{}", "+"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Whether a folder, or a folder in it, is a git checkout. A folder that
/// cannot be read counts as one, so that it stays where it is.
fn has_checkout(dir: &Path) -> bool {
    let is_git = |dir: &Path| fs::symlink_metadata(dir.join(".git")).is_ok();
    if is_git(dir) {
        return true;
    }
    let Ok(mut entries) = fs::read_dir(dir) else {
        return dir.exists();
    };
    entries.any(|entry| match entry {
        Ok(entry) => entry.file_type().is_ok_and(|kind| kind.is_dir()) && is_git(&entry.path()),
        Err(_) => true,
    })
}

/// Makes folders writable. `remove_dir_all` opens one file per level.
fn unlock(path: &Path, device: u64) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if !meta.is_dir() || meta.dev() != device {
        return;
    }
    let _ = fs::set_permissions(path, Permissions::from_mode(0o700));
    for entry in fs::read_dir(path).into_iter().flatten().flatten() {
        unlock(&entry.path(), device);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::FileTimes,
        os::unix::fs::symlink,
        sync::{Arc, Barrier},
        time::{Duration, UNIX_EPOCH},
    };

    struct Fixture {
        _dir: tempfile::TempDir,
        base: PathBuf,
        store: Arc<Store>,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        for project in ["one", "two"] {
            fs::create_dir_all(base.join(project).join("src")).unwrap();
            fs::write(base.join(project).join(".git"), "gitdir: x").unwrap();
        }
        let store = Arc::new(Store::at(&base.join("home")).unwrap());
        Fixture {
            _dir: dir,
            base,
            store,
        }
    }

    impl Fixture {
        fn lease(&self, project: &str) -> (Lease, PathBuf) {
            self.store
                .lease(
                    &self.base.join(project),
                    Some("default"),
                    Some(172_800),
                    None,
                )
                .unwrap()
        }

        fn age(&self, lease: &Lease, hours: u64) {
            self.store.skew.fetch_max(hours * 3600, Ordering::Relaxed);
            let mut lease = self.store.load(&lease.id).unwrap();
            lease.last_lease = self.store.now() - hours * 3600;
            self.store.save(&lease).unwrap();
        }

        fn reap(&self) -> Vec<Outcome> {
            self.reap_with(&mut GitHub::with(None))
        }

        fn reap_with(&self, github: &mut GitHub) -> Vec<Outcome> {
            reap_on(&self.store, github)
        }

        /// A store on the same folder with cleanup's own `limits`.
        fn limited(&self, limits: Limits) -> Store {
            let store = Store::at(self.store.root()).unwrap().with_limits(limits);
            let copy = |from: &std::sync::atomic::AtomicU64, to: &std::sync::atomic::AtomicU64| {
                to.store(from.load(Ordering::Relaxed), Ordering::Relaxed);
            };
            copy(&self.store.skew, &store.skew);
            copy(&self.store.reserve, &store.reserve);
            copy(&self.store.free, &store.free);
            copy(&self.store.space_free, &store.space_free);
            let same_disk = self.store.same_disk.load(Ordering::Relaxed);
            store.same_disk.store(same_disk, Ordering::Relaxed);
            *store.slow.lock().unwrap() = self.store.slow.lock().unwrap().clone();
            store
        }

        /// A store on the same folder that caps lifespans at `idle`.
        fn capped(&self, idle: u64) -> Store {
            let store = Store::at(self.store.root()).unwrap().cap_idle(idle);
            let skew = self.store.skew.load(Ordering::Relaxed);
            store.skew.fetch_max(skew, Ordering::Relaxed);
            store
        }
    }

    fn reap_on(store: &Store, github: &mut GitHub) -> Vec<Outcome> {
        {
            let mut outcomes = Vec::new();
            // A program that another test is starting holds the lock a moment.
            for _ in 0..50 {
                let result = store.reap(false, github, |o| outcomes.push(o));
                match result {
                    Err(e) if e.to_string().contains("another reap") => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    result => {
                        result.unwrap();
                        break;
                    }
                }
            }
            outcomes.retain(|o| !matches!(o, Outcome::Fresh { .. } | Outcome::Emptied { .. }));
            outcomes
        }
    }

    #[test]
    fn reuses_by_project_and_name() {
        let f = fixture();
        let (_, path) = f.lease("one");
        fs::write(path.join("keep"), "x").unwrap();
        assert_eq!(f.lease("one/src").1, path);
        assert!(path.join("keep").exists());
        assert_ne!(f.lease("two").1, path);
        let named = f
            .store
            .lease(&f.base.join("one"), Some("db"), None, None)
            .unwrap();
        assert_ne!(named.1, path);
        assert_eq!(named.0.idle, duration::DEFAULT);
    }

    #[test]
    fn keeps_the_lifespan_unless_changed() {
        let f = fixture();
        let cwd = f.base.join("one");
        f.lease("one");
        assert_eq!(
            f.store
                .lease(&cwd, Some("default"), None, None)
                .unwrap()
                .0
                .idle,
            172_800
        );
        assert_eq!(
            f.store
                .lease(&cwd, Some("default"), Some(3600), None)
                .unwrap()
                .0
                .idle,
            3600
        );
    }

    #[test]
    fn folders_are_private() {
        let f = fixture();
        let (_, path) = f.lease("one");
        for path in [f.store.root(), &path] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        assert!(f.store.root().join(MARKER).exists());
        assert!(f.store.root().join(".metadata_never_index").exists());
    }

    #[test]
    fn concurrent_requests_agree() {
        let f = fixture();
        let barrier = Arc::new(Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (store, cwd, barrier) = (f.store.clone(), f.base.join("one"), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    store.lease(&cwd, Some("default"), None, None).unwrap().1
                })
            })
            .collect();
        let paths: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert!(paths.iter().all(|p| *p == paths[0] && p.is_dir()));
        assert_eq!(f.store.list().unwrap().0.len(), 1);
    }

    #[test]
    fn rejects_bad_names() {
        let f = fixture();
        for name in ["", "a\nb", "a\x1bb", &"x".repeat(65)] {
            assert!(f.store.lease(&f.base, Some(name), None, None).is_err());
        }
    }

    #[test]
    fn odd_names_stay_inside_the_store() {
        let f = fixture();
        for name in ["../../x", "/", "..", "é", "a/b"] {
            let (lease, path) = f.store.lease(&f.base, Some(name), None, None).unwrap();
            assert_eq!(path.parent().unwrap(), f.store.leases());
            assert!(is_id(&lease.id), "{}", lease.id);
        }
    }

    #[test]
    fn refuses_a_folder_it_did_not_create() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("mine"), "x").unwrap();
        assert!(Store::at(dir.path()).is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
        assert!(Store::at(Path::new("relative")).is_err());
    }

    #[test]
    fn deletes_idle_and_keeps_recent() {
        let f = fixture();
        let (idle, idle_path) = f.lease("one");
        let (recent, recent_path) = f.lease("two");
        fs::write(idle_path.join("f"), "x").unwrap();
        f.age(&idle, 49);
        f.age(&recent, 47);
        let outcomes = f.reap();
        assert!(matches!(&outcomes[..], [Outcome::Deleted(d)] if d.path == idle_path));
        assert!(!idle_path.exists() && recent_path.exists());
        assert_eq!(f.store.list().unwrap().0.len(), 1);
        assert_eq!(fs::read_dir(f.store.trash()).unwrap().count(), 0);
        assert_eq!(f.lease("one").1, idle_path);
        assert_eq!(fs::read_dir(&idle_path).unwrap().count(), 0);
    }

    #[test]
    fn a_cap_ends_leases_before_their_lifespan() {
        let f = fixture();
        let (old, old_path) = f.lease("one");
        let (new, new_path) = f.lease("two");
        f.age(&old, 5);
        f.age(&new, 1);
        assert!(f.reap().is_empty());
        let outcomes = reap_on(&f.capped(3 * 3600), &mut GitHub::with(None));
        assert!(matches!(&outcomes[..], [Outcome::Deleted(d)] if d.path == old_path));
        assert!(!old_path.exists() && new_path.exists());
        // A cap above a lease's own lifespan changes nothing.
        let (lease, path) = f.lease("one");
        f.age(&lease, 47);
        let outcomes = reap_on(&f.capped(30 * 86_400), &mut GitHub::with(None));
        assert!(outcomes.is_empty());
        assert!(path.exists());
    }

    #[test]
    fn file_activity_renews() {
        let f = fixture();
        let (lease, path) = f.lease("one");
        f.age(&lease, 100);
        fs::write(path.join("f"), "x").unwrap();
        let time = UNIX_EPOCH + Duration::from_secs(f.store.now() - 3600);
        File::options()
            .write(true)
            .open(path.join("f"))
            .unwrap()
            .set_times(FileTimes::new().set_accessed(time))
            .unwrap();
        assert!(f.reap().is_empty());
        assert!(path.exists());
    }

    #[test]
    fn dry_run_changes_nothing() {
        let f = fixture();
        let (lease, path) = f.lease("one");
        f.age(&lease, 49);
        fs::write(f.store.trash().join("left"), "x").unwrap();
        let record = fs::read(f.store.records().join(format!("{}.json", lease.id))).unwrap();
        let mut outcomes = Vec::new();
        f.store
            .reap(true, &mut GitHub::with(None), |o| outcomes.push(o))
            .unwrap();
        assert!(matches!(outcomes[..], [Outcome::WouldDelete(_)]));
        assert!(path.exists() && f.store.trash().join("left").exists());
        assert_eq!(
            fs::read(f.store.records().join(format!("{}.json", lease.id))).unwrap(),
            record
        );
    }

    #[test]
    fn keeps_folders_in_use() {
        let f = fixture();
        let (lease, path) = f.lease("one");
        fs::write(path.join("f"), "x").unwrap();
        f.age(&lease, 49);
        let mut child = Command::new("/bin/sleep")
            .arg("60")
            .stdin(File::open(path.join("f")).unwrap())
            .spawn()
            .unwrap();
        let outcomes = f.reap();
        let released = f.store.release(&lease.id);
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(
            matches!(&outcomes[..], [Outcome::Busy { reason, .. }] if reason.contains("sleep"))
        );
        assert!(released.unwrap_err().to_string().contains("in use"));
        assert!(path.exists());
        f.store.release(&lease.id).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn invalid_records_delete_nothing() {
        let f = fixture();
        let (lease, path) = f.lease("one");
        let (good, good_path) = f.lease("two");
        f.age(&lease, 49);
        f.age(&good, 49);
        let record = f.store.records().join(format!("{}.json", lease.id));
        let text = fs::read_to_string(&record).unwrap();
        for bad in [
            "{".to_string(),
            text.replace(&lease.id, "../../one"),
            text.replace("\"version\": 1", "\"version\": 2"),
            text.replace("172800", "1"),
            text.replace("/one\"", "/elsewhere\""),
        ] {
            assert_ne!(bad, text);
            fs::write(&record, bad).unwrap();
            f.age(&good, 49);
            let outcomes = f.reap();
            assert!(outcomes.iter().any(|o| matches!(o, Outcome::Kept { .. })));
            assert!(path.exists() && !good_path.exists());
            assert!(
                f.store
                    .lease(&f.base.join("one"), Some("default"), None, None)
                    .is_err()
            );
            f.lease("two");
        }
        assert!(f.base.join("one/src").exists());
    }

    #[test]
    fn never_follows_symlinks() {
        let f = fixture();
        let outside = f.base.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("f"), "x").unwrap();
        let (inside, path) = f.lease("one");
        symlink(&outside, path.join("link")).unwrap();
        let (replaced, replaced_path) = f.lease("two");
        fs::remove_dir(&replaced_path).unwrap();
        symlink(&outside, &replaced_path).unwrap();
        f.age(&inside, 49);
        f.age(&replaced, 49);
        f.reap();
        assert!(!path.exists());
        assert!(replaced_path.is_symlink() && outside.join("f").exists());
        assert!(
            f.store
                .lease(&f.base.join("two"), Some("default"), None, None)
                .is_err()
        );
        assert!(f.store.release(&replaced.id).is_err());
    }

    #[test]
    fn removes_read_only_trees_and_recovers_trash() {
        let f = fixture();
        let left = f.store.trash().join("left/sub");
        fs::create_dir_all(&left).unwrap();
        fs::write(left.join("f"), "x").unwrap();
        fs::set_permissions(&left, Permissions::from_mode(0o500)).unwrap();
        assert!(f.reap().is_empty());
        assert_eq!(fs::read_dir(f.store.trash()).unwrap().count(), 0);
    }

    #[test]
    fn forgets_records_without_folders_once_idle() {
        let f = fixture();
        let (lease, path) = f.lease("one");
        fs::remove_dir(&path).unwrap();
        f.reap();
        assert_eq!(f.store.list().unwrap().0.len(), 1);
        f.age(&lease, 49);
        f.reap();
        assert!(f.store.list().unwrap().0.is_empty());
    }

    #[test]
    fn a_clock_set_back_keeps_the_folder() {
        let f = fixture();
        let (lease, path) = f.lease("one");
        let mut future = lease.clone();
        future.last_lease = f.store.now() + 1_000_000;
        f.store.save(&future).unwrap();
        assert!(f.reap().is_empty());
        assert!(path.exists());
    }

    #[test]
    fn lease_and_reap_never_lose_a_renewed_folder() {
        let f = fixture();
        // On a space, where cleanup's own limits apply.
        space(&f, "a", None);
        for round in 0..6 {
            let (lease, path) = f.lease("one");
            f.age(&lease, 49);
            let (store, cwd) = (f.store.clone(), f.base.join("one"));
            let reaper = {
                // Half the rounds walk without the lock first, as scheduled
                // cleanup does.
                let store = match round % 2 {
                    0 => f.store.clone(),
                    _ => Arc::new(f.limited(Limits::fixed(
                        Duration::from_secs(600),
                        USED_LIMIT,
                        SCAN_LIMIT,
                    ))),
                };
                std::thread::spawn(move || {
                    store.reap(false, &mut GitHub::with(None), |_| {}).unwrap()
                })
            };
            std::thread::sleep(Duration::from_millis(700));
            let (_, leased) = store.lease(&cwd, Some("default"), None, None).unwrap();
            fs::write(leased.join("mine"), "x").unwrap();
            reaper.join().unwrap();
            assert!(path.join("mine").exists());
            assert_eq!(f.store.list().unwrap().0.len(), 1);
            fs::remove_file(path.join("mine")).unwrap();
        }
    }

    #[test]
    fn only_one_reap_runs() {
        let f = fixture();
        let file = f.store.lock_file("reap.lock").unwrap();
        file.lock().unwrap();
        assert!(
            f.store
                .reap(false, &mut GitHub::with(None), |_| {})
                .is_err()
        );
    }

    #[test]
    fn concurrent_creation_works() {
        for _ in 0..10 {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("home");
            let barrier = Arc::new(Barrier::new(8));
            let threads: Vec<_> = (0..8)
                .map(|_| {
                    let (root, barrier) = (root.clone(), barrier.clone());
                    std::thread::spawn(move || {
                        barrier.wait();
                        Store::at(&root).map(|_| ())
                    })
                })
                .collect();
            for thread in threads {
                thread.join().unwrap().unwrap();
            }
        }
    }

    #[test]
    fn deletes_protected_folders() {
        let f = fixture();
        let (lease, path) = f.lease("one");
        fs::write(path.join("f"), "x").unwrap();
        let run = |program: &str, args: &[&str]| {
            assert!(
                Command::new(program)
                    .args(args)
                    .arg(path.join("f"))
                    .status()
                    .unwrap()
                    .success()
            );
        };
        run("/usr/bin/chflags", &["uchg"]);
        fs::set_permissions(&path, Permissions::from_mode(0o555)).unwrap();
        f.age(&lease, 49);
        assert!(matches!(&f.reap()[..], [Outcome::Deleted(_)]));
        assert_eq!(fs::read_dir(f.store.trash()).unwrap().count(), 0);
        let (lease, path) = f.lease("two");
        fs::write(path.join("f"), "x").unwrap();
        let status = Command::new("/bin/chmod")
            .args(["+a", "everyone deny delete,delete_child"])
            .arg(path.join("f"))
            .status();
        assert!(status.unwrap().success());
        f.store.release(&lease.id).unwrap();
        assert_eq!(fs::read_dir(f.store.trash()).unwrap().count(), 0);
    }

    #[test]
    fn reports_folders_without_records() {
        let f = fixture();
        fs::create_dir(f.store.leases().join("orphan")).unwrap();
        assert!(matches!(&f.reap()[..], [Outcome::Kept { what, .. }] if what.ends_with("/orphan")));
        assert!(f.store.leases().join("orphan").exists());
    }

    #[test]
    fn stray_files_among_folders_are_left_alone_quietly() {
        let f = fixture();
        fs::write(f.store.leases().join("build.log"), "x").unwrap();
        assert!(f.reap().is_empty());
        assert!(f.store.leases().join("build.log").exists());
    }

    #[test]
    fn cleanup_never_changes_linked_files() {
        let f = fixture();
        let outside = f.base.join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("hard"), "x").unwrap();
        let run = |program: &str, args: &[&str], path: &Path| {
            let output = Command::new(program).args(args).arg(path).output().unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stdout).unwrap()
        };
        let (lease, path) = f.lease("one");
        symlink(&outside, path.join("link")).unwrap();
        fs::hard_link(outside.join("hard"), path.join("hard")).unwrap();
        for target in [&outside, &outside.join("hard")] {
            run("/bin/chmod", &["+a", "everyone deny writeattr"], target);
        }
        fs::create_dir(path.join("locked")).unwrap();
        fs::write(path.join("locked/f"), "x").unwrap();
        run("/usr/bin/chflags", &["uchg"], &path.join("locked/f"));
        f.store.release(&lease.id).unwrap();
        for target in [&outside, &outside.join("hard")] {
            assert!(run("/bin/ls", &["-lde"], target).contains("deny writeattr"));
        }
    }

    #[test]
    fn removes_deep_trees() {
        let f = fixture();
        let (lease, path) = f.lease("one");
        let mut deep = path.clone();
        for _ in 0..300 {
            deep.push("d");
        }
        fs::create_dir_all(&deep).unwrap();
        raise_file_limit();
        f.store.release(&lease.id).unwrap();
        assert_eq!(fs::read_dir(f.store.trash()).unwrap().count(), 0);
    }

    fn merged(tip: &str) -> String {
        merge::tests::pull("MERGED", "\"2100-01-01T00:00:00Z\"", tip)
    }

    /// A merge lease on branch `feat/x`.
    fn merge_lease(f: &Fixture) -> (PathBuf, Lease, PathBuf) {
        let repo = merge::tests::repo(&f.base);
        let (lease, path) = f
            .store
            .lease(&repo, None, None, Some(Until::Merge))
            .unwrap();
        (repo, lease, path)
    }

    fn github(f: &Fixture, list: &str) -> GitHub {
        GitHub::with(Some(merge::tests::fake_gh(&f.base, list, "{}", "")))
    }

    fn binding(lease: &Lease) -> &Binding {
        lease.merge.as_ref().unwrap().binding.as_ref().unwrap()
    }

    fn skip(f: &Fixture, seconds: u64) {
        f.store.skew.fetch_add(seconds, Ordering::Relaxed);
    }

    #[test]
    fn a_merge_ends_the_lease_after_a_quiet_hour() {
        let f = fixture();
        let (_, lease, path) = merge_lease(&f);
        assert_eq!(lease.idle, MERGE_DEFAULT);
        let tip = binding(&lease).tip.clone();
        skip(&f, 7200);
        let outcomes = f.reap_with(&mut github(&f, &merged(&tip)));
        assert!(matches!(
            &outcomes[..],
            [Outcome::Merged { dry_run: false, .. }]
        ));
        assert!(path.exists());
        let mut again = github(&f, &merged(&tip));
        skip(&f, QUIET - 100);
        assert!(f.reap_with(&mut again).is_empty());
        skip(&f, 200);
        // GitHub must confirm it again.
        let open = merge::tests::pull("OPEN", "null", &tip);
        let outcomes = f.reap();
        assert!(
            outcomes.iter().any(|o| matches!(o, Outcome::Busy { .. })),
            "{outcomes:?}"
        );
        f.reap_with(&mut github(&f, &open));
        assert!(path.exists() && f.store.load(&lease.id).unwrap().ended().is_none());
        f.reap_with(&mut github(&f, &merged(&tip)));
        skip(&f, QUIET + 100);
        let outcomes = f.reap_with(&mut github(&f, &merged(&tip)));
        assert!(
            matches!(&outcomes[..], [Outcome::Deleted(d)] if d.reason == Reason::Merged(7)),
            "{outcomes:?}"
        );
        assert!(!path.exists());
    }

    #[test]
    fn a_branch_git_cannot_read_is_reported_as_unchecked() {
        let f = fixture();
        let (repo, lease, path) = merge_lease(&f);
        fs::write(repo.join(".git/refs/heads/feat/x"), "garbage").unwrap();
        let tip = binding(&lease).tip.clone();
        let outcomes = f.reap_with(&mut github(&f, &merged(&tip)));
        assert!(
            matches!(&outcomes[..], [Outcome::Unchecked(why)] if why.starts_with(&lease.id)),
            "{outcomes:?}"
        );
        assert!(path.exists());
        // A deleted repository cannot come back, so it is not reported again.
        fs::remove_dir_all(&repo).unwrap();
        assert!(f.reap_with(&mut github(&f, &merged(&tip))).is_empty());
        assert!(path.exists());
    }

    #[test]
    fn a_lease_call_after_the_merge_starts_over() {
        let f = fixture();
        let (repo, lease, path) = merge_lease(&f);
        let tip = binding(&lease).tip.clone();
        f.reap_with(&mut github(&f, &merged(&tip)));
        skip(&f, QUIET + 100);
        let (again, _) = f.store.lease(&repo, None, None, None).unwrap();
        assert!(again.ended().is_none());
        assert_eq!(binding(&again).since, binding(&lease).since);
        assert!(matches!(&f.reap()[..], [Outcome::Unchecked(_)]));
        assert!(path.exists());
        // It ends again after another quiet hour.
        f.reap_with(&mut github(&f, &merged(&tip)));
        skip(&f, QUIET + 100);
        let outcomes = f.reap_with(&mut github(&f, &merged(&tip)));
        assert!(matches!(&outcomes[..], [Outcome::Deleted(_)]));
    }

    #[test]
    fn only_a_confirmed_merge_shortens_a_lease() {
        let f = fixture();
        let (_, lease, path) = merge_lease(&f);
        let tip = binding(&lease).tip.clone();
        let other = "0".repeat(40);
        for list in [
            "[]".to_string(),
            "garbage".into(),
            merge::tests::pull("CLOSED", "null", &tip),
            merge::tests::pull("OPEN", "null", &tip),
            merged(&other),
            merged(&tip).replace("feat/x", "other"),
        ] {
            f.reap_with(&mut github(&f, &list));
            skip(&f, QUIET + 100);
            f.reap();
            assert!(path.exists(), "{list}");
        }
        skip(&f, MERGE_DEFAULT);
        let outcomes = f.reap();
        assert!(
            matches!(&outcomes[..], [Outcome::Deleted(d), Outcome::Unchecked(_)] if d.reason == Reason::Idle),
            "{outcomes:?}"
        );
    }

    #[test]
    fn a_renewal_before_the_lock_wins() {
        let f = fixture();
        let (lease, path) = f.lease("one");
        f.age(&lease, 49);
        let stale = f.store.load(&lease.id).unwrap();
        f.lease("one");
        assert_eq!(f.store.reap_one(&stale, false, None).unwrap(), None);
        assert!(path.exists());
    }

    #[test]
    fn stamps_differ_when_the_clock_goes_back() {
        let f = fixture();
        let (repo, lease, _) = merge_lease(&f);
        let mut ahead = lease.clone();
        let old = u64::MAX - 9;
        ahead
            .merge
            .as_mut()
            .unwrap()
            .binding
            .as_mut()
            .unwrap()
            .stamp = old;
        f.store.save(&ahead).unwrap();
        let (new, _) = f.store.lease(&repo, None, None, None).unwrap();
        assert_eq!(binding(&new).stamp, old + 1);
    }

    #[test]
    fn a_newer_merged_commit_restarts_the_quiet_hour() {
        use merge::tests::sh;
        let f = fixture();
        let (repo, lease, path) = merge_lease(&f);
        f.reap_with(&mut github(&f, &merged(&binding(&lease).tip)));
        skip(&f, QUIET + 100);
        sh(&repo, &["commit", "-q", "--allow-empty", "-m", "c"]);
        let tip = sh(&repo, &["rev-parse", "HEAD"]);
        f.reap_with(&mut github(&f, &merged(&tip)));
        assert!(path.exists());
        skip(&f, QUIET + 100);
        f.reap_with(&mut github(&f, &merged(&tip)));
        assert!(!path.exists());
    }

    #[test]
    fn newer_work_after_a_merge_keeps_the_folder() {
        use merge::tests::sh;
        let f = fixture();
        let (repo, lease, path) = merge_lease(&f);
        let tip = binding(&lease).tip.clone();
        let list = merged(&tip);
        f.reap_with(&mut github(&f, &list));
        skip(&f, QUIET + 100);
        // Another branch is checked out.
        sh(&repo, &["switch", "-q", "-c", "other"]);
        assert!(
            matches!(&f.reap_with(&mut github(&f, &list))[..], [Outcome::Busy { reason, .. }] if reason.contains("other"))
        );
        // The branch has a newer commit, so the merge no longer counts.
        sh(&repo, &["switch", "-q", "feat/x"]);
        sh(&repo, &["commit", "-q", "--allow-empty", "-m", "c"]);
        let outcomes = f.reap_with(&mut github(&f, &list.replace(&tip, &"0".repeat(40))));
        assert!(!outcomes.iter().any(|o| matches!(o, Outcome::Deleted(_))));
        assert!(f.store.load(&lease.id).unwrap().ended().is_none());
        assert!(path.exists());
    }

    #[test]
    fn a_deleted_branch_and_worktree_still_count() {
        use merge::tests::sh;
        let f = fixture();
        let repo = merge::tests::repo(&f.base);
        sh(&repo, &["switch", "-q", "main"]);
        let tree = f.base.join("tree");
        sh(
            &repo,
            &["worktree", "add", "-q", tree.to_str().unwrap(), "feat/x"],
        );
        let (lease, path) = f
            .store
            .lease(&tree, None, None, Some(Until::Merge))
            .unwrap();
        let tip = binding(&lease).tip.clone();
        sh(&repo, &["worktree", "remove", tree.to_str().unwrap()]);
        sh(&repo, &["branch", "-q", "-D", "feat/x"]);
        f.reap_with(&mut github(&f, &merged(&tip)));
        skip(&f, QUIET + 100);
        f.reap_with(&mut github(&f, &merged(&tip)));
        assert!(!path.exists());
    }

    #[test]
    fn use_after_a_merge_keeps_the_folder() {
        let f = fixture();
        let (_, lease, path) = merge_lease(&f);
        let tip = binding(&lease).tip.clone();
        f.reap_with(&mut github(&f, &merged(&tip)));
        skip(&f, QUIET + 100);
        fs::write(path.join("f"), "x").unwrap();
        let used = UNIX_EPOCH + Duration::from_secs(f.store.now() - 60);
        let file = File::options().write(true).open(path.join("f")).unwrap();
        file.set_times(FileTimes::new().set_modified(used)).unwrap();
        assert!(f.reap_with(&mut github(&f, &merged(&tip))).is_empty());
        skip(&f, QUIET);
        let mut child = Command::new("/bin/sleep")
            .arg("60")
            .current_dir(&path)
            .spawn()
            .unwrap();
        let outcomes = f.reap_with(&mut github(&f, &merged(&tip)));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(
            matches!(&outcomes[..], [Outcome::Busy { .. }]),
            "{outcomes:?}"
        );
        assert!(path.exists());
    }

    #[test]
    fn a_merge_dry_run_changes_nothing() {
        let f = fixture();
        let (_, lease, _) = merge_lease(&f);
        let tip = binding(&lease).tip.clone();
        let mut outcomes = Vec::new();
        f.store
            .reap(true, &mut github(&f, &merged(&tip)), |o| outcomes.push(o))
            .unwrap();
        assert!(matches!(
            &outcomes[0],
            Outcome::Merged { dry_run: true, .. }
        ));
        assert_eq!(f.store.load(&lease.id).unwrap(), lease);
    }

    #[test]
    fn a_lease_call_during_the_merge_check_wins() {
        let f = fixture();
        let (repo, lease, path) = merge_lease(&f);
        let tip = binding(&lease).tip.clone();
        skip(&f, 60);
        let go = f.base.join("go");
        let script = format!("while [ ! -e '{}' ]; do sleep 0.1; done", go.display());
        let gh = merge::tests::fake_gh(&f.base, &merged(&tip), "{}", &script);
        let reaper = {
            let store = f.store.clone();
            std::thread::spawn(move || {
                store
                    .reap(false, &mut GitHub::with(Some(gh)), |_| {})
                    .unwrap()
            })
        };
        while !f.base.join("calls").exists() && !reaper.is_finished() {
            std::thread::sleep(Duration::from_millis(20));
        }
        // Not blocked by the request, which waits for `go`.
        f.store.lease(&repo, None, None, None).unwrap();
        let waiting = !reaper.is_finished();
        fs::write(go, "").unwrap();
        assert!(waiting);
        reaper.join().unwrap();
        assert!(f.store.load(&lease.id).unwrap().ended().is_none());
        assert!(path.exists());
    }

    #[test]
    fn changing_what_ends_a_lease() {
        use merge::tests::sh;
        let f = fixture();
        let repo = merge::tests::repo(&f.base);
        let lease = |idle, until| f.store.lease(&repo, None, idle, until).unwrap().0;
        assert_eq!(lease(None, None).idle, duration::DEFAULT);
        assert_eq!(lease(None, Some(Until::Merge)).idle, MERGE_DEFAULT);
        assert_eq!(lease(Some(3600), None).idle, 3600);
        assert!(lease(None, None).merge.is_some());
        let idle = lease(None, Some(Until::Idle));
        // A chosen lifespan stays, and the default ends with the merge lease.
        assert_eq!((idle.idle, idle.merge), (3600, None));
        assert_eq!(lease(None, Some(Until::Merge)).idle, MERGE_DEFAULT);
        assert_eq!(lease(None, None).idle, MERGE_DEFAULT);
        assert_eq!(lease(None, Some(Until::Idle)).idle, 3600);
        for chosen in [MERGE_DEFAULT, 90 * 86_400] {
            lease(Some(chosen), Some(Until::Merge));
            assert_eq!(lease(None, Some(Until::Idle)).idle, chosen);
        }
        assert_eq!(lease(Some(3600), Some(Until::Merge)).idle, 3600);
        // Another branch starts over.
        let old = lease(None, None);
        skip(&f, 10);
        sh(&repo, &["switch", "-q", "-c", "other"]);
        let new = lease(None, None);
        assert_eq!(binding(&new).branch, "other");
        assert!(binding(&new).since > binding(&old).since);
        // A rebase detaches HEAD, and tracking goes on afterwards.
        sh(&repo, &["switch", "-q", "--detach"]);
        let detached = lease(None, None);
        assert_eq!(
            (detached.merge, detached.idle),
            (Some(Merge::default()), 3600)
        );
        sh(&repo, &["switch", "-q", "feat/x"]);
        assert_eq!(binding(&lease(None, None)).branch, "feat/x");
    }

    #[test]
    fn untracked_merges_fall_back_to_idle() {
        let f = fixture();
        let leased = f
            .store
            .lease_as(&f.base, None, None, Some(Until::Merge), None, None)
            .unwrap();
        let (lease, path) = (leased.lease, leased.path);
        assert!(leased.untracked.unwrap().contains("not a Git repository"));
        assert_eq!((lease.merge, lease.idle), (None, duration::DEFAULT));
        assert!(path.exists());
    }

    #[test]
    fn remembers_the_last_known_agent() {
        let f = fixture();
        let lease = |agent: Option<&str>| {
            let agent = agent.map(String::from);
            let cwd = f.base.join("one");
            f.store
                .lease_as(&cwd, None, None, None, None, agent)
                .unwrap()
                .lease
                .agent
        };
        assert_eq!(lease(None), None);
        assert_eq!(lease(Some("claude")).as_deref(), Some("claude"));
        assert_eq!(lease(None).as_deref(), Some("claude"));
        assert_eq!(lease(Some("codex")).as_deref(), Some("codex"));
    }

    /// Sets the max of the sublet folder.
    fn local_max(f: &Fixture, max: u64) {
        let change = space::Change {
            max: Some(space::Limit(Some(max))),
            ..Default::default()
        };
        space::set(&f.store, space::LOCAL, change).unwrap();
    }

    fn fresh_reasons(f: &Fixture) -> Vec<String> {
        let mut reasons = Vec::new();
        f.store
            .reap(true, &mut GitHub::with(None), |o| {
                if let Outcome::Fresh { reason, .. } = o {
                    reasons.push(reason);
                }
            })
            .unwrap();
        reasons
    }

    #[test]
    fn an_oversized_folder_is_deleted_once_quiet() {
        let f = fixture();
        local_max(&f, 1_000_000);
        let (lease, path) = f.lease("one");
        fs::write(path.join("f"), vec![0; 2_000_000]).unwrap();
        assert!(f.reap().is_empty());
        assert!(path.exists());
        let size = usage::lease(f.store.root(), &lease.id, f.store.now());
        assert!(size.is_some_and(|size| size >= 2_000_000), "{size:?}");
        skip(&f, OVERSIZE_QUIET + 100);
        let outcomes = f.reap();
        assert!(
            matches!(&outcomes[..], [Outcome::Deleted(d)] if d.reason == Reason::Oversize(1_000_000)),
            "{outcomes:?}"
        );
        assert_eq!(
            Reason::Oversize(1_000_000).label(),
            "over its max of 1.0 MB"
        );
        assert!(!path.exists());
    }

    #[test]
    fn an_oversized_folder_in_use_stays() {
        let f = fixture();
        local_max(&f, 1_000_000);
        let (_, path) = f.lease("one");
        fs::write(path.join("f"), vec![0; 2_000_000]).unwrap();
        skip(&f, OVERSIZE_QUIET + 100);
        let mut child = Command::new("/bin/sleep")
            .arg("60")
            .stdin(File::open(path.join("f")).unwrap())
            .spawn()
            .unwrap();
        let outcomes = f.reap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(
            matches!(&outcomes[..], [Outcome::Busy { reason, .. }] if reason.contains("sleep")),
            "{outcomes:?}"
        );
        assert!(path.join("f").exists());
    }

    /// A time left such as "14m". A slow run can show less than the 15m
    /// that `duration::parse` takes.
    fn minutes(left: &str) -> u64 {
        left.strip_suffix('m').unwrap().parse().unwrap()
    }

    #[test]
    fn an_oversized_folder_is_explained() {
        let f = fixture();
        local_max(&f, 1_000_000);
        let (_, path) = f.lease("one");
        fs::write(path.join("f"), vec![0; 2_000_000]).unwrap();
        let reasons = fresh_reasons(&f);
        assert!(
            matches!(&reasons[..], [r] if r.ends_with("left; over its max of 1.0 MB")
                && !r.starts_with("at least")
                && minutes(r.split(' ').next().unwrap()) * 60 <= OVERSIZE_QUIET),
            "{reasons:?}"
        );
    }

    #[test]
    fn the_smaller_max_applies() {
        let f = fixture();
        local_max(&f, 1_000_000);
        let cwd = f.base.join("one");
        let lease = |name, max| {
            f.store
                .lease_as(&cwd, Some(name), None, None, max, None)
                .unwrap()
                .lease
        };
        let large = lease("large", Some(5_000_000));
        assert_eq!(f.store.max_of(&large).unwrap(), Some(1_000_000));
        let small = lease("small", Some(500_000));
        assert_eq!(f.store.max_of(&small).unwrap(), Some(500_000));
        assert_eq!(f.store.max_of(&f.store.leave(&small)).unwrap(), None);
        let none = lease("none", None);
        assert_eq!(f.store.max_of(&none).unwrap(), Some(1_000_000));
        space(&f, "a", None);
        let cwd = f.base.join("two");
        let on_space = |name, max| {
            f.store
                .lease_as(&cwd, Some(name), None, None, max, None)
                .unwrap()
                .lease
        };
        let own = on_space("own", Some(5_000_000));
        assert!(own.space.is_some());
        assert_eq!(f.store.max_of(&own).unwrap(), Some(5_000_000));
        let plain = on_space("plain", None);
        assert_eq!(f.store.max_of(&plain).unwrap(), None);
    }

    #[test]
    fn max_is_kept_across_calls() {
        let f = fixture();
        let cwd = f.base.join("one");
        let lease = |max| {
            f.store
                .lease_as(&cwd, None, None, None, max, None)
                .unwrap()
                .lease
        };
        assert_eq!(lease(Some(5_000_000)).max, Some(5_000_000));
        assert_eq!(lease(None).max, Some(5_000_000));
        let changed = lease(Some(7_000_000));
        assert_eq!(changed.max, Some(7_000_000));
        assert_eq!(f.store.load(&changed.id).unwrap().max, Some(7_000_000));
        assert!(
            f.store
                .lease_as(&cwd, None, None, None, Some(0), None)
                .is_err()
        );
        let record = f.store.records().join(format!("{}.json", changed.id));
        let text = fs::read_to_string(&record).unwrap();
        fs::write(&record, text.replace("7000000", "0")).unwrap();
        assert!(f.store.load(&changed.id).is_err());
    }

    #[test]
    fn the_lease_call_reports_its_cached_size() {
        let f = fixture();
        let cwd = f.base.join("one");
        let lease = |name| {
            f.store
                .lease_as(&cwd, Some(name), None, None, None, None)
                .unwrap()
        };
        let first = lease("build");
        assert_eq!(first.size, None);
        assert_eq!(first.max, Some(space::LOCAL_MAX));
        let id = first.lease.id;
        usage::record(
            f.store.root(),
            usage::mark(f.store.root()),
            &[],
            &[(id.clone(), 42)],
            f.store.now(),
        );
        let again = lease("build");
        assert_eq!((again.size, again.max), (Some(42), Some(space::LOCAL_MAX)));
        // A folder made after a release starts with no size.
        f.store.release(&id).unwrap();
        assert_eq!(lease("build").size, None);
    }

    #[test]
    fn plain_records_keep_the_old_format() {
        let f = fixture();
        let (lease, _) = f.lease("one");
        let record = f.store.records().join(format!("{}.json", lease.id));
        let text = fs::read_to_string(&record).unwrap();
        assert!(!text.contains("agent") && !text.contains("merge"));
        let bad = text.replacen('{', "{\"agent\": \"a\\u001b[2J\",", 1);
        fs::write(&record, bad).unwrap();
        assert!(f.store.load(&lease.id).is_err());
    }

    #[test]
    fn never_adopts_a_folder_with_files() {
        let f = fixture();
        let (lease, path) = f.lease("one");
        f.store.release(&lease.id).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("mine"), "x").unwrap();
        let cwd = f.base.join("one");
        assert!(f.store.lease(&cwd, None, None, None).is_err());
        assert!(path.join("mine").exists() && f.store.list().unwrap().0.is_empty());
        fs::remove_file(path.join("mine")).unwrap();
        assert!(f.store.lease(&cwd, None, None, None).is_ok());
    }

    #[test]
    fn a_confirmation_covers_only_the_folder_shown() {
        let f = fixture();
        let (lease, path) = f.lease("one");
        let shown = f.store.show().unwrap().0[0].folder;
        assert!(shown.is_some());
        f.lease("one");
        f.store.set_idle(&lease.id, shown, 3600).unwrap();
        f.store.release(&lease.id).unwrap();
        f.lease("one");
        fs::write(path.join("new"), "x").unwrap();
        assert!(f.store.release_shown(&lease.id, shown).is_err());
        assert!(f.store.set_idle(&lease.id, shown, 7200).is_err());
        assert!(path.join("new").exists());
        let shown = f.store.show().unwrap().0[0].folder;
        f.store.release_shown(&lease.id, shown).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn leasing_inside_a_lease_renews_it() {
        let f = fixture();
        let cwd = f.base.join("one");
        let (_, path) = f.store.lease(&cwd, Some("build"), None, None).unwrap();
        fs::create_dir_all(path.join("sub/deep")).unwrap();
        let lease = |cwd: &Path, name| f.store.lease(cwd, name, None, None).map(|l| l.1);
        assert_eq!(lease(&path, None).unwrap(), path);
        assert_eq!(lease(&path.join("sub/deep"), Some("build")).unwrap(), path);
        symlink(path.join("sub"), cwd.join("dist")).unwrap();
        assert_eq!(lease(&cwd.join("dist"), Some("build")).unwrap(), path);
        let other = lease(&path, Some("other")).unwrap();
        assert_eq!(lease(&cwd, Some("other")).unwrap(), other);
        assert!(f.store.find(&path, "build").is_ok() && f.store.find(&cwd, "none").is_err());
        // A repository cloned there is its own project.
        fs::create_dir_all(path.join("clone/src")).unwrap();
        fs::write(path.join("clone/.git"), "gitdir: x").unwrap();
        assert!(
            ![&path, &other].contains(&&lease(&path.join("clone/src"), Some("build")).unwrap())
        );
        assert!(lease(&f.store.trash(), None).is_err());
        fs::create_dir(f.store.leases().join("orphan")).unwrap();
        assert!(lease(&f.store.leases().join("orphan"), None).is_err());
    }

    #[test]
    fn reports_what_really_happened() {
        let f = fixture();
        let (lease, path) = f.lease("one");
        fs::remove_dir(&path).unwrap();
        f.age(&lease, 49);
        assert!(matches!(&f.reap()[..], [Outcome::Forgotten { .. }]));
        let (lease, path) = f.lease("one");
        fs::remove_dir(&path).unwrap();
        assert_eq!(f.store.release(&lease.id).unwrap(), Released::Forgotten);
        // A locked file with a link elsewhere cannot be removed.
        let (lease, path) = f.lease("one");
        fs::write(f.base.join("hard"), "x").unwrap();
        fs::hard_link(f.base.join("hard"), path.join("hard")).unwrap();
        let flag = |flag: &str| {
            let status = Command::new("/usr/bin/chflags")
                .arg(flag)
                .arg(f.base.join("hard"))
                .status();
            assert!(status.unwrap().success());
        };
        flag("uchg");
        let released = f.store.release(&lease.id);
        flag("nouchg");
        assert!(matches!(released.unwrap(), Released::Trashed(_)));
        assert!(f.reap().is_empty());
        assert_eq!(fs::read_dir(f.store.trash()).unwrap().count(), 0);
    }

    #[test]
    fn missing_projects_are_shown() {
        let f = fixture();
        f.lease("one");
        assert!(!f.store.show().unwrap().0[0].orphan);
        fs::rename(f.base.join("one"), f.base.join("moved")).unwrap();
        assert!(f.store.show().unwrap().0[0].orphan);
    }

    #[test]
    fn a_lease_whose_project_is_gone_ends_after_an_hour() {
        let f = fixture();
        let (_, path) = f.lease("one");
        fs::write(path.join("f"), "x").unwrap();
        let (_, kept) = f.lease("two");
        fs::remove_dir_all(f.base.join("one")).unwrap();
        assert!(f.reap().is_empty());
        let mut fresh = Vec::new();
        f.store
            .reap(true, &mut GitHub::with(None), |o| {
                if let Outcome::Fresh { reason, .. } = o {
                    fresh.push(reason);
                }
            })
            .unwrap();
        assert_eq!(fresh.len(), 2, "{fresh:?}");
        assert_eq!(
            fresh
                .iter()
                .filter(|r| r.ends_with("; its project is gone"))
                .count(),
            1,
            "{fresh:?}"
        );
        skip(&f, QUIET + 100);
        let outcomes = f.reap();
        assert!(
            matches!(&outcomes[..], [Outcome::Deleted(d)] if d.reason == Reason::Orphaned),
            "{outcomes:?}"
        );
        assert!(!path.exists() && kept.exists());
    }

    #[test]
    fn an_unmounted_project_disk_is_not_gone() {
        let dir = tempfile::tempdir().unwrap();
        let volumes = dir.path().join("Volumes");
        let project = volumes.join("SSD").join("proj");
        fs::create_dir(&volumes).unwrap();
        assert!(!orphan_at(&project, &volumes));
        fs::create_dir(volumes.join("SSD")).unwrap();
        assert!(orphan_at(&project, &volumes));
        assert!(!orphan_at(dir.path(), &volumes));
        assert!(orphan_at(&dir.path().join("gone"), &volumes));
    }

    #[test]
    fn a_rewritten_branch_ends_only_when_merged_as_it_is() {
        use merge::tests::sh;
        let f = fixture();
        let (repo, lease, path) = merge_lease(&f);
        sh(
            &repo,
            &["commit", "-q", "--amend", "--allow-empty", "-m", "amended"],
        );
        let tip = sh(&repo, &["rev-parse", "HEAD"]);
        // A pull request that ends somewhere else proves nothing.
        let elsewhere = merged(&"0".repeat(40));
        let has_tip = format!(r#"{{"commits":[{{"oid":"{tip}"}}]}}"#);
        for _ in 0..2 {
            let gh = merge::tests::fake_gh(&f.base, &elsewhere, &has_tip, "");
            f.reap_with(&mut GitHub::with(Some(gh)));
            skip(&f, QUIET + 100);
        }
        assert!(path.exists());
        // A new lease covers the rewritten branch, so containing it is enough.
        f.store.lease(&repo, None, None, None).unwrap();
        for _ in 0..2 {
            let gh = merge::tests::fake_gh(&f.base, &elsewhere, &has_tip, "");
            f.reap_with(&mut GitHub::with(Some(gh)));
            skip(&f, QUIET + 100);
        }
        assert!(!path.exists() && f.store.load(&lease.id).is_err());
        // Without one, the pull request must end at the latest commit.
        let (lease, path) = f
            .store
            .lease(&repo, Some("two"), None, Some(Until::Merge))
            .unwrap();
        let amend = ["commit", "-q", "--amend", "--allow-empty", "-m", "again"];
        sh(&repo, &amend);
        let tip = sh(&repo, &["rev-parse", "HEAD"]);
        for _ in 0..2 {
            f.reap_with(&mut github(&f, &merged(&tip)));
            skip(&f, QUIET + 100);
        }
        assert!(!path.exists() && f.store.load(&lease.id).is_err());
    }

    #[test]
    fn a_renewal_in_the_same_second_is_noticed() {
        let f = fixture();
        let (repo, lease, _) = merge_lease(&f);
        let (again, _) = f.store.lease(&repo, None, None, None).unwrap();
        assert_ne!(binding(&lease).stamp, binding(&again).stamp);
        let mut stale = lease.clone();
        let mut github = github(&f, &merged(&binding(&lease).tip));
        f.store
            .check_merge(&mut stale, false, &mut github, &mut |_| {})
            .unwrap();
        assert_eq!(f.store.load(&lease.id).unwrap(), again);
    }

    #[test]
    fn concurrent_calls_keep_the_merge_setting() {
        let f = fixture();
        let repo = merge::tests::repo(&f.base);
        for _ in 0..5 {
            let threads: Vec<_> = [Some(Until::Merge), None, None]
                .into_iter()
                .map(|until| {
                    let (store, repo) = (f.store.clone(), repo.clone());
                    std::thread::spawn(move || {
                        store
                            .lease_as(&repo, None, None, until, None, None)
                            .unwrap()
                            .untracked
                    })
                })
                .collect();
            for thread in threads {
                assert_eq!(thread.join().unwrap(), None);
            }
            let lease = f.store.list().unwrap().0.remove(0);
            assert_eq!(binding(&lease).branch, "feat/x");
            f.store.lease(&repo, None, None, Some(Until::Idle)).unwrap();
        }
    }

    #[test]
    fn looking_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        assert!(!Store::is_present(&missing).unwrap() && !missing.exists());
        assert!(!Store::is_present(dir.path()).unwrap());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
        assert!(Store::is_present(Path::new("relative")).is_err());
        fs::write(dir.path().join("mine"), "x").unwrap();
        assert!(Store::is_present(dir.path()).is_err());
        assert!(Store::is_present(fixture().store.root()).unwrap());
    }

    #[test]
    fn explains_why_a_folder_stays() {
        let f = fixture();
        let (_, lease, _) = merge_lease(&f);
        let mut reasons = Vec::new();
        f.store
            .reap(true, &mut github(&f, "[]"), |o| {
                if let Outcome::Fresh { what, reason } = o {
                    reasons.push((what, reason));
                }
            })
            .unwrap();
        assert_eq!(reasons.len(), 1);
        assert_eq!(reasons[0].0, lease.id);
        assert!(reasons[0].1.contains("left; feat/x is not merged"));
    }

    #[test]
    fn a_lease_before_the_first_commit_ends_with_the_merge() {
        use merge::tests::sh;
        let f = fixture();
        let repo = merge::tests::repo(&f.base);
        sh(&repo, &["reset", "-q", "--hard", "main"]);
        let (_, path) = f
            .store
            .lease(&repo, None, None, Some(Until::Merge))
            .unwrap();
        // An unfinished branch is not merged, though main contains it.
        f.reap_with(&mut github(&f, "[]"));
        skip(&f, QUIET + 100);
        f.reap_with(&mut github(&f, "[]"));
        assert!(path.exists());
        sh(&repo, &["commit", "-q", "--allow-empty", "-m", "first"]);
        let tip = sh(&repo, &["rev-parse", "HEAD"]);
        for _ in 0..2 {
            f.reap_with(&mut github(&f, &merged(&tip)));
            skip(&f, QUIET + 100);
        }
        assert!(!path.exists());
    }

    #[test]
    fn denied_writes_give_advice() {
        let f = fixture();
        let lock = f.store.root().join("lock");
        f.lease("one");
        fs::set_permissions(&lock, Permissions::from_mode(0o400)).unwrap();
        let error = f.store.release("x").unwrap_err();
        fs::set_permissions(&lock, Permissions::from_mode(0o600)).unwrap();
        assert!(format!("{error:#}").contains("allow that folder"));
    }

    #[test]
    fn a_failed_renewal_changes_nothing() {
        let f = fixture();
        let (lease, path) = f.lease("one");
        fs::remove_dir(&path).unwrap();
        fs::write(&path, "x").unwrap();
        let cwd = f.base.join("one");
        assert!(f.store.lease(&cwd, None, Some(3600), None).is_err());
        assert_eq!(f.store.load(&lease.id).unwrap(), lease);
    }

    fn space(f: &Fixture, name: &str, limit: Option<u64>) -> Space {
        let path = f.base.join(format!("disk-{name}"));
        space::add(&f.store, &path, Some(name.into()), limit, None).unwrap()
    }

    fn unplug(space: &Space) {
        fs::rename(&space.path, space.path.with_extension("off")).unwrap();
    }

    fn plug(space: &Space) {
        fs::rename(space.path.with_extension("off"), &space.path).unwrap();
    }

    #[test]
    fn spaces_are_tried_in_order() {
        let f = fixture();
        let (a, b) = (space(&f, "a", Some(1_000_000)), space(&f, "b", None));
        let cwd = f.base.join("one");
        let lease = |name| f.store.lease(&cwd, Some(name), None, None).unwrap().1;
        let first = lease("first");
        assert_eq!(first.parent().unwrap(), a.leases());
        fs::write(first.join("f"), vec![1; 2_000_000]).unwrap();
        // It is over its limit, so new folders go on, and old ones stay until
        // they are unused for an hour.
        assert_eq!(lease("second").parent().unwrap(), b.leases());
        assert_eq!(lease("first"), first);
        unplug(&b);
        assert_eq!(lease("third").parent().unwrap(), f.store.leases());
        plug(&b);
        let to_front = space::Change {
            priority: Some(1),
            ..Default::default()
        };
        space::set(&f.store, "b", to_front).unwrap();
        assert_eq!(lease("fourth").parent().unwrap(), b.leases());
        // It leaves the internal disk.
        assert_eq!(lease("third").parent().unwrap(), b.leases());
        // Inside a space is inside a lease.
        let (again, path) = f.store.lease(&first, None, None, None).unwrap();
        assert_eq!((&*again.name, path), ("first", first.clone()));
        // Nothing here is due or unknown, and the folder over the limit was
        // used just now.
        let outcomes = f.reap();
        assert!(
            matches!(&outcomes[..], [Outcome::LowSpace(m)]
                if m.starts_with("leases on storage space a use")),
            "{outcomes:?}"
        );
        assert!(first.exists());
    }

    #[test]
    fn a_disconnected_space_keeps_its_records() {
        let f = fixture();
        let a = space(&f, "a", None);
        let (lease, path) = f.lease("one");
        fs::write(path.join("f"), "x").unwrap();
        f.age(&lease, 100);
        unplug(&a);
        assert!(matches!(&f.reap()[..], [Outcome::Unavailable(_)]));
        assert_eq!(
            f.store
                .reap_one(&f.store.load(&lease.id).unwrap(), false, None)
                .ok(),
            None
        );
        // A folder that takes the disk's place does not count.
        fs::create_dir_all(a.leases().join(&lease.id)).unwrap();
        fs::create_dir_all(a.trash()).unwrap();
        assert!(f.store.scan(&lease, 1).is_err());
        fs::remove_dir(a.leases().join(&lease.id)).unwrap();
        assert!(matches!(&f.reap()[..], [Outcome::Unavailable(_)]));
        assert!(f.store.scan(&lease, 1).is_err() && f.store.folder(&lease).is_err());
        fs::remove_dir_all(&a.path).unwrap();
        assert_eq!(f.store.list().unwrap().0.len(), 1);
        plug(&a);
        assert!(path.join("f").exists());
        assert!(matches!(&f.reap()[..], [Outcome::Deleted(d)] if d.path == path));
        assert!(!path.exists() && f.store.list().unwrap().0.is_empty());
    }

    #[test]
    fn a_lease_moves_when_its_space_is_gone() {
        let f = fixture();
        let a = space(&f, "a", None);
        let cwd = f.base.join("one");
        let lease = || {
            f.store
                .lease_as(&cwd, None, None, None, None, None)
                .unwrap()
        };
        let old = lease();
        fs::write(old.path.join("f"), "x").unwrap();
        unplug(&a);
        let new = lease();
        assert!(new.moved.unwrap().contains("not connected"));
        assert_eq!(new.path.parent().unwrap(), f.store.leases());
        assert!(lease().moved.is_none());
        plug(&a);
        // It goes back with its files, and the internal copy goes after an hour.
        let back = lease();
        assert_eq!(back.path, old.path);
        assert!(back.taken_back && old.path.join("f").exists());
        assert!(back.moved.unwrap().contains("moved from the internal disk"));
        assert!(f.reap().is_empty(), "{:?}", f.reap());
        skip(&f, QUIET + 100);
        assert!(matches!(
            &f.reap()[..],
            [Outcome::Deleted(d)] if d.path == new.path && d.reason == Reason::Left
        ));
        assert!(old.path.exists() && !new.path.exists());
        assert_eq!(f.store.list().unwrap().0.len(), 1);
        assert_eq!(fs::read_dir(f.store.left()).unwrap().count(), 0);
    }

    #[test]
    fn a_folder_taken_back_has_no_size_from_the_one_it_left() {
        let f = fixture();
        let a = space(&f, "a", None);
        let cwd = f.base.join("one");
        let lease = || {
            f.store
                .lease_as(&cwd, None, None, None, None, None)
                .unwrap()
        };
        let old = lease();
        fs::write(old.path.join("f"), "x").unwrap();
        unplug(&a);
        let new = lease();
        assert_eq!(new.size, None);
        // Cleanup measured the internal folder, which has the same lease ID.
        usage::record(
            f.store.root(),
            usage::mark(f.store.root()),
            &[],
            &[(new.lease.id.clone(), 42)],
            f.store.now(),
        );
        assert_eq!(lease().size, Some(42));
        plug(&a);
        let back = lease();
        assert!(back.taken_back && back.path == old.path);
        assert_eq!(back.size, None);
    }

    #[test]
    fn a_local_lease_moves_to_a_new_space() {
        let f = fixture();
        let cwd = f.base.join("one");
        let lease = || {
            f.store
                .lease_as(&cwd, None, None, None, None, None)
                .unwrap()
        };
        let old = lease();
        assert_eq!(old.path.parent().unwrap(), f.store.leases());
        fs::write(old.path.join("f"), "x").unwrap();
        let a = space(&f, "a", None);
        let new = lease();
        assert_eq!(new.path.parent().unwrap(), a.leases());
        assert!(fs::read_dir(&new.path).unwrap().next().is_none());
        assert!(!new.taken_back);
        let moved = new.moved.unwrap();
        assert!(moved.contains("storage space a"), "{moved}");
        // The agent can still find the old files.
        assert!(moved.contains(&old.path.display().to_string()), "{moved}");
        // The internal folder has a record, so it is not unknown.
        assert!(f.reap().is_empty(), "{:?}", f.reap());
        skip(&f, QUIET + 100);
        assert!(matches!(
            &f.reap()[..],
            [Outcome::Deleted(d)] if d.path == old.path && d.reason == Reason::Left
        ));
        assert!(!old.path.exists() && new.path.exists());
        assert_eq!(fs::read_dir(f.store.left()).unwrap().count(), 0);
    }

    #[test]
    fn a_local_lease_in_use_stays() {
        let f = fixture();
        let cwd = f.base.join("one");
        let lease = || {
            f.store
                .lease_as(&cwd, None, None, None, None, None)
                .unwrap()
        };
        let old = lease();
        fs::write(old.path.join("f"), "x").unwrap();
        let mut child = Command::new("/bin/sleep")
            .arg("60")
            .stdin(File::open(old.path.join("f")).unwrap())
            .spawn()
            .unwrap();
        let a = space(&f, "a", None);
        let stayed = lease();
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(stayed.path, old.path);
        assert!(stayed.moved.is_none());
        assert!(
            stayed.skipped.iter().any(|why| why.contains("in use")),
            "{:?}",
            stayed.skipped
        );
        assert_eq!(lease().path.parent().unwrap(), a.leases());
    }

    #[test]
    fn a_local_checkout_does_not_move() {
        let f = fixture();
        let cwd = f.base.join("one");
        let lease = |name: &str| {
            f.store
                .lease_as(&cwd, Some(name), None, None, None, None)
                .unwrap()
        };
        let top = lease("top");
        fs::create_dir(top.path.join(".git")).unwrap();
        let inner = lease("inner");
        fs::create_dir(inner.path.join("wt")).unwrap();
        fs::write(inner.path.join("wt").join(".git"), "gitdir: x").unwrap();
        let plain = lease("plain");
        fs::write(plain.path.join("f"), "x").unwrap();
        let a = space(&f, "a", None);
        for old in [top, inner] {
            let stayed = lease(&old.lease.name);
            assert_eq!(stayed.path, old.path);
            assert!(stayed.moved.is_none());
            assert!(
                stayed
                    .skipped
                    .iter()
                    .any(|why| why.contains("git checkout")),
                "{:?}",
                stayed.skipped
            );
        }
        assert_eq!(lease("plain").path.parent().unwrap(), a.leases());
        assert!(!has_checkout(&f.base.join("missing")));
    }

    #[test]
    fn local_left_records_round_trip() {
        let f = fixture();
        let left = || fs::read_dir(f.store.left()).unwrap().count();
        let (lease, _) = f.lease("one");
        f.store.save(&f.store.leave(&lease)).unwrap();
        let record = f.store.left().join(format!("local-{}.json", lease.id));
        assert!(record.exists());
        // It is ignored while the lease uses that folder.
        assert!(f.store.list_left().unwrap().0.is_empty());
        assert!(is_missing(&f.store.load_left(None, &lease.id).unwrap_err()));
        // And ends with the lease.
        f.store.release(&lease.id).unwrap();
        assert_eq!(left(), 0);
        let (lease, _) = f.lease("one");
        space(&f, "a", None);
        let (moved, _) = f.lease("one");
        assert!(moved.space.is_some() && record.exists());
        let (found, bad) = f.store.list_left().unwrap();
        assert!(bad.is_empty(), "{bad:?}");
        assert!(matches!(&found[..], [l] if l.id == lease.id && l.space.is_none() && l.left));
        assert_eq!(f.store.reload(&found[0]).unwrap(), found[0]);
    }

    #[test]
    fn a_folder_that_was_left_can_be_used_again() {
        let f = fixture();
        let a = space(&f, "a", None);
        let cwd = f.base.join("one");
        let lease = || {
            f.store
                .lease_as(&cwd, None, None, None, None, None)
                .unwrap()
        };
        let old = lease();
        fs::write(old.path.join("f"), "x").unwrap();
        unplug(&a);
        let new = lease();
        f.store.release(&new.lease.id).unwrap();
        plug(&a);
        let again = lease();
        assert!(again.taken_back && again.path == old.path);
        assert!(old.path.join("f").exists());
        assert_eq!(fs::read_dir(f.store.left()).unwrap().count(), 0);
        // A record that a crash left behind does not shorten the new lease.
        f.store.save(&f.store.leave(&old.lease)).unwrap();
        skip(&f, QUIET + 100);
        assert!(f.reap().is_empty(), "{:?}", f.reap());
        assert!(old.path.join("f").exists());
    }

    #[test]
    fn a_full_disk_moves_a_lease_only_to_one_with_room() {
        let f = fixture();
        let a = space(&f, "a", None);
        let (_, path) = f.lease("one");
        assert_eq!(path.parent().unwrap(), a.leases());
        f.store.reserve.store(u64::MAX, Ordering::Relaxed);
        assert_eq!(f.lease("one").1, path);
        assert_eq!(f.lease("two").1.parent().unwrap(), f.store.leases());
    }

    fn set_local(f: &Fixture, change: space::Change) {
        space::set(&f.store, LOCAL, change).unwrap();
    }

    fn set_floor(f: &Fixture, floor: Option<u64>) {
        let change = space::Change {
            min_free: Some(space::Limit(floor)),
            ..Default::default()
        };
        set_local(f, change);
    }

    const HUGE: u64 = 1_000_000_000_000_000;

    #[test]
    fn below_the_floor_nothing_is_leased() {
        let f = fixture();
        let cwd = f.base.join("one");
        let lease = |name| f.store.lease(&cwd, Some(name), None, None);
        let (old, _) = lease("old").unwrap();
        set_floor(&f, Some(HUGE));
        let error = format!("{:#}", lease("new").unwrap_err());
        assert!(
            error.contains("nothing was leased") && error.contains("keeps"),
            "{error}"
        );
        let id = make_id(&cwd, "new");
        assert!(is_missing(&f.store.load(&id).unwrap_err()));
        assert!(!f.store.leases().join(&id).exists());
        // Renewals fail too.
        let error = format!("{:#}", lease("old").unwrap_err());
        assert!(error.contains("nothing was leased"), "{error}");
        assert_eq!(f.store.load(&old.id).unwrap(), old);
        set_floor(&f, None);
        assert_eq!(lease("new").unwrap().0.id, id);
        assert_eq!(lease("old").unwrap().0.id, old.id);
    }

    #[test]
    fn the_floor_names_the_skipped_spaces() {
        let f = fixture();
        unplug(&space(&f, "a", None));
        set_floor(&f, Some(HUGE));
        let cwd = f.base.join("one");
        let error = format!("{:#}", f.store.lease(&cwd, None, None, None).unwrap_err());
        assert!(
            error.contains("keeps") && error.contains("storage space a is not available"),
            "{error}"
        );
    }

    #[test]
    fn at_the_limit_only_renewals_work() {
        let f = fixture();
        unplug(&space(&f, "a", None));
        let change = space::Change {
            limit: Some(space::Limit(Some(1_000_000))),
            ..Default::default()
        };
        set_local(&f, change);
        let cwd = f.base.join("one");
        let lease = |name| f.store.lease(&cwd, Some(name), None, None);
        let (_, path) = lease("one").unwrap();
        assert_eq!(path.parent().unwrap(), f.store.leases());
        fs::write(path.join("f"), vec![1; 2_000_000]).unwrap();
        let error = format!("{:#}", lease("two").unwrap_err());
        assert!(error.contains("their limit"), "{error}");
        assert!(!f.store.leases().join(make_id(&cwd, "two")).exists());
        assert_eq!(lease("one").unwrap().1, path);
        // A fresh total is trusted.
        let now = f.store.now();
        usage::record(
            f.store.root(),
            usage::mark(f.store.root()),
            &[(usage::LOCAL_KEY.into(), 0)],
            &[],
            now,
        );
        assert_eq!(lease("two").unwrap().1.parent().unwrap(), f.store.leases());
    }

    #[test]
    fn a_lease_off_a_stalled_space_takes_back_its_local_folder_at_the_limit() {
        let f = fixture();
        let a = space(&f, "a", None);
        unplug(&a);
        let change = space::Change {
            limit: Some(space::Limit(Some(1_000_000))),
            ..Default::default()
        };
        set_local(&f, change);
        let cwd = f.base.join("one");
        let lease = |name| f.store.lease_as(&cwd, Some(name), None, None, None, None);
        let old = lease("one").unwrap();
        assert_eq!(old.path.parent().unwrap(), f.store.leases());
        fs::write(old.path.join("f"), vec![1; 2_000_000]).unwrap();
        plug(&a);
        assert_eq!(lease("one").unwrap().path.parent().unwrap(), a.leases());
        unplug(&a);
        let back = lease("one").unwrap();
        assert!(back.taken_back && back.path == old.path);
        assert!(old.path.join("f").exists());
        // A lease that would add a folder still fails.
        let error = format!("{:#}", lease("two").err().unwrap());
        assert!(error.contains("their limit"), "{error}");
    }

    #[test]
    fn a_lease_stays_on_its_space_when_local_is_below_the_floor() {
        let f = fixture();
        let a = space(&f, "a", None);
        let (_, path) = f.lease("one");
        assert_eq!(path.parent().unwrap(), a.leases());
        f.store.reserve.store(u64::MAX, Ordering::Relaxed);
        set_floor(&f, Some(HUGE));
        assert_eq!(f.lease("one").1, path);
        let cwd = f.base.join("two");
        let error = format!("{:#}", f.store.lease(&cwd, None, None, None).unwrap_err());
        assert!(
            error.contains("keeps") && error.contains("storage space a is below its floor"),
            "{error}"
        );
    }

    #[test]
    fn releasing_on_a_disconnected_space_waits() {
        let f = fixture();
        let a = space(&f, "a", None);
        let (lease, path) = f.lease("one");
        unplug(&a);
        assert!(matches!(
            f.store.release(&lease.id).unwrap(),
            Released::Later(_)
        ));
        assert!(f.store.list().unwrap().0.is_empty());
        assert!(space::remove(&f.store, "a", false).is_err());
        plug(&a);
        skip(&f, QUIET + 100);
        assert!(matches!(&f.reap()[..], [Outcome::Deleted(_)]));
        assert!(!path.exists());
        space::remove(&f.store, "a", false).unwrap();
        // Forgetting leaves the folders alone.
        let a = space(&f, "a", None);
        let (lease, path) = f.lease("one");
        fs::write(path.join("f"), "x").unwrap();
        assert!(space::remove(&f.store, "a", false).is_err());
        assert_eq!(space::remove(&f.store, "a", true).unwrap(), 1);
        assert!(path.join("f").exists() && f.store.load(&lease.id).is_err());
        assert!(a.check().is_err());
    }

    #[test]
    fn hidden_records_end_with_their_lease() {
        let f = fixture();
        let a = space(&f, "a", None);
        let (lease, _) = f.lease("one");
        let left = || fs::read_dir(f.store.left()).unwrap().count();
        f.store.save(&f.store.leave(&lease)).unwrap();
        assert_eq!(left(), 1);
        f.store.release(&lease.id).unwrap();
        assert_eq!(left(), 0);
        let (lease, _) = f.lease("one");
        f.store.save(&f.store.leave(&lease)).unwrap();
        assert_eq!(space::remove(&f.store, "a", true).unwrap(), 1);
        assert_eq!(left(), 0);
        assert!(f.reap().is_empty());
        drop(a);
    }

    #[test]
    fn a_failed_move_leaves_no_record() {
        let f = fixture();
        let a = space(&f, "a", None);
        let (lease, _) = f.lease("one");
        unplug(&a);
        let blocked = f.store.leases().join(&lease.id);
        fs::create_dir(&blocked).unwrap();
        fs::write(blocked.join("f"), "x").unwrap();
        let cwd = f.base.join("one");
        assert!(f.store.lease(&cwd, Some("default"), None, None).is_err());
        assert_eq!(fs::read_dir(f.store.left()).unwrap().count(), 0);
        assert_eq!(f.store.load(&lease.id).unwrap(), lease);
    }

    #[test]
    fn a_confirmation_does_not_cover_a_folder_that_went_away() {
        let f = fixture();
        let a = space(&f, "a", None);
        let (lease, _) = f.lease("one");
        let shown = f.store.show().unwrap().0[0].folder;
        unplug(&a);
        assert!(f.store.release_shown(&lease.id, shown).is_err());
        // Nor one that was away when it was shown, and may have moved since.
        let shown = f.store.show().unwrap().0[0].folder;
        assert_eq!(shown, None);
        assert!(f.store.release_shown(&lease.id, shown).is_err());
        assert!(f.store.load(&lease.id).is_ok());
    }

    #[test]
    fn a_space_is_removed_only_when_nothing_is_left_on_it() {
        let f = fixture();
        let a = space(&f, "a", None);
        fs::create_dir(a.trash().join("x")).unwrap();
        assert!(space::remove(&f.store, "a", false).is_err());
        f.store
            .reap(false, &mut GitHub::with(None), |_| {})
            .unwrap();
        unplug(&a);
        assert!(space::remove(&f.store, "a", false).is_err());
        space::remove(&f.store, "a", true).unwrap();
        plug(&a);
        // An empty one can be added again.
        space(&f, "a", None);
        let gone = a.trash().join("y");
        assert!(remove_on(Some(&a), &gone).is_err());
    }

    #[test]
    fn another_disk_in_its_place_loses_nothing() {
        let f = fixture();
        let a = space(&f, "a", None);
        let (lease, path) = f.lease("one");
        fs::write(path.join("f"), "x").unwrap();
        unplug(&a);
        for dir in [a.trash(), a.leases().join(&lease.id)] {
            fs::create_dir_all(dir.join("x")).unwrap();
        }
        let mut outcomes = Vec::new();
        let mut report = |o| outcomes.push(o);
        assert!(empty(Some(&a), &a.trash(), &mut report).is_err());
        assert!(remove_on(Some(&a), &a.trash().join("x")).is_err());
        assert!(f.store.discard(&lease, None).is_err());
        assert!(a.trash().join("x").exists() && path.join("x").exists());
        assert!(outcomes.is_empty() && f.store.load(&lease.id).is_ok());
        // Swapped while cleanup asks GitHub.
        fs::remove_dir_all(&a.path).unwrap();
        plug(&a);
        let (repo, lease, _) = merge_lease(&f);
        let (from, to) = (a.path.display(), a.path.with_extension("off"));
        let script = format!(
            "mv '{from}' '{}' && mkdir -p '{from}/trash/x'",
            to.display()
        );
        let list = merged(&binding(&lease).tip);
        let gh = merge::tests::fake_gh(&f.base, &list, "{}", &script);
        f.store
            .reap(false, &mut GitHub::with(Some(gh)), |_| {})
            .unwrap();
        assert!(a.trash().join("x").exists() && repo.exists());
    }

    #[test]
    fn a_left_folder_waits_an_hour_for_any_lifespan() {
        let f = fixture();
        let (lease, _) = f.lease("one");
        let short = Lease { idle: 900, ..lease };
        assert_eq!(f.store.leave(&short).idle, QUIET);
    }

    #[test]
    fn a_left_folder_is_deleted_as_left_behind() {
        let f = fixture();
        let (lease, _) = f.lease("one");
        let left = f.store.leave(&lease);
        let now = left.last_lease + QUIET + 1;
        assert_eq!(left.reason(left.last_lease, now), Reason::Left);
        assert_eq!(lease.reason(lease.last_lease, now), Reason::Idle);
    }

    #[test]
    fn another_disk_inside_is_not_touched() {
        let f = fixture();
        let path = f.store.trash().join("x");
        fs::create_dir_all(path.join("sub")).unwrap();
        fs::set_permissions(path.join("sub"), Permissions::from_mode(0o555)).unwrap();
        let device = fs::metadata(&path).unwrap().dev();
        assert!(stays_on(&path, device).is_ok());
        assert!(stays_on(&path, device + 1).is_err());
        unlock(&path, device + 1);
        let mode = || fs::metadata(path.join("sub")).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(), 0o555);
        unlock(&path, device);
        assert_eq!(mode(), 0o700);
    }

    #[test]
    fn a_disk_mounted_on_the_trash_is_refused() {
        let f = fixture();
        assert!(trash_device(&f.store.trash()).is_ok());
        assert!(trash_device(Path::new("/dev")).is_err());
    }

    #[test]
    fn trash_counts_toward_the_limit() {
        let f = fixture();
        let a = space(&f, "a", Some(1_000_000));
        fs::write(a.trash().join("f"), vec![1; 2_000_000]).unwrap();
        assert_eq!(f.lease("one").1.parent().unwrap(), f.store.leases());
    }

    #[test]
    fn only_the_checked_folder_is_discarded() {
        let f = fixture();
        let (lease, path) = f.lease("one");
        let checked = f.store.folder(&lease).unwrap();
        fs::rename(&path, f.base.join("moved")).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(f.store.discard(&lease, checked).is_err());
        assert!(path.exists() && f.store.load(&lease.id).is_ok());
    }

    #[test]
    fn local_folders_come_before_other_disks() {
        let f = fixture();
        let (local, local_path) = f.lease("one");
        space(&f, "a", None);
        let (_, lease, _) = merge_lease(&f);
        assert!(lease.space.is_some());
        f.age(&local, 100);
        let script = format!(
            "[ ! -e '{}' ] && touch '{}/first'",
            local_path.display(),
            f.base.display()
        );
        let gh = merge::tests::fake_gh(&f.base, "[]", "{}", &script);
        f.reap_with(&mut GitHub::with(Some(gh)));
        assert!(f.base.join("first").exists());
    }

    #[test]
    fn one_unreadable_folder_does_not_stop_the_rest_of_its_space() {
        let f = fixture();
        let a = space(&f, "a", None);
        let (bad, bad_path) = f.lease("one");
        let (good, good_path) = f.lease("two");
        fs::create_dir(bad_path.join("x")).unwrap();
        fs::set_permissions(bad_path.join("x"), Permissions::from_mode(0o000)).unwrap();
        fs::create_dir(a.trash().join("y")).unwrap();
        f.age(&bad, 100);
        f.age(&good, 100);
        let outcomes = f.reap();
        fs::set_permissions(bad_path.join("x"), Permissions::from_mode(0o700)).unwrap();
        assert!(outcomes.iter().any(|o| matches!(o, Outcome::Kept { .. })));
        assert!(bad_path.exists() && !good_path.exists() && !a.trash().join("y").exists());
    }

    #[test]
    fn a_space_that_cannot_be_written_is_skipped() {
        let f = fixture();
        let a = space(&f, "a", None);
        fs::set_permissions(a.leases(), Permissions::from_mode(0o500)).unwrap();
        let (_, path) = f.lease("one");
        fs::set_permissions(a.leases(), Permissions::from_mode(0o700)).unwrap();
        assert_eq!(path.parent().unwrap(), f.store.leases());
        assert_eq!(f.lease("two").1.parent().unwrap(), a.leases());
        assert_eq!(fs::read_dir(a.leases()).unwrap().count(), 1);
    }

    #[test]
    fn unknown_folders_on_a_space_are_kept() {
        let f = fixture();
        let a = space(&f, "a", None);
        let (lease, _) = f.lease("one");
        fs::create_dir(a.leases().join("mine")).unwrap();
        // The same ID elsewhere does not describe this folder.
        fs::create_dir(f.store.leases().join(&lease.id)).unwrap();
        fs::write(f.store.leases().join(&lease.id).join("f"), "x").unwrap();
        let outcomes = f.reap();
        assert!(
            matches!(&outcomes[..], [Outcome::Kept { .. }, Outcome::Kept { .. }]),
            "{outcomes:?}"
        );
        assert!(a.leases().join("mine").exists());
    }

    #[test]
    fn discard_checks_the_disk_before_moving() {
        let f = fixture();
        let a = space(&f, "a", None);
        let (lease, path) = f.lease("one");
        unplug(&a);
        fs::create_dir_all(a.trash()).unwrap();
        fs::create_dir_all(path.join("x")).unwrap();
        let other = folder_of(&fs::symlink_metadata(&path).unwrap());
        assert!(f.store.discard(&lease, other).is_err());
        assert!(path.join("x").exists() && f.store.load(&lease.id).is_ok());
    }

    #[test]
    fn discarding_on_a_lost_disk_keeps_the_record() {
        let f = fixture();
        let a = space(&f, "a", None);
        let (lease, _) = f.lease("one");
        unplug(&a);
        assert!(f.store.discard(&lease, None).is_err());
        assert!(f.store.load(&lease.id).is_ok());
    }

    #[test]
    fn keeps_folders_in_use_on_a_space() {
        let f = fixture();
        space(&f, "a", None);
        let (lease, path) = f.lease("one");
        fs::write(path.join("f"), "x").unwrap();
        f.age(&lease, 49);
        let mut child = Command::new("/bin/sleep")
            .arg("60")
            .stdin(File::open(path.join("f")).unwrap())
            .spawn()
            .unwrap();
        let checked = f.store.load(&lease.id).unwrap();
        let outcomes = f.reap();
        let one = f.store.reap_one(&checked, false, None);
        let released = f.store.release(&lease.id);
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(
            matches!(&outcomes[..], [Outcome::Busy { .. }]),
            "{outcomes:?}"
        );
        assert!(matches!(one, Ok(Some(Outcome::Busy { .. }))), "{one:?}");
        assert!(released.unwrap_err().to_string().contains("in use"));
        assert!(path.join("f").exists());
    }

    #[test]
    fn a_dry_run_keeps_trash_on_a_space() {
        let f = fixture();
        let a = space(&f, "a", None);
        fs::create_dir(a.trash().join("x")).unwrap();
        f.store.reap(true, &mut GitHub::with(None), |_| {}).unwrap();
        assert!(a.trash().join("x").exists());
    }

    #[test]
    fn an_unreadable_record_protects_a_left_folder() {
        let f = fixture();
        space(&f, "a", None);
        let (lease, path) = f.lease("one");
        fs::write(path.join("f"), "x").unwrap();
        f.store.save(&f.store.leave(&lease)).unwrap();
        fs::write(f.store.record(&lease), "{").unwrap();
        skip(&f, QUIET * 100);
        let outcomes = f.reap();
        assert!(
            outcomes.iter().all(|o| matches!(o, Outcome::Kept { .. })),
            "{outcomes:?}"
        );
        assert!(path.join("f").exists());
    }

    #[test]
    fn trash_is_on_the_same_disk() {
        let f = fixture();
        let a = space(&f, "a", None);
        let (lease, _) = f.lease("one");
        let found = f.store.folder(&lease).unwrap();
        let trashed = f.store.discard(&lease, found).unwrap().unwrap();
        assert_eq!(trashed.parent().unwrap(), a.trash());
    }

    #[test]
    fn the_old_folder_is_recorded_before_the_new_one() {
        let f = fixture();
        let a = space(&f, "a", None);
        let (lease, _) = f.lease("one");
        unplug(&a);
        fs::set_permissions(f.store.left(), Permissions::from_mode(0o500)).unwrap();
        let cwd = f.base.join("one");
        let moved = f.store.lease(&cwd, Some("default"), None, None);
        fs::set_permissions(f.store.left(), Permissions::from_mode(0o700)).unwrap();
        assert!(moved.is_err());
        assert_eq!(f.store.load(&lease.id).unwrap().space, Some(a.id.clone()));
    }

    #[test]
    fn a_release_while_away_records_first() {
        let f = fixture();
        let a = space(&f, "a", None);
        let (lease, _) = f.lease("one");
        unplug(&a);
        fs::set_permissions(f.store.left(), Permissions::from_mode(0o500)).unwrap();
        let released = f.store.release(&lease.id);
        fs::set_permissions(f.store.left(), Permissions::from_mode(0o700)).unwrap();
        assert!(released.is_err());
        assert_eq!(f.store.load(&lease.id).unwrap(), lease);
    }

    #[test]
    fn a_release_while_away_waits_from_now() {
        let f = fixture();
        let a = space(&f, "a", None);
        let (lease, path) = f.lease("one");
        f.age(&lease, 100);
        unplug(&a);
        f.store.release(&lease.id).unwrap();
        plug(&a);
        assert!(f.reap().is_empty());
        assert!(path.exists());
        skip(&f, QUIET + 100);
        assert!(matches!(&f.reap()[..], [Outcome::Deleted(_)]));
    }

    #[test]
    fn a_merge_lease_released_while_away_is_cleaned() {
        let f = fixture();
        let a = space(&f, "a", None);
        let (_, lease, path) = merge_lease(&f);
        unplug(&a);
        f.store.release(&lease.id).unwrap();
        plug(&a);
        skip(&f, QUIET + 100);
        assert!(matches!(&f.reap()[..], [Outcome::Deleted(_)]));
        assert!(!path.exists());
    }

    #[test]
    fn a_folder_in_place_of_the_disk_is_never_confirmed() {
        let f = fixture();
        let a = space(&f, "a", None);
        let (lease, path) = f.lease("one");
        unplug(&a);
        fs::create_dir_all(&path).unwrap();
        assert_eq!(f.store.show().unwrap().0[0].folder, None);
        let other = folder_of(&fs::symlink_metadata(&path).unwrap());
        assert!(f.store.release_shown(&lease.id, other).is_err());
        assert!(f.store.load(&lease.id).is_ok());
    }

    #[test]
    fn removal_checks_the_disk_again() {
        let f = fixture();
        let a = space(&f, "a", None);
        // Removing the marker makes the disk look gone afterwards.
        let marker = a.path.join(".sublet-space");
        assert!(remove_on(Some(&a), &marker).is_err());
        assert!(!marker.exists());
    }

    #[test]
    fn a_disk_lost_in_cleanup_is_reported_once() {
        let f = fixture();
        let a = space(&f, "a", None);
        // Sorted before the merge lease, so it is already found due.
        let (first, first_path) = f.lease("one");
        merge_lease(&f);
        let (last, last_path) = f.lease("two");
        fs::write(first_path.join("f"), "x").unwrap();
        f.age(&first, 100);
        f.age(&last, 100);
        fs::create_dir(a.trash().join("x")).unwrap();
        let off = a.path.with_extension("off");
        let script = format!("mv '{}' '{}'", a.path.display(), off.display());
        let gh = merge::tests::fake_gh(&f.base, "[]", "{}", &script);
        let outcomes = f.reap_with(&mut GitHub::with(Some(gh)));
        let kept = outcomes
            .iter()
            .filter(|o| matches!(o, Outcome::Kept { .. }))
            .count();
        assert_eq!(kept, 1, "{outcomes:?}");
        assert!(off.join("trash/x").exists());
        plug(&a);
        assert!(first_path.join("f").exists() && last_path.exists());
        assert_eq!(f.store.list().unwrap().0.len(), 3);
    }

    #[test]
    fn a_disk_lost_after_the_check_does_not_stop_another() {
        let f = fixture();
        let a = space(&f, "a", None);
        let (first, _) = f.lease("one");
        let more = f
            .store
            .lease(&f.base.join("one"), Some("more"), Some(172_800), None)
            .unwrap()
            .0;
        space(&f, "b", None);
        let to_front = space::Change {
            priority: Some(1),
            ..Default::default()
        };
        space::set(&f.store, "b", to_front).unwrap();
        merge_lease(&f);
        let (last, last_path) = f.lease("two");
        for lease in [&first, &more, &last] {
            f.age(lease, 100);
        }
        let off = a.path.with_extension("off");
        let script = format!("mv '{}' '{}'", a.path.display(), off.display());
        let gh = merge::tests::fake_gh(&f.base, "[]", "{}", &script);
        let outcomes = f.reap_with(&mut GitHub::with(Some(gh)));
        plug(&a);
        let kept = outcomes
        .iter()
        .filter(|o| matches!(o, Outcome::Kept { what, .. } if *what == first.id || *what == more.id))
        .count();
        assert_eq!(kept, 1, "{outcomes:?}");
        assert!(!last_path.exists());
    }

    #[test]
    fn one_unreadable_trash_does_not_stop_another_space() {
        let f = fixture();
        let (a, b) = (space(&f, "a", None), space(&f, "b", None));
        fs::create_dir(b.trash().join("x")).unwrap();
        fs::set_permissions(a.trash(), Permissions::from_mode(0o000)).unwrap();
        let mut outcomes = Vec::new();
        let result = f
            .store
            .reap(false, &mut GitHub::with(None), |o| outcomes.push(o));
        fs::set_permissions(a.trash(), Permissions::from_mode(0o700)).unwrap();
        result.unwrap();
        assert!(outcomes.iter().any(|o| matches!(o, Outcome::Kept { .. })));
        assert!(!b.trash().join("x").exists());
    }

    #[test]
    fn unreadable_records_keep_the_space() {
        for in_left in [false, true] {
            let f = fixture();
            let a = space(&f, "a", None);
            let (lease, _) = f.lease("one");
            f.store.release(&lease.id).unwrap();
            let file = match in_left {
                true => f.store.left().join(format!("{}-{}.json", a.id, lease.id)),
                false => f.store.record(&lease),
            };
            fs::write(&file, "{").unwrap();
            assert!(space::remove(&f.store, "a", true).is_err());
            assert!(file.exists());
            assert_eq!(f.store.spaces().unwrap().len(), 1);
            a.check().unwrap();
        }
    }

    #[test]
    fn removing_needs_the_disk_itself() {
        let f = fixture();
        let a = space(&f, "a", None);
        unplug(&a);
        for dir in ["leases", "trash"] {
            fs::create_dir_all(a.path.join(dir)).unwrap();
        }
        assert!(space::remove(&f.store, "a", false).is_err());
        // Forgetting does not change the disk that took its place.
        let other = a.path.join(".sublet-space");
        fs::write(&other, "0123456789abcdef\n").unwrap();
        space::remove(&f.store, "a", true).unwrap();
        assert!(other.exists());
    }

    #[test]
    fn cases_of_one_path_are_one_space() {
        let f = fixture();
        fs::create_dir(f.base.join("Disk")).unwrap();
        if !f.base.join("disk").exists() {
            return; // This disk tells cases apart.
        }
        let add = |name: &str| {
            space::add(
                &f.store,
                &f.base.join("disk"),
                Some(name.into()),
                None,
                None,
            )
        };
        let a = add("a").unwrap();
        assert_eq!(a.path, f.base.join("Disk"));
        assert!(add("b").is_err());
        a.check().unwrap();
    }

    #[test]
    fn add_refuses_whole_disks_and_odd_paths() {
        let f = fixture();
        let message = |path: &Path| {
            let added = space::add(&f.store, path, Some("x".into()), None, None);
            format!("{:#}", added.unwrap_err())
        };
        // Both are refused before anything is written, and have other files.
        assert!(message(Path::new("/System/Volumes/Preboot")).contains("whole disk"));
        assert!(message(Path::new("/dev/sublet-test")).contains("formatted as APFS"));
        assert!(message(&f.base.join("a\\b")).contains("not supported"));
        assert!(message(&f.base.join("a\nb")).contains("not supported"));
        assert!(message(&f.base).contains("overlaps"));
        symlink(f.base.join("two"), f.base.join("link")).unwrap();
        assert!(message(&f.base.join("link")).contains("is a link"));
    }

    #[test]
    fn prepare_refuses_anything_of_value() {
        let f = fixture();
        let put = |n: &str| {
            let dir = f.base.join(n);
            fs::create_dir(&dir).unwrap();
            dir
        };
        let target = put("target");
        fs::write(target.join("empty"), "").unwrap();
        fs::write(target.join("tag"), MARKER_TEXT).unwrap();
        fs::write(target.join("id"), "0123456789abcdef\n").unwrap();
        fs::create_dir(target.join("dir")).unwrap();
        for (n, (link, to)) in [
            (".metadata_never_index", "empty"),
            ("CACHEDIR.TAG", "tag"),
            (".sublet-space", "id"),
            ("leases", "dir"),
            ("trash", "dir"),
            (".DS_Store", "empty"),
        ]
        .into_iter()
        .enumerate()
        {
            let dir = put(&format!("l{n}"));
            symlink(target.join(to), dir.join(link)).unwrap();
            let added = space::add(&f.store, &dir, Some(format!("l{n}")), None, None);
            assert!(added.is_err(), "{link}");
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "{link}");
            assert!(dir.join(link).is_symlink());
        }
        let dir = put("i");
        fs::write(dir.join(".sublet-space"), "0123456789abcdefg").unwrap();
        assert!(space::add(&f.store, &dir, Some("i".into()), None, None).is_err());
        for (n, inner) in [
            "leases/mine",
            "trash/mine",
            "trash/.DS_Store",
            "leases/.new-sublet-probe-1/x",
        ]
        .into_iter()
        .enumerate()
        {
            let dir = put(&format!("f{n}"));
            fs::create_dir_all(dir.join(inner)).unwrap();
            assert!(
                space::add(&f.store, &dir, Some(format!("f{n}")), None, None).is_err(),
                "{inner}"
            );
            assert!(dir.join(inner).exists());
        }
        // Finder's file and an interrupted write check are fine.
        let dir = put("ok");
        fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
        fs::write(dir.join(".DS_Store"), "x").unwrap();
        fs::create_dir_all(dir.join("leases/.new-sublet-probe-1")).unwrap();
        let a = space::add(&f.store, &dir, Some("ok".into()), None, None).unwrap();
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        fs::write(a.trash().join(".DS_Store"), "x").unwrap();
        space::remove(&f.store, "ok", false).unwrap();
    }

    #[test]
    fn a_space_has_no_links_and_exactly_its_id() {
        let f = fixture();
        let a = space(&f, "a", None);
        let marker = a.path.join(".sublet-space");
        fs::write(&marker, format!("{}\nmore", a.id)).unwrap();
        assert!(a.check().is_err());
        let real = f.base.join("id");
        fs::write(&real, format!("{}\n", a.id)).unwrap();
        fs::remove_file(&marker).unwrap();
        symlink(&real, &marker).unwrap();
        assert!(a.check().is_err());
        fs::remove_file(&marker).unwrap();
        fs::copy(&real, &marker).unwrap();
        a.check().unwrap();
        for dir in [a.leases(), a.trash()] {
            let moved = f.base.join("moved");
            fs::rename(&dir, &moved).unwrap();
            assert!(a.check().is_err());
            symlink(&moved, &dir).unwrap();
            assert!(a.check().is_err());
            fs::remove_file(&dir).unwrap();
            fs::rename(&moved, &dir).unwrap();
        }
        a.check().unwrap();
    }

    #[test]
    fn the_write_check_tries_both_folders_and_cleans_up() {
        let f = fixture();
        let a = space(&f, "a", None);
        a.check_writable().unwrap();
        assert_eq!(fs::read_dir(a.leases()).unwrap().count(), 0);
        for dir in [a.leases(), a.trash()] {
            fs::set_permissions(&dir, Permissions::from_mode(0o500)).unwrap();
            let result = a.check_writable();
            fs::set_permissions(&dir, Permissions::from_mode(0o700)).unwrap();
            assert!(result.is_err());
        }
    }

    #[test]
    fn the_write_probe_sees_what_access_does_not() {
        let f = fixture();
        let a = space(&f, "a", None);
        let acl = |rule: &[&str]| {
            let done = Command::new("/bin/chmod")
                .args(rule)
                .arg(a.leases())
                .status();
            assert!(done.unwrap().success());
        };
        acl(&["+a", "everyone deny delete_child"]);
        acl(&["+a", "everyone deny delete,directory_inherit,only_inherit"]);
        let allowed = rustix::fs::access(a.leases(), rustix::fs::Access::WRITE_OK);
        let result = a.check_writable();
        acl(&["-R", "-N"]);
        allowed.unwrap();
        assert!(result.is_err());
    }

    #[test]
    fn left_folders_count_toward_the_limit() {
        let f = fixture();
        let a = space(&f, "a", Some(1_000_000));
        let (lease, path) = f.lease("one");
        fs::write(path.join("f"), vec![1; 2_000_000]).unwrap();
        unplug(&a);
        f.store.release(&lease.id).unwrap();
        plug(&a);
        assert_eq!(f.lease("two").1.parent().unwrap(), f.store.leases());
    }

    #[test]
    fn a_stall_is_tried_once_more() {
        let mut calls = 0;
        let result = retry_stall(
            || {
                calls += 1;
                match calls {
                    1 => Err(anyhow!(run::STALLED)),
                    _ => Ok(()),
                }
            },
            Duration::ZERO,
        );
        assert!(result.is_ok());
        assert_eq!(calls, 2);
        let mut calls = 0;
        let result = retry_stall(
            || {
                calls += 1;
                Err(anyhow!("it is not connected"))
            },
            Duration::ZERO,
        );
        assert!(result.is_err());
        assert_eq!(calls, 1);
    }

    /// A walk that runs out of time on a space is too slow, not a disk that
    /// stopped answering, because the watchdog waits a little longer.
    #[test]
    fn a_slow_measure_on_a_space_is_too_slow() {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["a", "b", "a/c"] {
            fs::create_dir(dir.path().join(sub)).unwrap();
        }
        let error = measure(dir.path(), false, scan::now(), Instant::now(), true).unwrap_err();
        assert!(scan::is_too_slow(&error), "{error:#}");
        assert!(!is_stalled(&error), "{error:#}");
        let f = fixture();
        let a = space(&f, "a", None);
        let (_, path) = f.lease("one");
        assert_eq!(path.parent().unwrap(), a.leases());
        fs::write(path.join("f"), "x").unwrap();
        let store = f.limited(Limits::fixed(
            Duration::ZERO,
            Duration::ZERO,
            Duration::ZERO,
        ));
        let error = store.used(Some(&a), store.now()).unwrap_err();
        assert!(
            scan::is_too_slow(&error) && !is_stalled(&error),
            "{error:#}"
        );
    }

    #[test]
    fn a_measuring_error_is_not_full() {
        let f = fixture();
        let a = space(&f, "a", Some(1_000_000));
        let (_, path) = f.lease("one");
        assert_eq!(path.parent().unwrap(), a.leases());
        fs::create_dir(path.join("x")).unwrap();
        fs::set_permissions(path.join("x"), Permissions::from_mode(0o000)).unwrap();
        let measured = f.store.used(Some(&a), f.store.now());
        let new = f.lease("two").1;
        fs::set_permissions(path.join("x"), Permissions::from_mode(0o700)).unwrap();
        assert!(measured.is_err());
        assert_eq!(new.parent().unwrap(), a.leases());
    }

    #[test]
    fn a_fresh_total_is_used_instead_of_measuring() {
        let f = fixture();
        let a = space(&f, "a", Some(1_000_000));
        let cwd = f.base.join("one");
        let lease = |name| {
            f.store
                .lease_as(&cwd, Some(name), None, None, None, None)
                .unwrap()
        };
        let root = f.store.root();
        let now = f.store.now();
        usage::record(
            root,
            usage::mark(root),
            &[(a.id.clone(), 2_000_000)],
            &[],
            now,
        );
        let full = lease("first");
        assert_eq!(full.path.parent().unwrap(), f.store.leases());
        assert!(
            full.skipped
                .iter()
                .any(|why| why.contains("over its limit"))
        );
        fs::write(a.trash().join("f"), vec![1; 2_000_000]).unwrap();
        usage::record(root, usage::mark(root), &[(a.id.clone(), 0)], &[], now);
        assert_eq!(lease("second").path.parent().unwrap(), a.leases());
        // An old total is measured again.
        usage::record(
            root,
            usage::mark(root),
            &[(a.id.clone(), 0)],
            &[],
            now - usage::FRESH,
        );
        assert_eq!(lease("third").path.parent().unwrap(), f.store.leases());
    }

    #[test]
    fn skipped_spaces_are_reported() {
        let f = fixture();
        let a = space(&f, "a", None);
        unplug(&a);
        let cwd = f.base.join("one");
        let leased = f
            .store
            .lease_as(&cwd, None, None, None, None, None)
            .unwrap();
        assert_eq!(leased.path.parent().unwrap(), f.store.leases());
        assert_eq!(
            leased.skipped,
            ["storage space a is not available: it is not connected"]
        );
        // A space that is used reports nothing.
        plug(&a);
        let other = f.base.join("two");
        let leased = f
            .store
            .lease_as(&other, None, None, None, None, None)
            .unwrap();
        assert!(leased.skipped.is_empty());
    }

    #[test]
    fn cleanup_refreshes_old_totals() {
        let f = fixture();
        let a = space(&f, "a", Some(1_000_000));
        space(&f, "b", None);
        let (_, path) = f.lease("one");
        fs::write(path.join("f"), vec![1; 2_000_000]).unwrap();
        let root = f.store.root();
        let now = f.store.now();
        usage::record(root, usage::mark(root), &[(a.id.clone(), 5)], &[], now);
        f.reap();
        // A recent total is kept.
        assert_eq!(usage::place(root, &a.id, now), Some(5));
        usage::record(
            root,
            usage::mark(root),
            &[(a.id.clone(), 5)],
            &[],
            now - usage::REFRESH,
        );
        f.reap();
        let total = usage::place(root, &a.id, f.store.now()).unwrap();
        assert!(total >= 2_000_000, "{total}");
        assert!(usage::place(root, usage::LOCAL_KEY, f.store.now()).is_some());
    }

    #[test]
    fn a_deletion_on_a_space_refreshes_its_total() {
        let f = fixture();
        let a = space(&f, "a", Some(1_000_000));
        let (lease, path) = f.lease("one");
        assert_eq!(path.parent().unwrap(), a.leases());
        fs::write(path.join("f"), vec![1; 2_000_000]).unwrap();
        f.age(&lease, 49);
        let root = f.store.root();
        usage::record(
            root,
            usage::mark(root),
            &[(a.id.clone(), 2_000_000)],
            &[],
            f.store.now(),
        );
        let outcomes = f.reap();
        assert!(
            matches!(&outcomes[..], [Outcome::Deleted(d)] if d.path == path),
            "{outcomes:?}"
        );
        let total = usage::place(root, &a.id, f.store.now()).unwrap();
        assert!(total < 1_000_000, "{total}");
        assert_eq!(f.lease("two").1.parent().unwrap(), a.leases());
    }

    #[test]
    fn a_release_takes_the_folder_out_of_the_total() {
        let f = fixture();
        let a = space(&f, "a", Some(1_000_000));
        let (lease, path) = f.lease("one");
        fs::write(path.join("f"), vec![1; 2_000_000]).unwrap();
        let root = f.store.root();
        let now = f.store.now();
        let used = f.store.used(Some(&a), now).unwrap();
        usage::record(
            root,
            usage::mark(root),
            &[(a.id.clone(), used)],
            &[(lease.id.clone(), used)],
            now,
        );
        assert_eq!(f.lease("two").1.parent().unwrap(), f.store.leases());
        f.store.release(&lease.id).unwrap();
        assert!(usage::place(root, &a.id, now).unwrap() < 1_000_000);
        assert_eq!(usage::lease(root, &lease.id, now), None);
        assert_eq!(f.lease("one").1.parent().unwrap(), a.leases());
    }

    #[test]
    fn a_space_at_its_limit_is_full() {
        let f = fixture();
        space(&f, "a", Some(0));
        assert_eq!(f.lease("one").1.parent().unwrap(), f.store.leases());
    }

    #[test]
    fn a_lease_moves_when_its_space_cannot_be_written() {
        let f = fixture();
        let a = space(&f, "a", None);
        f.lease("one");
        fs::set_permissions(a.leases(), Permissions::from_mode(0o500)).unwrap();
        let path = f.lease("one").1;
        fs::set_permissions(a.leases(), Permissions::from_mode(0o700)).unwrap();
        assert_eq!(path.parent().unwrap(), f.store.leases());
    }

    #[test]
    fn a_lost_disk_is_left_even_when_this_one_is_full() {
        let f = fixture();
        let a = space(&f, "a", None);
        f.lease("one");
        unplug(&a);
        f.store.reserve.store(u64::MAX, Ordering::Relaxed);
        assert_eq!(f.lease("one").1.parent().unwrap(), f.store.leases());
    }

    /// Leases `name` in project one, with a file of `bytes`.
    fn filled(f: &Fixture, name: &str, bytes: usize) -> (Lease, PathBuf) {
        let cwd = f.base.join("one");
        let (lease, path) = f.store.lease(&cwd, Some(name), None, None).unwrap();
        fs::write(path.join("f"), vec![0; bytes]).unwrap();
        (lease, path)
    }

    fn is_pressure(outcome: &Outcome) -> bool {
        matches!(outcome, Outcome::Deleted(d) | Outcome::WouldDelete(d) if matches!(d.reason, Reason::Pressure { .. }))
    }

    #[test]
    fn pressure_deletes_the_least_recently_used_first() {
        let over = Reason::Pressure {
            place: None,
            limit: true,
        };
        let f = fixture();
        let (a, a_path) = filled(&f, "a", 2_000_000);
        skip(&f, 100);
        let (_, b_path) = filled(&f, "b", 2_000_000);
        skip(&f, 100);
        let (_, c_path) = filled(&f, "c", 2_000_000);
        skip(&f, QUIET + 100);
        set_local(
            &f,
            space::Change {
                limit: Some(space::Limit(Some(4_500_000))),
                ..Default::default()
            },
        );
        // A saved total that a later run must not count again.
        let now = f.store.now();
        let used = f.store.used(None, now).unwrap();
        usage::record(
            f.store.root(),
            usage::mark(f.store.root()),
            &[(usage::LOCAL_KEY.into(), used)],
            &[],
            now,
        );
        let outcomes = f.reap();
        assert!(
            matches!(&outcomes[..], [Outcome::Deleted(d)] if d.reason == over && d.lease.id == a.id),
            "{outcomes:?}"
        );
        assert_eq!(over.label(), "to bring the internal disk under its limit");
        assert!(!a_path.exists() && b_path.exists() && c_path.exists());
        assert!(f.reap().is_empty());
        assert!(b_path.exists() && c_path.exists());
    }

    /// One lease unused for over an hour, one used just now, and one held by
    /// a process, below a floor that cannot be reached.
    fn under_pressure(f: &Fixture) -> (Lease, [PathBuf; 3], std::process::Child) {
        let (old, old_path) = filled(f, "old", 1000);
        let (_, recent_path) = filled(f, "recent", 1000);
        let (_, busy_path) = filled(f, "busy", 1000);
        skip(f, QUIET + 100);
        filled(f, "recent", 1000);
        let free = space::free(f.store.root()).unwrap();
        set_floor(f, Some(free + 1_000_000_000_000));
        let child = Command::new("/bin/sleep")
            .arg("60")
            .stdin(File::open(busy_path.join("f")).unwrap())
            .spawn()
            .unwrap();
        (old, [old_path, recent_path, busy_path], child)
    }

    #[test]
    fn pressure_keeps_recent_and_busy_folders() {
        let f = fixture();
        let (old, [old_path, recent_path, busy_path], mut child) = under_pressure(&f);
        let outcomes = f.reap();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(
            matches!(&outcomes[..], [Outcome::Deleted(d), Outcome::LowSpace(m)]
                if d.reason.label() == "to free space on the internal disk"
                    && d.lease.id == old.id && m.contains("below the")),
            "{outcomes:?}"
        );
        assert!(!old_path.exists() && recent_path.exists() && busy_path.exists());
    }

    #[test]
    fn pressure_dry_run_changes_nothing() {
        let f = fixture();
        let (old, paths, mut child) = under_pressure(&f);
        let mut outcomes = Vec::new();
        let result = f
            .store
            .reap(true, &mut GitHub::with(None), |o| outcomes.push(o));
        child.kill().unwrap();
        child.wait().unwrap();
        result.unwrap();
        let found: Vec<_> = outcomes.iter().filter(|o| is_pressure(o)).collect();
        assert!(
            matches!(&found[..], [Outcome::WouldDelete(d)] if d.lease.id == old.id),
            "{outcomes:?}"
        );
        assert!(outcomes.iter().any(|o| matches!(o, Outcome::LowSpace(_))));
        assert!(paths.iter().all(|path| path.exists()));
        assert!(f.store.load(&old.id).is_ok());
    }

    #[test]
    fn pressure_counts_what_snapshots_still_hold() {
        let f = fixture();
        let (_, a) = filled(&f, "a", 2_000_000);
        skip(&f, 100);
        let (_, b) = filled(&f, "b", 2_000_000);
        skip(&f, 100);
        let (c_lease, c) = filled(&f, "c", 2_000_000);
        skip(&f, QUIET + 100);
        // Snapshots keep the free space where it is.
        let free = 10_000_000_000;
        f.store.free.store(free, Ordering::Relaxed);
        set_floor(&f, Some(free + 3_000_000));
        let outcomes = f.reap();
        assert!(outcomes.iter().all(is_pressure), "{outcomes:?}");
        assert!(!a.exists() && !b.exists() && c.exists());
        // The next runs know that the gap is covered.
        assert!(f.reap().is_empty());
        assert!(c.exists());
        let cwd = f.base.join("one");
        let (renewed, _) = f.store.lease(&cwd, Some("c"), None, None).unwrap();
        assert_eq!(renewed.id, c_lease.id);
        f.store.lease(&cwd, Some("d"), None, None).unwrap();
        // Once free space shows the deleted bytes, nothing more is counted.
        f.store.free.store(free + 4_100_000, Ordering::Relaxed);
        assert!(f.reap().is_empty());
        assert_eq!(usage::freed(f.store.root(), usage::LOCAL_KEY), None);
    }

    /// A lease folder whose file is also linked from outside it, as from a
    /// package store, so deleting it gives back almost nothing.
    fn linked(f: &Fixture, name: &str) -> (Lease, PathBuf) {
        let (lease, path) = filled(f, name, 0);
        let store = f.base.join(format!("store-{name}"));
        fs::write(&store, vec![0; 2_000_000]).unwrap();
        fs::hard_link(&store, path.join("g")).unwrap();
        (lease, path)
    }

    /// A folder whose files are also linked from elsewhere, such as a package
    /// store, gives back nothing when it goes, so the floor alone does not
    /// delete it.
    #[test]
    fn pressure_counts_only_bytes_given_back() {
        let f = fixture();
        let (_, a) = linked(&f, "a");
        skip(&f, 100);
        let (b_lease, b) = filled(&f, "b", 2_000_000);
        skip(&f, 100);
        let (_, c) = filled(&f, "c", 2_000_000);
        skip(&f, QUIET + 100);
        let free = 10_000_000_000;
        f.store.free.store(free, Ordering::Relaxed);
        set_floor(&f, Some(free + 1_000_000));
        let outcomes = f.reap();
        assert!(
            matches!(&outcomes[..], [Outcome::Deleted(y)]
                if is_pressure(&outcomes[0]) && y.lease.id == b_lease.id
                    && y.freed >= 2_000_000),
            "{outcomes:?}"
        );
        assert!(a.exists() && !b.exists() && c.exists());
        let saved = usage::freed(f.store.root(), usage::LOCAL_KEY).unwrap();
        assert!(saved.pending(free, f.store.now()) < 2_100_000, "{saved:?}");
    }

    /// Below the floor with only linked folders quiet, none is deleted for
    /// nothing, and the message says why.
    #[test]
    fn pressure_keeps_folders_that_give_little_back() {
        let f = fixture();
        let paths: Vec<_> = ["a", "b", "c"]
            .iter()
            .map(|name| {
                skip(&f, 100);
                linked(&f, name).1
            })
            .collect();
        skip(&f, QUIET + 100);
        let free = 10_000_000_000;
        f.store.free.store(free, Ordering::Relaxed);
        set_floor(&f, Some(free + 1_000_000));
        let outcomes = f.reap();
        assert!(
            matches!(&outcomes[..], [Outcome::LowSpace(m)] if m.contains("share most of their files")),
            "{outcomes:?}"
        );
        assert!(paths.iter().all(|path| path.exists()));
    }

    /// The limit counts every byte of a folder, so a linked folder still goes
    /// when the folders are over it.
    #[test]
    fn pressure_limit_deletes_linked_folders() {
        let f = fixture();
        let (a_lease, a) = linked(&f, "a");
        skip(&f, 100);
        let (_, b) = filled(&f, "b", 2_000_000);
        skip(&f, QUIET + 100);
        set_local(
            &f,
            space::Change {
                limit: Some(space::Limit(Some(3_000_000))),
                ..Default::default()
            },
        );
        let outcomes = f.reap();
        assert!(
            matches!(&outcomes[..], [Outcome::Deleted(d)]
                if is_pressure(&outcomes[0]) && d.lease.id == a_lease.id),
            "{outcomes:?}"
        );
        assert!(!a.exists() && b.exists());
    }

    #[test]
    fn deleted_bytes_count_for_a_day_at_most() {
        let f = fixture();
        let (_, a) = filled(&f, "a", 2_000_000);
        skip(&f, 100);
        let (_, b) = filled(&f, "b", 2_000_000);
        skip(&f, QUIET + 100);
        let free = 10_000_000_000;
        f.store.free.store(free, Ordering::Relaxed);
        set_floor(&f, Some(free + 1_000_000));
        assert!(matches!(&f.reap()[..], [o] if is_pressure(o)));
        assert!(!a.exists() && b.exists());
        skip(&f, usage::PINNED);
        let outcomes = f.reap();
        assert!(
            matches!(&outcomes[..], [o] if is_pressure(o)),
            "{outcomes:?}"
        );
        assert!(!b.exists());
    }

    #[test]
    fn no_pressure_without_a_gap() {
        let f = fixture();
        set_floor(&f, None);
        let (_, a) = filled(&f, "a", 2_000_000);
        let (_, b) = filled(&f, "b", 2_000_000);
        skip(&f, QUIET + 100);
        assert!(f.reap().is_empty());
        assert!(a.exists() && b.exists());
    }

    fn set_space(f: &Fixture, name: &str, change: space::Change) {
        space::set(&f.store, name, change).unwrap();
    }

    fn limit(bytes: u64) -> space::Change {
        space::Change {
            limit: Some(space::Limit(Some(bytes))),
            ..Default::default()
        }
    }

    /// Leases a, b and c on space a, used in that order and not since, with
    /// 2 MB each, under a limit that two of them must go for.
    fn over_its_limit(f: &Fixture) -> (Space, [(Lease, PathBuf); 3]) {
        let a = space(f, "a", None);
        let first = filled(f, "a", 2_000_000);
        skip(f, 100);
        let second = filled(f, "b", 2_000_000);
        skip(f, 100);
        let third = filled(f, "c", 2_000_000);
        skip(f, QUIET + 100);
        for (_, path) in [&first, &second, &third] {
            assert_eq!(path.parent().unwrap(), a.leases());
        }
        set_space(f, "a", limit(2_500_000));
        (a, [first, second, third])
    }

    fn pressure_on(outcome: &Outcome, lease: &Lease, label: &str) -> bool {
        matches!(outcome, Outcome::Deleted(d) | Outcome::WouldDelete(d)
            if d.lease.id == lease.id && d.reason.label() == label)
    }

    #[test]
    fn pressure_brings_a_space_under_its_limit() {
        let f = fixture();
        let (_, [(a, a_path), (b, b_path), (_, c_path)]) = over_its_limit(&f);
        let outcomes = f.reap();
        let label = "to bring a under its limit";
        assert!(
            matches!(&outcomes[..], [x, y] if pressure_on(x, &a, label) && pressure_on(y, &b, label)),
            "{outcomes:?}"
        );
        assert!(!a_path.exists() && !b_path.exists() && c_path.exists());
        // A new lease with a deleted folder's ID must not get its size.
        let now = f.store.now();
        assert_eq!(usage::lease(f.store.root(), &a.id, now), None);
        assert_eq!(usage::lease(f.store.root(), &b.id, now), None);
        assert!(f.reap().is_empty());
        assert!(c_path.exists());
    }

    /// A saved total that is over the limit and over an hour old, such as one
    /// that counts a trash emptied since, is measured again before any folder
    /// goes.
    #[test]
    fn pressure_on_a_space_measures_an_old_total_again() {
        let f = fixture();
        let (a, leases) = over_its_limit(&f);
        set_space(&f, "a", limit(7_000_000));
        save_total(&f, &a, 90_000_000, usage::REFRESH + 100);
        assert!(f.reap().is_empty());
        assert!(leases.iter().all(|(_, path)| path.exists()));
        let saved = usage::place(f.store.root(), &a.id, f.store.now()).unwrap();
        assert!(saved < 7_000_000, "{saved}");
    }

    /// What the normal pass deleted on a space counts, and pressure takes
    /// only what is still over.
    #[test]
    fn pressure_on_a_space_counts_what_the_normal_pass_deleted() {
        let f = fixture();
        let (_, [(a, a_path), (b, b_path), (c, c_path)]) = over_its_limit(&f);
        set_space(&f, "a", limit(7_000_000));
        assert!(f.reap().is_empty());
        let cwd = f.base.join("one");
        f.store.lease(&cwd, Some("a"), Some(QUIET), None).unwrap();
        skip(&f, QUIET + 100);
        set_space(&f, "a", limit(3_000_000));
        // The normal pass deletes a, which is idle, and pressure only b.
        let idle = |o: &Outcome| {
            matches!(o, Outcome::Deleted(d) | Outcome::WouldDelete(d)
                if d.lease.id == a.id && !is_pressure(o))
        };
        let label = "to bring a under its limit";
        let mut outcomes = Vec::new();
        f.store
            .reap(true, &mut GitHub::with(None), |o| outcomes.push(o))
            .unwrap();
        outcomes.retain(|o| !matches!(o, Outcome::Fresh { .. }));
        assert!(
            matches!(&outcomes[..], [x @ Outcome::WouldDelete(_), y]
                if idle(x) && pressure_on(y, &b, label)),
            "{outcomes:?}"
        );
        assert!(a_path.exists() && b_path.exists() && c_path.exists());
        let outcomes = f.reap();
        assert!(
            matches!(&outcomes[..], [x @ Outcome::Deleted(_), y]
                if idle(x) && pressure_on(y, &b, label)),
            "{outcomes:?}"
        );
        assert!(!a_path.exists() && !b_path.exists() && c_path.exists());
        assert!(f.store.load(&c.id).is_ok());
    }

    /// The free space that tests give spaces.
    const SPACE_FREE: u64 = 10_000_000_000;

    /// Gives every space `SPACE_FREE`, and space `name` a floor above it.
    fn below_its_floor(f: &Fixture, name: &str) {
        f.store.space_free.store(SPACE_FREE, Ordering::Relaxed);
        let change = space::Change {
            min_free: Some(space::Limit(Some(SPACE_FREE + 1_000_000_000))),
            ..Default::default()
        };
        set_space(f, name, change);
    }

    /// Saves `bytes` as the total of `space`, measured `age` ago.
    fn save_total(f: &Fixture, space: &Space, bytes: u64, age: u64) {
        let root = f.store.root();
        let at = f.store.now() - age;
        usage::record(
            root,
            usage::mark(root),
            &[(space.id.clone(), bytes)],
            &[],
            at,
        );
    }

    #[test]
    fn pressure_on_a_space_names_each_cause() {
        let f = fixture();
        let (_, [(x, x_path), (y, y_path), (z, z_path)]) = over_its_limit(&f);
        below_its_floor(&f, "a");
        set_space(&f, "a", limit(4_500_000));
        let outcomes = f.reap();
        let floor = "to free space on a";
        assert!(
            matches!(&outcomes[..], [p, q, r, Outcome::LowSpace(m)]
                if pressure_on(p, &x, "to bring a under its limit")
                    && pressure_on(q, &y, floor) && pressure_on(r, &z, floor)
                    && m.starts_with("storage space a has")),
            "{outcomes:?}"
        );
        assert!(
            outcomes[..3]
                .iter()
                .all(|o| matches!(o, Outcome::Deleted(_)))
        );
        assert!(!x_path.exists() && !y_path.exists() && !z_path.exists());
    }

    /// Below its floor with only linked folders quiet, a space keeps them.
    #[test]
    fn pressure_on_a_space_keeps_folders_that_give_little_back() {
        let f = fixture();
        let a = space(&f, "a", None);
        let paths: Vec<_> = ["a", "b"]
            .iter()
            .map(|name| {
                skip(&f, 100);
                linked(&f, name).1
            })
            .collect();
        assert!(
            paths
                .iter()
                .all(|path| path.parent().unwrap() == a.leases())
        );
        skip(&f, QUIET + 100);
        below_its_floor(&f, "a");
        let outcomes = f.reap();
        assert!(
            matches!(&outcomes[..], [Outcome::LowSpace(m)]
                if m.starts_with("storage space a has") && m.contains("share most of their files")),
            "{outcomes:?}"
        );
        assert!(paths.iter().all(|path| path.exists()));
    }

    /// A space that did not answer in the normal pass is skipped, even when
    /// it answers again.
    #[test]
    fn pressure_skips_a_space_that_did_not_answer_earlier() {
        let f = fixture();
        let (_, leases) = over_its_limit(&f);
        let answered = HashMap::new();
        let mut outcomes = Vec::new();
        f.store
            .relieve_spaces(false, &answered, &mut Gone::default(), &mut |o| {
                outcomes.push(o)
            })
            .unwrap();
        assert!(outcomes.is_empty(), "{outcomes:?}");
        assert!(leases.iter().all(|(_, path)| path.exists()));
    }

    /// A space that stops answering is left at the first folder that waits
    /// for it, whether in the scan or in the deletions.
    #[test]
    fn pressure_stops_on_a_space_that_stops_answering() {
        for in_scan in [true, false] {
            let f = fixture();
            let (_, [(x, x_path), (_, y_path), (_, z_path)]) = over_its_limit(&f);
            below_its_floor(&f, "a");
            let a = f.store.spaces().unwrap().into_iter().next().unwrap();
            // The folders are still there, but the disk is not its own.
            let lose = || fs::write(a.path.join(".sublet-space"), "0123456789abcdef\n").unwrap();
            if in_scan {
                lose();
            }
            let mut outcomes = Vec::new();
            let result = f
                .store
                .relieve_from(Some(&a), false, 0, &mut Gone::default(), &mut |o| {
                    // It stops answering after the first deletion.
                    if matches!(o, Outcome::Deleted(_)) {
                        lose();
                    }
                    outcomes.push(o);
                });
            assert!(result.is_err(), "{outcomes:?}");
            if in_scan {
                assert!(outcomes.is_empty(), "{outcomes:?}");
                assert!(x_path.exists());
            } else {
                assert!(
                    matches!(&outcomes[..], [d, Outcome::Kept { .. }] if pressure_on(d, &x, "to bring a under its limit")),
                    "{outcomes:?}"
                );
                assert!(!x_path.exists());
            }
            assert!(y_path.exists() && z_path.exists());
        }
    }

    #[test]
    fn pressure_on_a_space_keeps_folders_in_use() {
        let f = fixture();
        let (_, [(_, a_path), (b, b_path), (c, c_path)]) = over_its_limit(&f);
        let mut child = Command::new("/bin/sleep")
            .arg("60")
            .stdin(File::open(a_path.join("f")).unwrap())
            .spawn()
            .unwrap();
        let outcomes = f.reap();
        child.kill().unwrap();
        child.wait().unwrap();
        let label = "to bring a under its limit";
        assert!(
            matches!(&outcomes[..], [x, y] if pressure_on(x, &b, label) && pressure_on(y, &c, label)),
            "{outcomes:?}"
        );
        assert!(a_path.exists() && !b_path.exists() && !c_path.exists());
    }

    #[test]
    fn pressure_on_a_space_keeps_recent_folders() {
        let f = fixture();
        let (_, leases) = over_its_limit(&f);
        let cwd = f.base.join("one");
        for name in ["a", "b", "c"] {
            f.store.lease(&cwd, Some(name), None, None).unwrap();
        }
        let outcomes = f.reap();
        assert!(
            matches!(&outcomes[..], [Outcome::LowSpace(m)]
                if m.starts_with("leases on storage space a use") && m.contains("over their limit")),
            "{outcomes:?}"
        );
        assert!(leases.iter().all(|(_, path)| path.exists()));
    }

    #[test]
    fn pressure_dry_run_on_a_space_changes_nothing() {
        let f = fixture();
        let (space, [(a, _), (b, _), (c, _)]) = over_its_limit(&f);
        // An old total is measured again, but not saved.
        save_total(&f, &space, 90_000_000, usage::REFRESH + 100);
        let mut outcomes = Vec::new();
        f.store
            .reap(true, &mut GitHub::with(None), |o| outcomes.push(o))
            .unwrap();
        outcomes.retain(|o| !matches!(o, Outcome::Fresh { .. }));
        let label = "to bring a under its limit";
        assert!(
            matches!(&outcomes[..], [x, y] if pressure_on(x, &a, label) && pressure_on(y, &b, label)),
            "{outcomes:?}"
        );
        for lease in [a, b, c] {
            assert!(f.store.path(&lease).unwrap().exists());
            assert!(f.store.load(&lease.id).is_ok());
        }
        let root = f.store.root();
        assert_eq!(
            usage::place(root, &space.id, f.store.now()),
            Some(90_000_000)
        );
        assert_eq!(usage::freed(root, &space.id), None);
    }

    /// A total saved in the last hour is used as it is, so a space that stays
    /// over its limit is not measured at each run.
    #[test]
    fn pressure_on_a_space_uses_a_recent_total() {
        let f = fixture();
        let (a, [(_, path), ..]) = over_its_limit(&f);
        let cwd = f.base.join("one");
        let relet = || {
            for name in ["a", "b", "c"] {
                f.store.lease(&cwd, Some(name), None, None).unwrap();
            }
        };
        relet();
        let low = |outcomes: Vec<Outcome>| match &outcomes[..] {
            [Outcome::LowSpace(m)] => m.clone(),
            _ => panic!("{outcomes:?}"),
        };
        let first = low(f.reap());
        // It grows, but the total from the last run is still used.
        fs::write(path.join("g"), vec![0; 3_000_000]).unwrap();
        skip(&f, 600);
        relet();
        assert_eq!(low(f.reap()), first);
        // Once that total is over an hour old, it is measured again.
        let saved = usage::place(f.store.root(), &a.id, f.store.now()).unwrap();
        save_total(&f, &a, saved, usage::REFRESH + 100);
        relet();
        let again = low(f.reap());
        assert_ne!(again, first);
    }

    /// A recent total that counts a trash emptied in this run is measured
    /// again.
    #[test]
    fn pressure_on_a_space_measures_again_after_emptying_its_trash() {
        let f = fixture();
        let (a, leases) = over_its_limit(&f);
        set_space(&f, "a", limit(7_000_000));
        fs::create_dir_all(a.trash().join("x")).unwrap();
        save_total(&f, &a, 90_000_000, 0);
        assert!(f.reap().is_empty());
        assert!(!a.trash().join("x").exists());
        assert!(leases.iter().all(|(_, path)| path.exists()));
    }

    /// A limit above what the whole disk uses needs no total.
    #[test]
    fn pressure_on_a_space_skips_a_limit_that_the_disk_cannot_pass() {
        let f = fixture();
        let (a, leases) = over_its_limit(&f);
        let limit_bytes = space::disk_used(&a.path).unwrap() + 1_000_000_000_000;
        set_space(&f, "a", limit(limit_bytes));
        // A total that says otherwise is not even read.
        save_total(&f, &a, limit_bytes * 2, 0);
        assert!(f.reap().is_empty());
        assert!(leases.iter().all(|(_, path)| path.exists()));
    }

    #[test]
    fn pressure_on_a_space_leaves_other_places_alone() {
        let f = fixture();
        let a = space(&f, "a", None);
        let b = space(&f, "b", None);
        let (x, x_path) = filled(&f, "x", 2_000_000);
        set_space(&f, "a", limit(1));
        let (_, y_path) = filled(&f, "y", 2_000_000);
        set_space(&f, "b", limit(1));
        let (_, z_path) = filled(&f, "z", 2_000_000);
        assert_eq!(x_path.parent().unwrap(), a.leases());
        assert_eq!(y_path.parent().unwrap(), b.leases());
        assert_eq!(z_path.parent().unwrap(), f.store.leases());
        set_space(&f, "b", limit(1_000_000_000_000));
        skip(&f, QUIET + 100);
        set_space(&f, "a", limit(1_000_000));
        let outcomes = f.reap();
        assert!(
            matches!(&outcomes[..], [o] if pressure_on(o, &x, "to bring a under its limit")),
            "{outcomes:?}"
        );
        assert!(!x_path.exists() && y_path.exists() && z_path.exists());
        assert!(f.reap().is_empty());
    }

    /// A left folder goes before an older folder that is still in use by its
    /// lease, and the lease's own folder stays.
    #[test]
    fn pressure_on_a_space_deletes_left_folders_first() {
        let f = fixture();
        let a = space(&f, "a", None);
        space(&f, "b", None);
        let (older, older_path) = filled(&f, "older", 2_000_000);
        skip(&f, 100);
        let (moved, left_path) = filled(&f, "moved", 2_000_000);
        unplug(&a);
        let cwd = f.base.join("one");
        let (_, moved_path) = f.store.lease(&cwd, Some("moved"), None, None).unwrap();
        plug(&a);
        assert_eq!(older_path.parent().unwrap(), a.leases());
        assert_eq!(left_path.parent().unwrap(), a.leases());
        assert_ne!(moved_path, left_path);
        skip(&f, QUIET + 100);
        set_space(&f, "a", limit(2_500_000));
        let a = f.store.spaces().unwrap().remove(0);
        let mut gone = Gone::default();
        let mut outcomes = Vec::new();
        f.store
            .relieve_from(Some(&a), false, u64::MAX, &mut gone, &mut |o| {
                outcomes.push(o)
            })
            .unwrap();
        assert!(
            matches!(&outcomes[..], [Outcome::Deleted(d)]
                if d.lease.id == moved.id && d.lease.left),
            "{outcomes:?}"
        );
        assert!(!left_path.exists() && older_path.exists() && moved_path.exists());
        assert!(!gone.has_current(&moved.id) && !gone.has_current(&older.id));
    }

    /// With no floor, a space takes new folders however full it is.
    #[test]
    fn a_space_with_no_floor_takes_folders_when_the_reserve_is_huge() {
        let f = fixture();
        let a = space(&f, "a", None);
        f.store.reserve.store(u64::MAX, Ordering::Relaxed);
        let change = space::Change {
            min_free: Some(space::Limit(None)),
            ..Default::default()
        };
        set_space(&f, "a", change);
        let saved = f.store.spaces().unwrap().remove(0);
        assert_eq!(saved.min_free, Some(None));
        assert_eq!(saved.min_free(u64::MAX), 0);
        let (lease, path) = filled(&f, "x", 2_000_000);
        assert_eq!(path.parent().unwrap(), a.leases());
        // It keeps its folder there too.
        let cwd = f.base.join("one");
        assert_eq!(f.store.lease(&cwd, Some("x"), None, None).unwrap().1, path);
        skip(&f, QUIET + 100);
        let outcomes = f.reap();
        assert!(
            !outcomes
                .iter()
                .any(|o| is_pressure(o) || matches!(o, Outcome::LowSpace(_))),
            "{outcomes:?}"
        );
        assert!(path.exists() && f.store.load(&lease.id).is_ok());
    }

    /// Each place that stays low is reported, the internal disk first.
    #[test]
    fn each_low_place_is_reported() {
        let f = fixture();
        over_its_limit(&f);
        let cwd = f.base.join("one");
        for name in ["a", "b", "c"] {
            f.store.lease(&cwd, Some(name), None, None).unwrap();
        }
        let free = 10_000_000_000;
        f.store.free.store(free, Ordering::Relaxed);
        set_floor(&f, Some(free + 1_000_000));
        let outcomes = f.reap();
        assert!(
            matches!(&outcomes[..], [Outcome::LowSpace(m), Outcome::LowSpace(n)]
                if m.starts_with("the internal disk has")
                    && n.starts_with("leases on storage space a use")),
            "{outcomes:?}"
        );
    }

    /// Snapshots can keep what cleanup deleted on a space, so the next runs
    /// count it until free space shows it.
    #[test]
    fn pressure_on_a_space_counts_what_snapshots_hold() {
        let f = fixture();
        let a = space(&f, "a", None);
        let (x, x_path) = filled(&f, "x", 2_000_000);
        skip(&f, 100);
        let (_, y_path) = filled(&f, "y", 2_000_000);
        skip(&f, QUIET + 100);
        f.store.space_free.store(SPACE_FREE, Ordering::Relaxed);
        let change = space::Change {
            min_free: Some(space::Limit(Some(SPACE_FREE + 1_000_000))),
            ..Default::default()
        };
        set_space(&f, "a", change);
        let outcomes = f.reap();
        assert!(
            matches!(&outcomes[..], [o] if pressure_on(o, &x, "to free space on a")),
            "{outcomes:?}"
        );
        assert!(!x_path.exists() && y_path.exists());
        // Free space did not rise, and y still stays.
        assert!(f.reap().is_empty());
        assert!(y_path.exists());
        let saved = usage::freed(f.store.root(), &a.id).unwrap();
        assert!(saved.pending(SPACE_FREE, f.store.now()) >= 2_000_000);
        // Once free space shows it, nothing more is counted.
        f.store
            .space_free
            .store(SPACE_FREE + 2_100_000, Ordering::Relaxed);
        assert!(f.reap().is_empty());
        assert_eq!(usage::freed(f.store.root(), &a.id), None);
    }

    /// What pressure deleted on a space leaves its saved total at once, so a
    /// run that does not measure the space again does not count it.
    #[test]
    fn pressure_on_a_space_takes_its_deletions_out_of_the_total() {
        let f = fixture();
        let (_, [(x, x_path), (y, y_path), (_, z_path)]) = over_its_limit(&f);
        let a = f.store.spaces().unwrap().into_iter().next().unwrap();
        let relieve = || {
            let mut outcomes = Vec::new();
            f.store
                .relieve_from(Some(&a), false, u64::MAX, &mut Gone::default(), &mut |o| {
                    outcomes.push(o)
                })
                .unwrap();
            outcomes
        };
        let label = "to bring a under its limit";
        let outcomes = relieve();
        assert!(
            matches!(&outcomes[..], [o, p] if pressure_on(o, &x, label) && pressure_on(p, &y, label)),
            "{outcomes:?}"
        );
        let saved = usage::place(f.store.root(), &a.id, f.store.now()).unwrap();
        assert!(saved < 2_500_000, "{saved}");
        // The total is still recent, and no longer over.
        skip(&f, 600);
        assert!(relieve().is_empty());
        assert!(!x_path.exists() && !y_path.exists() && z_path.exists());
    }

    /// A space on the internal disk shares the sublet folder's count of what
    /// snapshots hold, so what pressure deleted there also counts for the
    /// internal disk.
    #[test]
    fn pressure_on_a_space_on_the_internal_disk_counts_for_both() {
        let f = fixture();
        f.store.same_disk.store(true, Ordering::Relaxed);
        let free = SPACE_FREE;
        f.store.free.store(free, Ordering::Relaxed);
        f.store.space_free.store(free, Ordering::Relaxed);
        let a = space(&f, "a", None);
        let (x, x_path) = filled(&f, "x", 2_000_000);
        skip(&f, 100);
        let (_, y_path) = filled(&f, "y", 2_000_000);
        // A full space sends the next lease to the sublet folder.
        set_space(&f, "a", limit(1));
        let (_, z_path) = filled(&f, "z", 2_000_000);
        assert_eq!(z_path.parent().unwrap(), f.store.leases());
        set_space(&f, "a", limit(1_000_000_000_000));
        skip(&f, QUIET + 100);
        let change = space::Change {
            min_free: Some(space::Limit(Some(free + 1_000_000))),
            ..Default::default()
        };
        set_space(&f, "a", change);
        let outcomes = f.reap();
        assert!(
            matches!(&outcomes[..], [o] if pressure_on(o, &x, "to free space on a")),
            "{outcomes:?}"
        );
        let root = f.store.root();
        assert_eq!(usage::freed(root, &a.id), None);
        let saved = usage::freed(root, usage::LOCAL_KEY).unwrap();
        assert!(saved.pending(free, f.store.now()) >= 2_000_000, "{saved:?}");
        // Snapshots still hold x, which the internal disk counts too.
        set_floor(&f, Some(free + 1_000_000));
        assert!(f.reap().is_empty());
        assert!(!x_path.exists() && y_path.exists() && z_path.exists());
    }

    fn is_slow_place(outcome: &Outcome, space: &Space) -> bool {
        matches!(outcome, Outcome::Kept { what, reason }
            if *what == space.leases().display().to_string() && reason == SLOW_PLACE)
    }

    /// A total that takes too long to measure is reported, and the floor
    /// still frees space.
    #[test]
    fn pressure_goes_on_when_a_space_is_slow_to_measure() {
        let f = fixture();
        let (a, [(x, x_path), (y, y_path), (z, z_path)]) = over_its_limit(&f);
        below_its_floor(&f, "a");
        set_space(&f, "a", limit(4_500_000));
        let slow = Limits::fixed(Duration::from_secs(600), Duration::ZERO, SCAN_LIMIT);
        let store = f.limited(slow);
        let outcomes = reap_on(&store, &mut GitHub::with(None));
        let floor = "to free space on a";
        assert!(
            matches!(&outcomes[..], [s, p, q, r, Outcome::LowSpace(_)]
                if is_slow_place(s, &a) && pressure_on(p, &x, floor)
                    && pressure_on(q, &y, floor) && pressure_on(r, &z, floor)),
            "{outcomes:?}"
        );
        assert!(!x_path.exists() && !y_path.exists() && !z_path.exists());
    }

    /// Folders that take too long to measure stay, and the space is not
    /// reported as unavailable.
    #[test]
    fn pressure_keeps_folders_that_are_slow_to_measure() {
        let f = fixture();
        let (a, leases) = over_its_limit(&f);
        below_its_floor(&f, "a");
        let store = f.limited(Limits::fixed(
            Duration::ZERO,
            Duration::ZERO,
            Duration::ZERO,
        ));
        let answered = HashMap::from([(a.id.clone(), SPACE_FREE)]);
        let mut outcomes = Vec::new();
        store
            .relieve_spaces(false, &answered, &mut Gone::default(), &mut |o| {
                outcomes.push(o)
            })
            .unwrap();
        assert!(
            matches!(&outcomes[..], [s, Outcome::LowSpace(m)]
                if is_slow_place(s, &a) && m.starts_with("storage space a has")),
            "{outcomes:?}"
        );
        assert!(leases.iter().all(|(_, path)| path.exists()));
        let outcomes = reap_on(&store, &mut GitHub::with(None));
        assert!(
            !outcomes
                .iter()
                .any(|o| matches!(o, Outcome::Unavailable(_) | Outcome::Deleted(_))),
            "{outcomes:?}"
        );
        assert!(leases.iter().all(|(_, path)| path.exists()));
    }

    /// A folder too big for the short walk under the lock goes by the walk
    /// before it, whether it ends for its age or its size.
    #[test]
    fn a_folder_too_big_to_walk_under_the_lock_goes_by_the_first_walk() {
        let f = fixture();
        space(&f, "a", None);
        let quick = Limits::fixed(Duration::from_secs(600), USED_LIMIT, Duration::ZERO);
        let (idle, idle_path) = filled(&f, "idle", 10);
        let (big, big_path) = filled(&f, "big", 2_000_000);
        // Past the default lifespan of 7 days.
        f.age(&idle, 200);
        let mut record = f.store.load(&big.id).unwrap();
        record.idle = 400 * 3600;
        record.max = Some(1_000_000);
        f.store.save(&record).unwrap();
        let outcomes = reap_on(&f.limited(quick), &mut GitHub::with(None));
        assert_eq!(outcomes.len(), 2, "{outcomes:?}");
        assert!(
            outcomes.iter().all(|o| matches!(o, Outcome::Deleted(_))),
            "{outcomes:?}"
        );
        assert!(!idle_path.exists() && !big_path.exists());
    }

    /// The walk of a lease that `reap` saved.
    fn saved_walk(f: &Fixture, lease: &Lease) -> Saved {
        scans::load(f.store.root())[&lease.id]
    }

    fn save_walk(f: &Fixture, lease: &Lease, walk: Saved) {
        fs::remove_file(f.store.root().join("scans.json")).unwrap();
        let walks = BTreeMap::from([(lease.id.clone(), walk)]);
        let live = HashSet::from([lease.id.as_str()]);
        scans::save(f.store.root(), walks, &live, f.store.now()).unwrap();
    }

    fn walks_of_a_reap(f: &Fixture) -> usize {
        *f.store.walks.lock().unwrap() = Some(Vec::new());
        f.reap();
        f.store.walks.lock().unwrap().take().unwrap().len()
    }

    /// The last use only moves forward, so a folder that was not due by its
    /// saved walk is not walked again until its size is too old.
    #[test]
    fn a_saved_walk_keeps_a_folder_without_another() {
        let f = fixture();
        let (lease, path) = filled(&f, "one", 10);
        skip(&f, OVERSIZE_QUIET + 100);
        assert_eq!(walks_of_a_reap(&f), 1);
        assert_eq!(walks_of_a_reap(&f), 0);
        // The disk was connected again and has another number.
        let walk = saved_walk(&f, &lease);
        let (dev, ino, sec, nsec) = walk.folder.unwrap();
        let moved = |folder| Saved {
            folder: Some(folder),
            ..walk
        };
        save_walk(&f, &lease, moved((dev + 1, ino, sec, nsec)));
        assert_eq!(walks_of_a_reap(&f), 0);
        // A walk of another folder, or from a clock that was ahead.
        save_walk(&f, &lease, moved((dev, ino + 1, sec, nsec)));
        assert_eq!(walks_of_a_reap(&f), 1);
        let ahead = Saved {
            at: f.store.now() + 9_000,
            ..walk
        };
        save_walk(&f, &lease, ahead);
        assert_eq!(walks_of_a_reap(&f), 1);
        save_walk(&f, &lease, walk);
        skip(&f, SIZE_AGE);
        assert_eq!(walks_of_a_reap(&f), 1);
        assert!(path.exists());
    }

    /// A saved walk that says a folder is idle and too big does not delete
    /// it: cleanup walks it and sees the newer use.
    #[test]
    fn a_saved_walk_never_deletes_a_folder() {
        let f = fixture();
        let (lease, path) = filled(&f, "one", 10);
        skip(&f, OVERSIZE_QUIET + 100);
        f.reap();
        let walk = saved_walk(&f, &lease);
        f.age(&lease, 200);
        let used = UNIX_EPOCH + Duration::from_secs(f.store.now() - 60);
        let file = File::create(path.join("new")).unwrap();
        file.set_times(FileTimes::new().set_modified(used)).unwrap();
        let wrong = Saved {
            bytes: u64::MAX,
            newest: 1,
            at: f.store.now(),
            ..walk
        };
        save_walk(&f, &lease, wrong);
        let outcomes = f.reap();
        assert!(
            !outcomes.iter().any(|o| matches!(o, Outcome::Deleted(_))),
            "{outcomes:?}"
        );
        assert!(path.join("new").exists());
    }

    /// A removal that runs out of time keeps what it did, and the next one
    /// goes on from there.
    #[test]
    fn a_removal_out_of_time_goes_on_later() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("trash").join("one");
        fs::create_dir_all(path.join("a/b")).unwrap();
        fs::write(path.join("a/b/f"), "x").unwrap();
        // What a link points at stays.
        let outside = dir.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("f"), "x").unwrap();
        std::os::unix::fs::symlink(&outside, path.join("link")).unwrap();
        let error = remove_until(&path, Some(Instant::now())).unwrap_err();
        assert!(error.is::<Unfinished>() && !is_stalled(&error));
        assert!(path.exists());
        let later = Instant::now() + Duration::from_secs(60);
        remove_until(&path, Some(later)).unwrap();
        assert!(!path.exists() && outside.join("f").exists());
    }

    #[test]
    fn a_folder_that_cannot_be_measured_can_be_released() {
        let f = fixture();
        let (slow, slow_path) = filled(&f, "slow", 10);
        f.store.slow.lock().unwrap().insert(slow.id.clone(), 0);
        assert_eq!(f.store.release(&slow.id).unwrap(), Released::Deleted(0));
        let (closed, closed_path) = filled(&f, "closed", 10);
        let inner = closed_path.join("inner");
        fs::create_dir(&inner).unwrap();
        fs::write(inner.join("f"), "x").unwrap();
        fs::set_permissions(&inner, Permissions::from_mode(0o000)).unwrap();
        assert_eq!(f.store.release(&closed.id).unwrap(), Released::Deleted(0));
        assert!(!slow_path.exists() && !closed_path.exists());
    }

    /// `/System/Volumes` holds the mount points of macOS itself.
    #[test]
    fn a_folder_with_a_disk_mounted_in_it_is_seen() {
        let error = check_mounts(Path::new("/System/Volumes")).unwrap_err();
        assert!(error.to_string().contains("another disk is mounted in it"));
        let dir = tempfile::tempdir().unwrap();
        check_mounts(dir.path()).unwrap();
        // The folder may be the mount point of its own disk.
        check_mounts(Path::new("/System/Volumes/VM")).unwrap();
    }

    /// Its size is not known, so cleanup has to measure it.
    #[test]
    fn a_partial_walk_does_not_hide_a_folder_over_its_max() {
        let f = fixture();
        let (lease, _) = filled(&f, "one", 10);
        skip(&f, OVERSIZE_QUIET + 100);
        f.reap();
        let walk = saved_walk(&f, &lease);
        let partial = Saved {
            bytes: 0,
            partial: true,
            ..walk
        };
        assert!(f.store.not_due(&lease, &walk).is_some());
        assert!(f.store.not_due(&lease, &partial).is_none());
        // One that took all the time there is waits for hours.
        let full = Saved {
            took_ms: 600_000,
            ..partial
        };
        assert!(f.store.not_due(&lease, &full).is_some());
        skip(&f, SIZE_AGE);
        assert!(f.store.not_due(&lease, &full).is_none());
    }

    #[test]
    fn a_bad_record_says_which_file_it_is() {
        let f = fixture();
        let (lease, _) = f.lease("one");
        let path = f.store.record(&lease);
        fs::write(&path, "{bad").unwrap();
        let error = format!("{:#}", f.store.load(&lease.id).unwrap_err());
        assert!(error.contains(&path.display().to_string()), "{error}");
    }

    #[test]
    fn a_name_is_not_blank() {
        let f = fixture();
        for name in [" ", "\u{3000}"] {
            assert!(
                f.store
                    .lease(&f.base.join("one"), Some(name), None, None)
                    .is_err()
            );
        }
    }

    /// Nobody waits for a dry run, and it saves nothing.
    #[test]
    fn a_dry_run_does_not_take_the_lock_or_save_walks() {
        let f = fixture();
        let (lease, path) = filled(&f, "one", 10);
        f.age(&lease, 200);
        *f.store.walks.lock().unwrap() = Some(Vec::new());
        let mut outcomes = Vec::new();
        f.store
            .reap(true, &mut GitHub::with(None), |o| outcomes.push(o))
            .unwrap();
        let walks = f.store.walks.lock().unwrap().take().unwrap();
        assert!(
            !walks.is_empty() && walks.iter().all(|(_, held)| !held),
            "{walks:?}"
        );
        assert!(
            matches!(&outcomes[..], [Outcome::WouldDelete(_)]),
            "{outcomes:?}"
        );
        assert!(path.exists());
        assert!(scans::load(f.store.root()).is_empty());
    }

    /// A `lease` call goes by an older total when a place takes too long to
    /// measure, and the next calls do not try again at once.
    #[test]
    fn a_lease_uses_an_old_total_when_measuring_is_slow() {
        let f = fixture();
        let a = space(&f, "a", None);
        filled(&f, "one", 2_000_000);
        let now = f.store.now();
        let measuring = usage::mark(f.store.root());
        usage::record(f.store.root(), measuring, &[(a.id.clone(), 7)], &[], now);
        let later = now + OLD_TOTAL / 2;
        let total = f.store.total_for_lease(Some(&a), later).unwrap();
        assert!(total >= 2_000_000);
        f.store.slow.lock().unwrap().insert(a.id.clone(), 0);
        assert_eq!(f.store.total_for_lease(Some(&a), later), Some(7));
        f.store.slow.lock().unwrap().clear();
        assert_eq!(f.store.total_for_lease(Some(&a), later + 1), Some(7));
        let much_later = now + OLD_TOTAL;
        let total = f.store.total_for_lease(Some(&a), much_later).unwrap();
        assert!(total >= 2_000_000);
    }

    /// The long walk runs without the lock that `lease` waits for, and the
    /// walk under it is short, as in scheduled cleanup.
    #[test]
    fn the_long_walk_runs_without_the_lock() {
        let f = fixture();
        space(&f, "a", None);
        let (lease, path) = filled(&f, "one", 10);
        f.age(&lease, 200);
        let store = f.limited(Limits::scheduled());
        *store.walks.lock().unwrap() = Some(Vec::new());
        let outcomes = reap_on(&store, &mut GitHub::with(None));
        assert!(
            matches!(&outcomes[..], [Outcome::Deleted(d)] if d.lease.id == lease.id),
            "{outcomes:?}"
        );
        assert!(!path.exists());
        let walks = store.walks.lock().unwrap().take().unwrap();
        let long = Some(CLEANUP_SCAN_LIMIT);
        assert!(walks.contains(&(long, false)), "{walks:?}");
        assert!(walks.iter().any(|(_, held)| *held), "{walks:?}");
        assert!(
            walks
                .iter()
                .all(|(limit, held)| !held || *limit == Some(LOCKED_LIMIT)),
            "{walks:?}"
        );
    }

    /// A lease call between the walk without the lock and taking it keeps
    /// the folder.
    #[test]
    fn a_folder_leased_again_after_the_walk_without_the_lock_stays() {
        let f = fixture();
        space(&f, "a", None);
        let (lease, path) = f.lease("one");
        fs::write(path.join("f"), "x").unwrap();
        f.age(&lease, 49);
        let store = f.limited(Limits::fixed(
            Duration::from_secs(600),
            USED_LIMIT,
            SCAN_LIMIT,
        ));
        let (other, cwd) = (f.store.clone(), f.base.join("one"));
        *store.before_lock.lock().unwrap() = Some(Box::new(move || {
            other.lease(&cwd, Some("default"), None, None).unwrap();
        }));
        let outcomes = reap_on(&store, &mut GitHub::with(None));
        assert!(outcomes.is_empty(), "{outcomes:?}");
        assert!(path.join("f").exists());
        assert_eq!(f.store.list().unwrap().0.len(), 1);
    }

    /// Once a scheduled run is out of time, it stops measuring folders on
    /// spaces, and says so once.
    #[test]
    fn a_run_past_its_end_stops_walking() {
        let f = fixture();
        space(&f, "a", None);
        let (x, x_path) = filled(&f, "x", 10);
        let (y, y_path) = filled(&f, "y", 10);
        f.age(&x, 200);
        f.age(&y, 200);
        let past = Instant::now();
        let limits = Limits {
            until: past,
            end: past,
            ..Limits::scheduled()
        };
        let store = f.limited(limits);
        *store.walks.lock().unwrap() = Some(Vec::new());
        let outcomes = reap_on(&store, &mut GitHub::with(None));
        assert!(
            matches!(&outcomes[..], [Outcome::Kept { what, reason }]
                if what == "storage spaces" && reason == OUT_OF_TIME),
            "{outcomes:?}"
        );
        assert!(x_path.exists() && y_path.exists());
        let walks = store.walks.lock().unwrap().take().unwrap();
        assert!(walks.is_empty(), "{walks:?}");
    }

    /// Use between the walk without the lock and the walk under it keeps the
    /// folder.
    #[test]
    fn a_folder_used_after_the_walk_without_the_lock_stays() {
        let f = fixture();
        space(&f, "a", None);
        let limits = Limits::fixed(Duration::from_secs(600), USED_LIMIT, SCAN_LIMIT);
        let (written, written_path) = filled(&f, "written", 10);
        let (opened, opened_path) = filled(&f, "opened", 10);
        f.age(&written, 200);
        f.age(&opened, 200);
        let only = |lease: &Lease| {
            let target = (lease.id.clone(), lease.left, f.store.folder(lease).unwrap());
            f.limited(limits).only(HashSet::from([target]))
        };
        // A build writes a file and exits.
        let store = only(&written);
        let now = store.now();
        let path = written_path.clone();
        *store.before_lock.lock().unwrap() = Some(Box::new(move || {
            let file = File::create(path.join("new")).unwrap();
            let used = UNIX_EPOCH + Duration::from_secs(now);
            file.set_times(FileTimes::new().set_modified(used)).unwrap();
        }));
        let outcomes = reap_on(&store, &mut GitHub::with(None));
        assert!(outcomes.is_empty(), "{outcomes:?}");
        assert!(written_path.join("new").exists());
        // A process opens a file and keeps it open.
        let store = only(&opened);
        let child = std::sync::Arc::new(std::sync::Mutex::new(None));
        let (slot, path) = (child.clone(), opened_path.clone());
        *store.before_lock.lock().unwrap() = Some(Box::new(move || {
            let started = Command::new("/bin/sleep")
                .arg("60")
                .stdin(File::open(path.join("f")).unwrap())
                .spawn()
                .unwrap();
            *slot.lock().unwrap() = Some(started);
        }));
        let outcomes = reap_on(&store, &mut GitHub::with(None));
        if let Some(mut child) = child.lock().unwrap().take() {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        assert!(
            matches!(&outcomes[..], [Outcome::Busy { what, .. }] if *what == opened.id),
            "{outcomes:?}"
        );
        assert!(opened_path.exists());
    }

    /// One folder that takes too long to measure does not stop pressure from
    /// deleting the others, and the space stays available.
    #[test]
    fn pressure_measures_the_other_folders_when_one_is_slow() {
        let f = fixture();
        let (a, [(x, x_path), (y, y_path), (z, z_path)]) = over_its_limit(&f);
        below_its_floor(&f, "a");
        f.store.slow.lock().unwrap().insert(x.id.clone(), 0);
        let answered = HashMap::from([(a.id.clone(), SPACE_FREE)]);
        let mut outcomes = Vec::new();
        f.store
            .relieve_spaces(false, &answered, &mut Gone::default(), &mut |o| {
                outcomes.push(o)
            })
            .unwrap();
        let deleted = |o: &Outcome, lease: &Lease| {
            is_pressure(o) && matches!(o, Outcome::Deleted(d) if d.lease.id == lease.id)
        };
        assert!(
            matches!(&outcomes[..], [s, p, q, Outcome::LowSpace(_)]
                if is_slow_place(s, &a) && deleted(p, &y) && deleted(q, &z)),
            "{outcomes:?}"
        );
        assert!(
            !outcomes
                .iter()
                .any(|o| matches!(o, Outcome::Unavailable(_))),
            "{outcomes:?}"
        );
        assert!(x_path.exists() && !y_path.exists() && !z_path.exists());
    }

    /// A folder that was measured, but is too slow to measure again before
    /// it is deleted, is kept, and the next folder still goes.
    #[test]
    fn pressure_does_not_report_a_slow_delete_as_unavailable() {
        let f = fixture();
        let (a, [(x, x_path), (y, y_path), _]) = over_its_limit(&f);
        // Past its lifespan, so that a failed walk is not just "not due".
        f.age(&x, 200);
        f.store.slow.lock().unwrap().insert(x.id.clone(), 1);
        let answered = HashMap::from([(a.id.clone(), SPACE_FREE)]);
        let mut outcomes = Vec::new();
        f.store
            .relieve_spaces(false, &answered, &mut Gone::default(), &mut |o| {
                outcomes.push(o)
            })
            .unwrap();
        let label = "to bring a under its limit";
        assert!(
            matches!(&outcomes[..], [Outcome::Kept { what, reason }, p, ..]
                if *what == x.id && reason.contains("too long") && pressure_on(p, &y, label)),
            "{outcomes:?}"
        );
        assert!(
            !outcomes
                .iter()
                .any(|o| matches!(o, Outcome::Unavailable(_))),
            "{outcomes:?}"
        );
        assert!(x_path.exists() && !y_path.exists());
    }

    /// Cleanup's longer limits end with its budget, and other commands keep
    /// the usual ones.
    #[test]
    fn cleanup_limits_end_with_the_budget() {
        let (long, usual) = (Duration::from_secs(600), Duration::from_secs(60));
        let past = Instant::now();
        assert_eq!(Limits::now(long, usual, past), usual);
        assert_eq!(Limits::now(Duration::ZERO, usual, past), Duration::ZERO);
        let soon = Instant::now() + Duration::from_secs(300);
        let left = Limits::now(long, usual, soon);
        assert!(left > usual && left <= Duration::from_secs(300), "{left:?}");
        let later = Instant::now() + Duration::from_secs(3600);
        assert_eq!(Limits::now(long, usual, later), long);
        let scheduled = Limits::scheduled();
        assert_eq!(scheduled.locked, None);
        assert!(scheduled.until <= Instant::now() + CLEANUP_BUDGET);
    }

    #[test]
    fn usual_commands_keep_the_short_limits() {
        let f = fixture();
        space(&f, "a", None);
        let (lease, _) = filled(&f, "one", 10);
        let now = f.store.now();
        assert_eq!(f.store.cleanup_walk(&lease), None);
        assert_eq!(f.store.used_limit(usage::LOCAL_KEY, now), USED_LIMIT);
        // Only a scheduled `sublet reap` gets the longer limits.
        let started = Store::at(f.store.root()).unwrap().for_reap(false);
        assert!(started.limits.is_none());
        assert_eq!(started.cleanup_walk(&lease), None);
        let scheduled = Store::at(f.store.root()).unwrap().for_reap(true);
        assert_eq!(scheduled.cleanup_walk(&lease), Some(CLEANUP_SCAN_LIMIT));
        // The dashboard's walk on a cleanup store ignores cleanup's limits.
        let store = f.limited(Limits::fixed(
            Duration::ZERO,
            Duration::ZERO,
            Duration::ZERO,
        ));
        assert!(store.scan_within(&lease, now, None).is_ok());
        // A place that the longer limit was not enough for gets the usual
        // one for an hour.
        let long = f.limited(Limits::fixed(
            Duration::from_secs(600),
            Duration::from_secs(1800),
            SCAN_LIMIT,
        ));
        let key = lease.space.clone().unwrap();
        assert_eq!(long.used_limit(&key, now), Duration::from_secs(1800));
        usage::record_slow(long.root(), &key, now);
        assert_eq!(long.used_limit(&key, now), USED_LIMIT);
        assert_eq!(
            long.used_limit(&key, now + usage::REFRESH),
            Duration::from_secs(1800)
        );
        usage::record(
            long.root(),
            usage::mark(long.root()),
            &[(key.clone(), 1)],
            &[],
            now,
        );
        assert_eq!(long.used_limit(&key, now), Duration::from_secs(1800));
    }

    /// A space that its longer limit was not enough for gets the usual one
    /// in the next runs, and the floor still frees space.
    #[test]
    fn a_space_too_slow_for_the_long_limit_gets_the_usual_one_next() {
        let f = fixture();
        let (a, [(x, x_path), ..]) = over_its_limit(&f);
        below_its_floor(&f, "a");
        let long = Duration::from_secs(1800);
        let store = f.limited(Limits::fixed(Duration::from_secs(600), long, SCAN_LIMIT));
        let now = store.now();
        assert_eq!(store.used_limit(&a.id, now), long);
        store.slow.lock().unwrap().insert(a.id.clone(), 0);
        let answered = HashMap::from([(a.id.clone(), SPACE_FREE)]);
        let mut outcomes = Vec::new();
        store
            .relieve_spaces(false, &answered, &mut Gone::default(), &mut |o| {
                outcomes.push(o)
            })
            .unwrap();
        assert!(
            matches!(&outcomes[..], [s, p, ..]
                if is_slow_place(s, &a) && pressure_on(p, &x, "to free space on a")),
            "{outcomes:?}"
        );
        assert!(!x_path.exists());
        assert!(usage::slow_age(store.root(), &a.id, now).is_some());
        assert_eq!(store.used_limit(&a.id, now), USED_LIMIT);
        // The usual limit running out is not noted.
        let other = space(&f, "b", None);
        f.store.slow.lock().unwrap().insert(other.id.clone(), 0);
        assert!(f.store.used(Some(&other), now).is_err());
        assert!(usage::slow_age(store.root(), &other.id, now).is_none());
    }

    /// A space that stops answering partway is skipped, which does not fail
    /// the run.
    #[test]
    fn a_space_that_stops_answering_is_unavailable() {
        let f = fixture();
        let (a, _) = over_its_limit(&f);
        let answered = HashMap::from([(a.id.clone(), SPACE_FREE)]);
        fs::write(a.path.join(".sublet-space"), "0123456789abcdef\n").unwrap();
        let mut outcomes = Vec::new();
        f.store
            .relieve_spaces(false, &answered, &mut Gone::default(), &mut |o| {
                outcomes.push(o)
            })
            .unwrap();
        assert!(
            matches!(&outcomes[..], [Outcome::Unavailable(m)]
                if m.starts_with("storage space a is not available")),
            "{outcomes:?}"
        );
    }

    #[test]
    fn a_space_below_its_floor_takes_no_new_folders_and_is_cleaned() {
        let f = fixture();
        let a = space(&f, "a", None);
        let (old, old_path) = filled(&f, "old", 2_000_000);
        assert_eq!(old_path.parent().unwrap(), a.leases());
        skip(&f, QUIET + 100);
        let (_, recent_path) = filled(&f, "recent", 2_000_000);
        below_its_floor(&f, "a");
        let cwd = f.base.join("two");
        let leased = f
            .store
            .lease_as(&cwd, None, None, None, None, None)
            .unwrap();
        assert_eq!(leased.path.parent().unwrap(), f.store.leases());
        assert!(
            matches!(&leased.skipped[..], [s] if s.starts_with("storage space a is below its floor of")),
            "{:?}",
            leased.skipped
        );
        let mut outcomes = Vec::new();
        f.store
            .reap(true, &mut GitHub::with(None), |o| outcomes.push(o))
            .unwrap();
        let found: Vec<_> = outcomes.iter().filter(|o| is_pressure(o)).collect();
        assert!(
            matches!(&found[..], [x] if pressure_on(x, &old, "to free space on a")),
            "{outcomes:?}"
        );
        assert!(old_path.exists());
        let outcomes = f.reap();
        assert!(
            matches!(&outcomes[..], [x, Outcome::LowSpace(m)]
                if pressure_on(x, &old, "to free space on a")
                    && m.starts_with("storage space a has")
                    && m.contains("that Sublet keeps free")),
            "{outcomes:?}"
        );
        assert!(!old_path.exists() && recent_path.exists());
    }

    #[test]
    fn a_disconnected_space_is_skipped_and_the_internal_disk_is_cleaned() {
        let f = fixture();
        let (a, leases) = over_its_limit(&f);
        unplug(&a);
        let (x, x_path) = filled(&f, "x", 2_000_000);
        assert_eq!(x_path.parent().unwrap(), f.store.leases());
        skip(&f, QUIET + 100);
        let free = 10_000_000_000;
        f.store.free.store(free, Ordering::Relaxed);
        set_floor(&f, Some(free + 1_000_000));
        let outcomes = f.reap();
        plug(&a);
        assert!(
            matches!(&outcomes[..], [y, Outcome::Unavailable(_)]
                if pressure_on(y, &x, "to free space on the internal disk")),
            "{outcomes:?}"
        );
        assert!(!x_path.exists());
        assert!(leases.iter().all(|(_, path)| path.exists()));
    }

    /// Makes every access to `space` that `pending::guard` runs stall, and
    /// counts them.
    fn stall(space: &Space) {
        let mut stalls = pending::STALLS.lock().unwrap();
        stalls
            .get_or_insert_with(HashMap::new)
            .insert(space.id.clone(), 0);
    }

    /// How many accesses to `space` stalled, and stops stalling them.
    fn stalls(space: &Space, stop: bool) -> usize {
        let mut stalls = pending::STALLS.lock().unwrap();
        let stalls = stalls.get_or_insert_with(HashMap::new);
        match stop {
            true => stalls.remove(&space.id).unwrap_or(0),
            false => stalls.get(&space.id).copied().unwrap_or(0),
        }
    }

    fn waits(outcomes: &[Outcome]) -> Vec<String> {
        outcomes
            .iter()
            .filter_map(|outcome| match outcome {
                Outcome::Unavailable(why) if why.contains(pending::WAITING) => Some(why.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_scheduled_run_asks_a_stalled_space_only_once() {
        asks_a_stalled_space_only_once(None);
    }

    #[test]
    fn a_scheduled_run_asks_a_stalled_space_with_a_limit_only_once() {
        // A limit adds the disk's usage and the folders' sizes.
        asks_a_stalled_space_only_once(Some(1_000_000_000_000_000));
    }

    fn asks_a_stalled_space_only_once(limit: Option<u64>) {
        let f = fixture();
        let a = space(&f, "a", limit);
        let (_, one) = f.lease("one");
        let (_, two) = f.lease("two");
        assert_eq!(one.parent().unwrap(), a.leases());
        assert_eq!(two.parent().unwrap(), a.leases());
        stall(&a);
        let since = space::touches();
        let store = Store::at(f.store.root()).unwrap().for_reap(true);
        let outcomes = reap_on(&store, &mut GitHub::with(None));
        let first = waits(&outcomes);
        assert_eq!(first.len(), 1, "{outcomes:?}");
        assert!(first[0].starts_with("storage space a: macOS may be waiting"));
        assert!(first[0].contains("leaves it alone for 1h"), "{}", first[0]);
        // Nothing else in the run touches it: not the dashboard's sizes, and
        // not another reap.
        crate::scans::warm(&store, Duration::from_secs(5), Duration::from_secs(1)).unwrap();
        let again = reap_on(&store, &mut GitHub::with(None));
        assert_eq!(waits(&again), first, "the same text is logged only once");
        assert_eq!(stalls(&a, false), 1);
        let marker = pending::load(f.store.root()).remove(&a.id).unwrap();
        assert_eq!(marker.times, 1);
        // A later run within the wait does not touch it either.
        let later = Store::at(f.store.root()).unwrap().for_reap(true);
        let outcomes = reap_on(&later, &mut GitHub::with(None));
        assert_eq!(waits(&outcomes), first);
        assert_eq!(stalls(&a, false), 1);
        // Every access went through the guard, which stalled it.
        assert!(!space::was_touched(&a.path, since));
        // A run after the wait tries again. Another timeout doubles the wait,
        // which is logged again because its text changed.
        let earlier = pending::Pending {
            at: marker.at - pending::FIRST_WAIT,
            ..marker.clone()
        };
        save_marker(f.store.root(), &earlier);
        let retry = Store::at(f.store.root()).unwrap().for_reap(true);
        let outcomes = reap_on(&retry, &mut GitHub::with(None));
        let second = waits(&outcomes);
        assert_eq!(second.len(), 1, "{outcomes:?}");
        assert!(
            second[0].contains("leaves it alone for 2h"),
            "{}",
            second[0]
        );
        assert_ne!(second, first);
        assert_eq!(stalls(&a, true), 2);
        // A run after that wait, with a disk that answers, clears the marker.
        let marker = pending::load(f.store.root()).remove(&a.id).unwrap();
        let earlier = pending::Pending {
            at: marker.at - marker.wait(),
            ..marker
        };
        save_marker(f.store.root(), &earlier);
        let answers = Store::at(f.store.root()).unwrap().for_reap(true);
        let outcomes = reap_on(&answers, &mut GitHub::with(None));
        assert!(waits(&outcomes).is_empty(), "{outcomes:?}");
        assert!(pending::load(f.store.root()).is_empty());
        pending::stop_watching(&a.id);
    }

    #[test]
    fn a_scheduled_run_holds_a_space_whose_check_never_ends() {
        // No test hook: the check really times out and stays behind.
        let f = fixture();
        let a = space(&f, "a", None);
        f.lease("one");
        space::hang(&a.path, true);
        space::TEST_LIMIT.with(|limit| limit.set(Some(Duration::from_millis(50))));
        pending::TEST_GRACE.with(|grace| grace.set(Some(Duration::from_millis(50))));
        let store = Store::at(f.store.root()).unwrap().for_reap(true);
        let outcomes = reap_on(&store, &mut GitHub::with(None));
        space::TEST_LIMIT.with(|limit| limit.set(None));
        pending::TEST_GRACE.with(|grace| grace.set(None));
        space::hang(&a.path, false);
        let held = waits(&outcomes);
        assert_eq!(held.len(), 1, "{outcomes:?}");
        assert!(held[0].starts_with("storage space a: macOS may be waiting"));
        let marker = pending::load(f.store.root()).remove(&a.id).unwrap();
        assert_eq!(marker.times, 1);
        pending::stop_watching(&a.id);
    }

    /// Replaces a space's marker.
    fn save_marker(root: &Path, marker: &pending::Pending) {
        pending::clear(root, &marker.space).unwrap();
        for _ in 0..marker.times {
            pending::record_timeout(root, &marker.space, marker.program.clone(), marker.at)
                .unwrap();
        }
    }

    #[test]
    fn a_held_space_is_not_touched() {
        held_space_is_not_touched(None);
    }

    #[test]
    fn a_held_space_with_a_limit_is_not_touched() {
        held_space_is_not_touched(Some(1_000_000_000_000_000));
    }

    fn held_space_is_not_touched(limit: Option<u64>) {
        let f = fixture();
        let a = space(&f, "a", limit);
        let (lease, _) = f.lease("one");
        let program = pending::Program::current().unwrap();
        pending::record_timeout(f.store.root(), &a.id, program, scan::now()).unwrap();
        // Any access would find the disk away instead.
        unplug(&a);
        stall(&a);
        let since = space::touches();
        let store = Store::at(f.store.root()).unwrap().for_reap(true);
        let outcomes = reap_on(&store, &mut GitHub::with(None));
        let held = waits(&outcomes);
        assert_eq!(held.len(), 1, "{outcomes:?}");
        assert!(!held[0].contains("not connected"), "{}", held[0]);
        crate::scans::warm(&store, Duration::from_secs(5), Duration::from_secs(1)).unwrap();
        assert!(store.verify(&lease).is_err());
        assert_eq!(stalls(&a, true), 0);
        assert!(!space::was_touched(&a.path, since));
        // A command that someone runs is not held, and failing keeps the
        // marker. Working keeps it too, on purpose: it says nothing about
        // what macOS lets the scheduled job do, as `pending` explains.
        pending::stop_watching(&a.id);
        let error = f.store.verify(&lease).unwrap_err();
        assert!(format!("{error:#}").contains("not connected"), "{error:#}");
        assert_eq!(pending::load(f.store.root()).len(), 1);
        plug(&a);
        f.store.verify(&lease).unwrap();
        assert_eq!(pending::load(f.store.root()).len(), 1);
    }
}
