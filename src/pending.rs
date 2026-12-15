//! Storage spaces that scheduled cleanup leaves alone for a while, because
//! macOS may be waiting for someone to allow sublet to use them.
//!
//! When a launchd job first touches an external disk, macOS can show a
//! privacy prompt and hold the access until someone answers. Nobody answers
//! a job at night, and each held access keeps one of the few threads that
//! macOS uses to approve sandbox requests. Enough of them stop the whole
//! system. So after one access to a space times out, a scheduled run starts
//! no other access to it, and later runs wait before they try again: an
//! hour, then twice as long each time, up to a day.
//!
//! A timeout counts wherever the space is, because macOS gates more places
//! than sublet can name, such as cloud folders, other apps' data and network
//! disks. It counts only before an access to the space worked in this run,
//! because macOS asks once per program, and only when the access left behind
//! does not end soon after: a disk that is slow to wake up answers then,
//! while an access that macOS holds does not. An access that reads only a
//! path's details or a disk's free space, which macOS answers without
//! asking, can time out like any other, but working proves nothing.
//!
//! Only scheduled runs use this. A command that someone runs works under
//! their terminal's or agent's own permission, so it neither waits nor
//! clears a wait. Letting such a command end a wait when it works was
//! considered and left out on purpose: agents run `sublet lease` many times
//! an hour, so each lease would end the wait, and the job would make another
//! held access every 15 minutes, which is what this module prevents. Only
//! the job's own working access, or `sublet service install`, ends a wait.

use crate::{access, duration, run, scan, space::Space, store::write_atomic};
use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap, HashSet},
    env, fmt,
    fs::{self, File as LockFile, OpenOptions},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
    sync::{Condvar, Mutex},
    time::{Duration, Instant},
};

const FILE: &str = "pending-access.json";
/// Held while the file is read and written again, so that no change is lost.
const LOCK: &str = "pending-access.lock";
const VERSION: u32 = 1;
/// The wait after the first timeout.
pub const FIRST_WAIT: u64 = 3600;
/// The longest wait.
pub const MOST_WAIT: u64 = 86_400;
/// Starts the text of every report of a wait, so that `service status` can
/// tell it apart.
pub const WAITING: &str = "macOS may be waiting for you to allow sublet";

/// The sublet program that timed out. An upgrade is a new program, which
/// macOS asks about again, so its wait starts over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Program {
    /// Resolved, so that a Homebrew install shows its Cellar path.
    pub path: PathBuf,
    pub dev: u64,
    pub ino: u64,
    pub mtime: i64,
}

impl Program {
    /// The program this process runs.
    pub fn current() -> Option<Self> {
        let path = env::current_exe().ok()?.canonicalize().ok()?;
        Self::at(&path)
    }

    /// The program at `path`, which should be resolved already.
    pub fn at(path: &Path) -> Option<Self> {
        let meta = fs::metadata(path).ok()?;
        Some(Self {
            path: path.to_path_buf(),
            dev: meta.dev(),
            ino: meta.ino(),
            mtime: meta.mtime(),
        })
    }

    /// A program that sublet could not tell apart. Its marker holds for
    /// every program, so that a run that cannot find its own file still
    /// waits rather than make another held access.
    fn unknown() -> Self {
        Self {
            path: env::current_exe().unwrap_or_else(|_| "sublet".into()),
            dev: 0,
            ino: 0,
            mtime: 0,
        }
    }

    pub fn is_unknown(&self) -> bool {
        (self.dev, self.ino, self.mtime) == (0, 0, 0)
    }

    fn same(&self, other: &Program) -> bool {
        self == other || (self.is_unknown() && other.is_unknown())
    }
}

/// A space whose access timed out in a scheduled run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pending {
    pub space: String,
    /// When the last access timed out.
    pub at: u64,
    /// Timeouts in a row with this program.
    pub times: u32,
    pub program: Program,
}

impl Pending {
    /// How long scheduled runs leave the space alone after `at`.
    pub fn wait(&self) -> u64 {
        let doublings = self.times.saturating_sub(1).min(16);
        FIRST_WAIT.saturating_mul(1 << doublings).min(MOST_WAIT)
    }

    /// When a scheduled run may try the space again.
    pub fn until(&self) -> u64 {
        self.at.saturating_add(self.wait())
    }

    /// Whether a scheduled run with `program` leaves the space alone at `now`.
    pub fn holds(&self, program: Option<&Program>, now: u64) -> bool {
        // A marker from a clock that was ahead must not hold for longer.
        self.is_for(program) && now < self.until() && self.at <= now.saturating_add(MOST_WAIT)
    }

    /// Whether the marker is about `program`, or about every program. A
    /// marker of another program is not: macOS asks about the new one anew.
    pub fn is_for(&self, program: Option<&Program>) -> bool {
        self.program.is_unknown() || program == Some(&self.program)
    }

    /// The marker after another timeout at `now` with `program`.
    fn next(old: Option<&Pending>, space: &str, program: Program, now: u64) -> Pending {
        let times = match old {
            Some(old) if old.program.same(&program) => old.times.saturating_add(1),
            _ => 1,
        };
        Pending {
            space: space.into(),
            at: now,
            times,
            program,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    version: u32,
    /// By space ID.
    spaces: BTreeMap<String, Pending>,
}

/// The markers, by space ID. A file that cannot be read has none.
pub fn load(root: &Path) -> BTreeMap<String, Pending> {
    fs::read(root.join(FILE))
        .ok()
        .and_then(|text| serde_json::from_slice::<File>(&text).ok())
        .filter(|file| file.version == VERSION)
        .map(|file| file.spaces)
        .unwrap_or_default()
}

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

/// Changes the markers under the lock. Returns what `edit` returns.
fn change<T>(root: &Path, edit: impl FnOnce(&mut BTreeMap<String, Pending>) -> T) -> Result<T> {
    let _lock = lock(root)?;
    let mut spaces = load(root);
    let before = spaces.clone();
    let result = edit(&mut spaces);
    if spaces != before {
        let file = File {
            version: VERSION,
            spaces,
        };
        write_atomic(&root.join(FILE), &serde_json::to_vec_pretty(&file)?, 0o600)
            .with_context(|| format!("write {FILE}"))?;
    }
    Ok(result)
}

/// Notes another timeout on a space, and returns its marker.
pub fn record_timeout(root: &Path, space: &str, program: Program, now: u64) -> Result<Pending> {
    change(root, |spaces| {
        let next = Pending::next(spaces.get(space), space, program, now);
        spaces.insert(space.into(), next.clone());
        next
    })
}

/// Forgets a space's marker, after an access to it worked.
pub fn clear(root: &Path, space: &str) -> Result<()> {
    change(root, |spaces| {
        spaces.remove(space);
    })
}

/// Forgets the markers of spaces that are not in `spaces`, such as ones
/// that were removed.
fn forget_others(root: &Path, spaces: &[Space]) -> Result<()> {
    if !root.join(FILE).exists() {
        return Ok(());
    }
    let ids: HashSet<&str> = spaces.iter().map(|space| space.id.as_str()).collect();
    change(root, |markers| {
        markers.retain(|id, _| ids.contains(id.as_str()));
    })
}

/// Forgets every marker, such as when the person installs the job again.
pub fn clear_all(root: &Path) -> Result<()> {
    if !root.join(FILE).exists() {
        return Ok(());
    }
    change(root, BTreeMap::clear)
}

/// What a scheduled run says about a space that it leaves alone.
pub fn describe(name: &str, path: &Path, pending: &Pending) -> String {
    format!(
        "storage space {name}: {}. Scheduled cleanup leaves it alone for {} after each time \
         this happens, then tries again",
        access::waiting(path, &pending.program.path),
        duration::format(pending.wait()),
    )
}

/// An access that a scheduled run did not start, or that timed out, because
/// macOS may be waiting for an answer.
#[derive(Debug)]
pub struct Waiting(String);

impl fmt::Display for Waiting {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Waiting {}

/// Whether `error` comes from a space that a scheduled run leaves alone.
pub fn is_waiting(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<Waiting>())
}

/// A space that this process watches.
struct Watched {
    root: PathBuf,
    name: String,
    path: PathBuf,
    program: Option<Program>,
    state: State,
    /// Added to the report of a hold, such as when the marker could not be
    /// saved.
    note: Option<String>,
}

impl Watched {
    fn report(&self, pending: &Pending) -> String {
        let report = describe(&self.name, &self.path, pending);
        match &self.note {
            Some(note) => format!("{report}. {note}"),
            None => report,
        }
    }
}

enum State {
    /// Accesses start. `marked` is set while the file has a marker for the
    /// space, which a working access clears. Until one access worked
    /// (`proven`), only one runs at a time (`busy`), so that a run makes at
    /// most one held access, even from several threads.
    Open {
        marked: bool,
        proven: bool,
        busy: bool,
    },
    /// No access starts.
    Held(Pending),
}

/// The spaces that a scheduled run watches, by ID. A space that is not here
/// is used as before.
static WATCHED: Mutex<Option<HashMap<String, Watched>>> = Mutex::new(None);
/// Wakes accesses that wait for another one to end.
static ENDED: Condvar = Condvar::new();

thread_local! {
    /// The spaces whose access this thread runs now. An access within one
    /// is part of it.
    static INSIDE: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// How long the access left behind may still take, and count as a slow
/// disk rather than one that macOS holds.
const GRACE: Duration = crate::space::LIMIT;

#[cfg(test)]
thread_local! {
    /// Replaces `GRACE` for accesses that this thread guards, in tests.
    pub static TEST_GRACE: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
}

fn grace() -> Duration {
    #[cfg(test)]
    if let Some(grace) = TEST_GRACE.with(std::cell::Cell::get) {
        return grace;
    }
    GRACE
}
/// How long an access waits for another one to the same space to end.
const OTHERS: Duration = Duration::from_secs(600);

type All = Option<HashMap<String, Watched>>;

fn watched() -> std::sync::MutexGuard<'static, All> {
    WATCHED.lock().unwrap_or_else(|e| e.into_inner())
}

/// Starts watching `spaces` of the store at `root`, for a scheduled run at
/// `now`. A space whose marker still holds gets no access in this process.
/// `spaces` is every space there is, so markers of other spaces are
/// dropped.
pub fn watch(root: &Path, spaces: &[Space], now: u64) {
    watch_as(root, spaces, Program::current(), now);
}

fn watch_as(root: &Path, spaces: &[Space], program: Option<Program>, now: u64) {
    if let Err(e) = forget_others(root, spaces) {
        warn!("sublet: {e:#}");
    }
    let markers = load(root);
    let mut all = watched();
    let all = all.get_or_insert_with(HashMap::new);
    for space in spaces {
        let marker = markers.get(&space.id);
        let state = match marker {
            Some(marker) if marker.holds(program.as_ref(), now) => State::Held(marker.clone()),
            _ => State::Open {
                marked: marker.is_some(),
                proven: false,
                busy: false,
            },
        };
        all.insert(
            space.id.clone(),
            Watched {
                root: root.to_path_buf(),
                name: space.name.clone(),
                path: space.path.clone(),
                program: program.clone(),
                state,
                note: None,
            },
        );
    }
}

/// The report of a held space, if this process holds it.
#[cfg(test)]
fn held(space: &str) -> Option<String> {
    let all = watched();
    let watched = all.as_ref()?.get(space)?;
    match &watched.state {
        State::Held(pending) => Some(watched.report(pending)),
        State::Open { .. } => None,
    }
}

/// Spaces that `guard` made stall, and how often each was tried, in tests.
#[cfg(test)]
pub static STALLS: Mutex<Option<HashMap<String, usize>>> = Mutex::new(None);

/// How an access to a watched space may start.
enum Start {
    Unwatched,
    Held(String),
    /// It runs. `only` is set when it is the only one, until an access
    /// worked, and `proven` once one did.
    Go {
        only: bool,
        proven: bool,
    },
    /// Another access did not end in time.
    Blocked(String),
}

fn start(space: &str) -> Start {
    let deadline = Instant::now() + OTHERS;
    let mut all = watched();
    loop {
        let Some(watched) = all.as_mut().and_then(|all| all.get_mut(space)) else {
            return Start::Unwatched;
        };
        let (proven, busy) = match &mut watched.state {
            State::Held(pending) => {
                let pending = pending.clone();
                return Start::Held(watched.report(&pending));
            }
            State::Open { proven, busy, .. } => (*proven, busy),
        };
        if proven {
            return Start::Go {
                only: false,
                proven,
            };
        }
        if !*busy {
            *busy = true;
            return Start::Go { only: true, proven };
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Start::Blocked(watched.name.clone());
        }
        all = ENDED
            .wait_timeout(all, left)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}

/// Ends an access that `start` let run.
struct Turn<'a> {
    space: &'a str,
    only: bool,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        INSIDE.with(|inside| inside.borrow_mut().retain(|id| id != self.space));
        if !self.only {
            return;
        }
        let mut all = watched();
        if let Some(Watched {
            state: State::Open { busy, .. },
            ..
        }) = all.as_mut().and_then(|all| all.get_mut(self.space))
        {
            *busy = false;
        }
        drop(all);
        ENDED.notify_all();
    }
}

/// Runs `work`, an access to the space with ID `space`. In a scheduled run,
/// a held space gets no access, and a timeout where macOS may be waiting for
/// an answer holds the space for the rest of the run and for the wait after
/// it. A working access shows that the job may use the space, and clears
/// its marker.
pub fn guard<T>(space: &str, work: impl FnOnce() -> Result<T>) -> Result<T> {
    guard_as(space, work, true)
}

/// Runs `work`, an access that reads only a path's details or the free space
/// of its disk, as `guard` does. macOS answers these without asking, so one
/// that works does not show that the job may use the space, and keeps its
/// marker. One that times out is a timeout like any other.
pub fn guard_light<T>(space: &str, work: impl FnOnce() -> Result<T>) -> Result<T> {
    guard_as(space, work, false)
}

fn guard_as<T>(space: &str, work: impl FnOnce() -> Result<T>, proves: bool) -> Result<T> {
    if INSIDE.with(|inside| inside.borrow().iter().any(|id| id == space)) {
        return work();
    }
    let (only, proven) = match start(space) {
        Start::Unwatched => return work(),
        Start::Held(report) => return Err(Waiting(report).into()),
        Start::Blocked(name) => {
            return Err(anyhow!(run::STALLED)).with_context(|| {
                format!("storage space {name} is not available: another access to it did not end")
            });
        }
        Start::Go { only, proven } => (only, proven),
    };
    INSIDE.with(|inside| inside.borrow_mut().push(space.into()));
    let _turn = Turn { space, only };
    let result = attempt(space, work);
    let stalled = match &result {
        Err(e) => format!("{e:#}").contains(run::STALLED) && !scan::is_too_slow(e),
        Ok(_) => false,
    };
    // Once an access worked, macOS has let this process in, so a later
    // timeout is a slow disk or a big folder, not a prompt.
    let waits = stalled && !proven && is_held(&result);
    finish(space, result, waits, proves)
}

/// Runs `work`, or in tests stalls it as `STALLS` says.
fn attempt<T>(space: &str, work: impl FnOnce() -> Result<T>) -> Result<T> {
    #[cfg(test)]
    {
        let mut stalls = STALLS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tries) = stalls.as_mut().and_then(|stalls| stalls.get_mut(space)) {
            *tries += 1;
            return Err(anyhow!(run::STALLED));
        }
    }
    let _ = space;
    work()
}

/// Whether an access that timed out may be one that macOS holds for a
/// prompt: the work left behind does not end soon after. A timeout that
/// left no work behind counts as held.
fn is_held<T>(result: &Result<T>) -> bool {
    let left = result.as_ref().err().and_then(|e| {
        e.chain()
            .find_map(|cause| cause.downcast_ref::<run::Stalled>())
    });
    // A slow disk answers soon after. This waits once per space and run.
    !left.is_some_and(|left| left.ends_within(grace()))
}

fn finish<T>(space: &str, result: Result<T>, waits: bool, proves: bool) -> Result<T> {
    let mut all = watched();
    let Some(watched) = all.as_mut().and_then(|all| all.get_mut(space)) else {
        return result;
    };
    if waits {
        let marker = match &watched.state {
            // Another access held it meanwhile.
            State::Held(pending) => pending.clone(),
            State::Open { .. } => {
                let (marker, note) = hold(&watched.root, space, watched.program.clone());
                watched.note = note;
                watched.state = State::Held(marker.clone());
                marker
            }
        };
        return Err(Waiting(watched.report(&marker)).into());
    }
    let root = watched.root.clone();
    if let (State::Open { marked, proven, .. }, true) =
        (&mut watched.state, proves && result.is_ok())
    {
        *proven = true;
        if *marked {
            match clear(&root, space) {
                Ok(()) => *marked = false,
                Err(e) => warn!("sublet: {e:#}"),
            }
        }
    }
    result
}

/// Saves another timeout of a space. Returns its marker, and a note when
/// the marker could not be saved, so that the run reports it.
fn hold(root: &Path, space: &str, program: Option<Program>) -> (Pending, Option<String>) {
    let now = scan::now();
    let program = program.unwrap_or_else(Program::unknown);
    match record_timeout(root, space, program.clone(), now) {
        Ok(marker) => (marker, None),
        Err(e) => {
            warn!("sublet: {e:#}");
            let note = format!(
                "Sublet could not save this wait ({e:#}), so its next run may try the space again"
            );
            (Pending::next(None, space, program, now), Some(note))
        }
    }
}

#[cfg(test)]
pub fn stop_watching(space: &str) {
    if let Some(all) = watched().as_mut() {
        all.remove(space);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn program(ino: u64) -> Program {
        Program {
            path: "/opt/homebrew/Cellar/sublet/1.0.0/bin/sublet".into(),
            dev: 1,
            ino,
            mtime: 2,
        }
    }

    /// A space on an external disk, where macOS may hold an access. Tests
    /// here never touch it.
    fn space(_dir: &Path, id: &str) -> Space {
        Space {
            id: id.into(),
            name: "ssd".into(),
            path: Path::new("/Volumes/sublet-pending-test").join(id),
            limit: None,
            max: None,
            min_free: None,
        }
    }

    #[test]
    fn the_wait_doubles_up_to_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut waits = Vec::new();
        for _ in 0..8 {
            let marker = record_timeout(root, "a", program(1), 100).unwrap();
            waits.push(marker.wait() / 3600);
        }
        assert_eq!(waits, [1, 2, 4, 8, 16, 24, 24, 24]);
        let marker = &load(root)["a"];
        assert_eq!((marker.times, marker.until()), (8, 100 + 86_400));
        // Many more timeouts do not overflow.
        let many = Pending {
            times: u32::MAX,
            ..marker.clone()
        };
        assert_eq!(many.wait(), MOST_WAIT);
    }

    #[test]
    fn a_new_program_starts_over() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        record_timeout(root, "a", program(1), 100).unwrap();
        let second = record_timeout(root, "a", program(1), 200).unwrap();
        assert_eq!(second.times, 2);
        // Held for the old program only.
        assert!(second.holds(Some(&program(1)), 300));
        assert!(!second.holds(Some(&program(9)), 300));
        assert!(!second.holds(None, 300));
        // The clock was days ahead when it was written.
        let ahead = record_timeout(root, "b", program(1), 10 * MOST_WAIT).unwrap();
        assert!(!ahead.holds(Some(&program(1)), 300));
        assert!(!second.holds(Some(&program(1)), second.until()));
        let upgraded = record_timeout(root, "a", program(9), 300).unwrap();
        assert_eq!((upgraded.times, upgraded.wait()), (1, FIRST_WAIT));
    }

    #[test]
    fn clearing_forgets_markers() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        clear_all(root).unwrap();
        assert!(!root.join(FILE).exists());
        record_timeout(root, "a", program(1), 100).unwrap();
        record_timeout(root, "b", program(1), 100).unwrap();
        clear(root, "a").unwrap();
        assert_eq!(load(root).keys().collect::<Vec<_>>(), ["b"]);
        clear_all(root).unwrap();
        assert!(load(root).is_empty());
        // A bad file has no markers, and is replaced.
        fs::write(root.join(FILE), "{").unwrap();
        assert!(load(root).is_empty());
        record_timeout(root, "a", program(1), 100).unwrap();
        assert_eq!(load(root).len(), 1);
    }

    #[test]
    fn a_timeout_holds_the_space_and_success_clears_it() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let id = "pending-test-1";
        let spaces = [space(root, id)];
        watch_as(root, &spaces, Some(program(1)), 1000);
        // Work runs, and a light access that works changes nothing.
        assert_eq!(guard_light(id, || Ok(1)).unwrap(), 1);
        assert!(load(root).is_empty());
        // A timeout becomes a report of a wait, and holds the space.
        let error = guard(id, || -> Result<()> { anyhow::bail!(run::STALLED) }).unwrap_err();
        assert!(is_waiting(&error), "{error:#}");
        let text = format!("{error:#}");
        assert!(
            text.starts_with(&format!("storage space ssd: {WAITING}")),
            "{text}"
        );
        assert!(text.contains("Full Disk Access"), "{text}");
        assert!(
            text.contains("/opt/homebrew/Cellar/sublet/1.0.0/bin/sublet"),
            "{text}"
        );
        assert!(text.contains("leaves it alone for 1h"), "{text}");
        assert_eq!(load(root)[id].times, 1);
        // No later access starts in this process.
        let mut started = false;
        let error = guard(id, || {
            started = true;
            Ok(())
        })
        .unwrap_err();
        assert!(!started && is_waiting(&error));
        assert!(held(id).is_some());
        // Another error is not a wait.
        let other = "pending-test-2";
        // Every space is watched, or the other markers are dropped.
        let both = [space(root, id), space(root, other)];
        watch_as(root, &both, Some(program(1)), 1000);
        let error = guard(other, || -> Result<()> { anyhow::bail!("not connected") });
        assert!(!is_waiting(&error.unwrap_err()));
        assert!(!load(root).contains_key(other));
        // A later run within the wait holds it from the start.
        let now = load(root)[id].at;
        watch_as(root, &spaces, Some(program(1)), now + 60);
        assert!(guard(id, || Ok(())).is_err());
        // After the wait, it is tried, and a working access clears it.
        watch_as(root, &spaces, Some(program(1)), now + FIRST_WAIT);
        guard(id, || Ok(())).unwrap();
        assert!(!load(root).contains_key(id));
        // A new program tries at once, and a timeout starts over at an hour.
        record_timeout(root, id, program(1), now).unwrap();
        record_timeout(root, id, program(1), now).unwrap();
        watch_as(root, &spaces, Some(program(2)), now + 60);
        let error = guard(id, || -> Result<()> { anyhow::bail!(run::STALLED) }).unwrap_err();
        assert!(format!("{error:#}").contains("alone for 1h"));
        assert_eq!(load(root)[id].times, 1);
        stop_watching(id);
        stop_watching(other);
        // A space that is not watched is used as before.
        let error = guard(id, || -> Result<()> { anyhow::bail!(run::STALLED) }).unwrap_err();
        assert!(!is_waiting(&error));
    }

    #[test]
    fn a_slow_walk_is_not_a_wait() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let id = "pending-test-3";
        watch_as(root, &[space(root, id)], Some(program(1)), 1000);
        let error = guard(id, || -> Result<()> {
            Err(anyhow::Error::new(scan::TooSlow::default()).context(run::STALLED))
        })
        .unwrap_err();
        assert!(!is_waiting(&error));
        assert!(load(root).is_empty());
        stop_watching(id);
    }

    #[test]
    fn a_timeout_anywhere_waits() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let id = "pending-test-4";
        // Not a place that sublet knows macOS asks about, such as a network
        // disk or a cloud folder.
        let elsewhere = Space {
            path: "/srv/sublet".into(),
            ..space(root, id)
        };
        watch_as(root, &[elsewhere], Some(program(1)), 1000);
        let error = guard(id, || -> Result<()> { anyhow::bail!(run::STALLED) }).unwrap_err();
        let text = format!("{error:#}");
        assert!(is_waiting(&error), "{text}");
        assert!(text.contains("Full Disk Access"), "{text}");
        assert!(text.contains("may not be answering"), "{text}");
        assert_eq!(load(root)[id].times, 1);
        stop_watching(id);
    }

    #[test]
    fn a_timeout_after_an_access_worked_is_not_a_wait() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let id = "pending-test-11";
        watch_as(root, &[space(root, id)], Some(program(1)), 1000);
        // macOS let this process in, so a later timeout is a slow disk or a
        // big folder, such as a long delete.
        guard(id, || Ok(())).unwrap();
        let error = guard(id, || -> Result<()> { anyhow::bail!(run::STALLED) }).unwrap_err();
        assert!(!is_waiting(&error), "{error:#}");
        assert!(format!("{error:#}").contains(run::STALLED));
        assert!(load(root).is_empty());
        // The space is still used.
        guard(id, || Ok(())).unwrap();
        stop_watching(id);
    }

    #[test]
    fn a_light_access_proves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let id = "pending-test-12";
        record_timeout(root, id, program(1), 100).unwrap();
        // The wait is over, so the space is tried.
        watch_as(root, &[space(root, id)], Some(program(1)), 100 + FIRST_WAIT);
        // Free space, for one, works without macOS asking. It keeps the
        // marker, and a later timeout still holds the space.
        guard_light(id, || Ok(())).unwrap();
        assert_eq!(load(root)[id].times, 1);
        let error = guard(id, || -> Result<()> { anyhow::bail!(run::STALLED) }).unwrap_err();
        assert!(is_waiting(&error), "{error:#}");
        assert_eq!(load(root)[id].times, 2);
        assert!(format!("{error:#}").contains("alone for 2h"));
        stop_watching(id);
    }

    #[test]
    fn an_access_that_never_ends_holds_the_space() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let id = "pending-test-13";
        watch_as(root, &[space(root, id)], Some(program(1)), 1000);
        TEST_GRACE.with(|grace| grace.set(Some(Duration::from_millis(50))));
        let (answer, wait) = std::sync::mpsc::channel::<()>();
        let mut ran = 0;
        let error = guard(id, || {
            ran += 1;
            // As `Space::check` does, with context around the timeout.
            run::limited(Duration::from_millis(20), move || {
                let _ = wait.recv();
                Ok(())
            })
            .context("storage space ssd is not available")
        })
        .unwrap_err();
        TEST_GRACE.with(|grace| grace.set(None));
        assert!(is_waiting(&error), "{error:#}");
        assert_eq!(load(root)[id].times, 1);
        // No other access starts.
        assert!(guard(id, || -> Result<()> { unreachable!() }).is_err());
        assert_eq!(ran, 1);
        drop(answer);
        stop_watching(id);
    }

    #[test]
    fn a_disk_that_answers_late_is_slow_not_held() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let id = "pending-test-5";
        watch_as(root, &[space(root, id)], Some(program(1)), 1000);
        let error = guard(id, || {
            run::limited(Duration::from_millis(20), || {
                std::thread::sleep(Duration::from_millis(200));
                Ok(())
            })
        })
        .unwrap_err();
        assert!(!is_waiting(&error), "{error:#}");
        assert!(format!("{error:#}").contains(run::STALLED));
        assert!(load(root).is_empty());
        // The space is still used.
        guard(id, || Ok(())).unwrap();
        stop_watching(id);
    }

    #[test]
    fn threads_make_one_held_access_between_them() {
        use std::sync::{
            Arc, Barrier,
            atomic::{AtomicUsize, Ordering},
        };
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let id = "pending-test-6";
        watch_as(root, &[space(root, id)], Some(program(1)), 1000);
        let threads = 6;
        let ready = Arc::new(Barrier::new(threads));
        let started = Arc::new(AtomicUsize::new(0));
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let (ready, started) = (Arc::clone(&ready), Arc::clone(&started));
                std::thread::spawn(move || {
                    ready.wait();
                    guard(id, || -> Result<()> {
                        started.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(100));
                        anyhow::bail!(run::STALLED)
                    })
                    .unwrap_err()
                })
            })
            .collect();
        for handle in handles {
            let error = handle.join().unwrap();
            assert!(is_waiting(&error), "{error:#}");
        }
        assert_eq!(started.load(Ordering::SeqCst), 1);
        assert_eq!(load(root)[id].times, 1);
        stop_watching(id);
    }

    #[test]
    fn once_an_access_worked_others_run_together() {
        use std::sync::{
            Arc, Barrier,
            atomic::{AtomicUsize, Ordering},
        };
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let id = "pending-test-7";
        watch_as(root, &[space(root, id)], Some(program(1)), 1000);
        // An access within an access does not wait for itself.
        assert_eq!(guard(id, || guard(id, || Ok(1))).unwrap(), 1);
        let threads = 4;
        let together = Arc::new(Barrier::new(threads));
        let ran = Arc::new(AtomicUsize::new(0));
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let (together, ran) = (Arc::clone(&together), Arc::clone(&ran));
                std::thread::spawn(move || {
                    guard(id, || {
                        // Each waits for all the others, so this ends only
                        // when they run at the same time.
                        together.wait();
                        ran.fetch_add(1, Ordering::SeqCst);
                        Ok(())
                    })
                    .unwrap()
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(ran.load(Ordering::SeqCst), threads);
        stop_watching(id);
    }

    #[test]
    fn a_wait_holds_even_when_sublet_cannot_name_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let id = "pending-test-8";
        let spaces = [space(root, id)];
        watch_as(root, &spaces, None, 1000);
        let error = guard(id, || -> Result<()> { anyhow::bail!(run::STALLED) }).unwrap_err();
        assert!(is_waiting(&error));
        let marker = load(root)[id].clone();
        assert!(marker.program.is_unknown());
        // It holds for any program, and the next timeout doubles the wait.
        assert!(marker.holds(None, marker.at + 60));
        assert!(marker.holds(Some(&program(1)), marker.at + 60));
        assert!(!marker.holds(Some(&program(1)), marker.until()));
        let next = record_timeout(root, id, Program::unknown(), marker.at).unwrap();
        assert_eq!(next.times, 2);
        stop_watching(id);
    }

    #[test]
    fn a_wait_that_cannot_be_saved_says_so() {
        let dir = tempfile::tempdir().unwrap();
        // The sublet folder is missing, so nothing can be saved there.
        let root = dir.path().join("missing");
        let id = "pending-test-9";
        watch_as(&root, &[space(&root, id)], Some(program(1)), 1000);
        let error = guard(id, || -> Result<()> { anyhow::bail!(run::STALLED) }).unwrap_err();
        let text = format!("{error:#}");
        assert!(is_waiting(&error), "{text}");
        assert!(text.contains("Sublet could not save this wait"), "{text}");
        // It is still held for the rest of the run.
        assert!(guard(id, || Ok(())).is_err());
        stop_watching(id);
    }

    #[test]
    fn markers_of_removed_spaces_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        record_timeout(root, "pending-test-10", program(1), 100).unwrap();
        record_timeout(root, "gone", program(1), 100).unwrap();
        watch_as(
            root,
            &[space(root, "pending-test-10")],
            Some(program(1)),
            1000,
        );
        assert_eq!(load(root).keys().collect::<Vec<_>>(), ["pending-test-10"]);
        stop_watching("pending-test-10");
    }
}
