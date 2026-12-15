//! Run records: one file per run lease in `runs/`, next to a lock file that
//! the run's `sublet` process holds while it lives.
//!
//! Records and lock files are only created and removed under `runs.lock`.
//! It is separate from the store's `lock`, so a long cleanup never holds up a
//! run, and no process holds both at once. A run takes its own lock before it
//! writes its record, and removes the record before it lets go of the lock, so
//! a record never outlives its holder unseen.
//!
//! Every admission pass, and every cleanup, tidies the records whose holder
//! is gone: a waiting run keeps its place for a while, and a running run
//! counts as orphaned while its processes live, and is taken back once none
//! does.

use crate::{
    agent, clock,
    procs::Proc,
    store::{BadRecords, make_dir, make_id, write_brief},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub const DIR: &str = "runs";
const LOCK: &str = "runs.lock";
const VERSION: u32 = 1;
/// How long a place is kept after its `sublet` process stopped waiting, so
/// that an agent whose tool call was cut off can run the same command again
/// without going to the back.
pub const KEEP: u64 = 2 * 60;
/// How long a process waits for `runs.lock` before it gives up. It is held
/// for milliseconds, unless its holder was stopped, such as by Ctrl-Z.
pub const LOCK_LIMIT: Duration = Duration::from_secs(30);
/// How long a running run with no recorded command counts as orphaned once
/// its `sublet` process is gone. Its command may have started in the moment
/// before its pid was saved.
const STARTING: u64 = 10;

/// Where a run's size came from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Source {
    /// `--cpu` or `--memory`.
    Flags,
    /// `--size`.
    Size,
    /// The program's built-in size.
    BuiltIn,
    /// The host default.
    Default,
    /// A source from a later version, such as a measured size. Its name is
    /// kept when the record is rewritten.
    #[serde(untagged)]
    Later(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum State {
    /// On the waitlist.
    Waiting,
    /// Its command started.
    Running,
    /// Its `sublet` process stopped waiting. The place is kept for a while,
    /// and counts nothing.
    Kept,
}

/// A state from a later version is read as running, so a run that may hold
/// cores and memory is never left out of the count.
impl<'de> Deserialize<'de> for State {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(match String::deserialize(d)?.as_str() {
            "waiting" => State::Waiting,
            "kept" => State::Kept,
            _ => State::Running,
        })
    }
}

/// One run lease. Full arguments are not stored, because they can hold
/// tokens. Times are wall-clock seconds, because separate processes compare
/// them.
///
/// Fields and versions from a later sublet are read, not refused, so that
/// during an upgrade both versions see each other's runs in line and take
/// them back. Unknown fields are kept when a record is rewritten.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Run {
    version: u32,
    /// 16 random hex digits, which name its files.
    pub ticket: String,
    /// The same ID as a folder lease with this project and name.
    pub id: String,
    pub project: PathBuf,
    pub name: String,
    pub state: State,
    /// Its order on the waitlist. Lower goes first.
    pub seq: u64,
    /// When it first joined the waitlist, kept across kept places.
    pub joined: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started: Option<u64>,
    /// When its place was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept: Option<u64>,
    /// The program's file name, such as `cargo`.
    pub program: String,
    /// A hash of the program and its arguments.
    pub args: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    /// The cores and memory it asked for.
    pub cpu: u32,
    pub memory: u64,
    pub source: Source,
    /// The cores it got, once running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub granted: Option<u32>,
    /// The `sublet` process that holds its lock.
    pub sublet: Proc,
    /// The command, once started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<Proc>,
    /// The command's processes at the last sample.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sampled: Vec<Proc>,
    /// Its memory footprint at the last sample.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live: Option<u64>,
    /// Since when its processes used almost no processor time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_since: Option<u64>,
    /// Fields from a later version.
    #[serde(flatten)]
    later: serde_json::Map<String, serde_json::Value>,
}

/// What a new run asks for.
#[derive(Debug, Clone)]
pub struct Ask {
    pub project: PathBuf,
    pub name: String,
    pub program: String,
    pub args: String,
    pub agent: Option<String>,
    pub cpu: u32,
    pub memory: u64,
    pub source: Source,
}

impl Run {
    /// A waiting run of this process. `join` gives it a ticket.
    pub fn new(ask: Ask, seq: u64, now: u64) -> Result<Self> {
        Ok(Self {
            version: VERSION,
            ticket: String::new(),
            id: make_id(&ask.project, &ask.name),
            project: ask.project,
            name: ask.name,
            state: State::Waiting,
            seq,
            joined: now,
            started: None,
            kept: None,
            program: ask.program,
            args: ask.args,
            agent: ask.agent,
            cpu: ask.cpu,
            memory: ask.memory,
            source: ask.source,
            granted: None,
            sublet: Proc::current()?,
            command: None,
            sampled: Vec::new(),
            live: None,
            idle_since: None,
            later: serde_json::Map::new(),
        })
    }

    fn parse(ticket: &str, text: &[u8]) -> Result<Self> {
        let run: Self = serde_json::from_slice(text)
            .with_context(|| format!("unreadable record for run {ticket}"))?;
        let by_state = match run.state {
            State::Waiting => run.granted.is_none() && run.started.is_none(),
            State::Running => run.granted.is_some_and(|g| g > 0) && run.started.is_some(),
            State::Kept => run.kept.is_some() && run.started.is_none(),
        };
        ensure!(
            run.version >= 1
                && run.ticket == ticket
                && run.id == make_id(&run.project, &run.name)
                && is_program(&run.program)
                && is_hash(&run.args)
                && run.agent.as_deref().is_none_or(agent::is_valid)
                && run.cpu > 0
                && run.memory > 0
                && by_state,
            "the record for run {ticket} is not valid"
        );
        Ok(run)
    }
}

fn is_ticket(ticket: &str) -> bool {
    ticket.len() == 16 && is_hash(ticket)
}

fn is_hash(hash: &str) -> bool {
    !hash.is_empty()
        && hash.len() <= 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_program(name: &str) -> bool {
    !name.is_empty() && name.len() <= 255 && !name.contains('/') && !name.contains('\0')
}

/// A hash of a command, so that the same command can be recognized without
/// storing it.
pub fn hash_args<S: AsRef<OsStr>>(command: &[S]) -> String {
    let mut hash = Sha256::new();
    for arg in command {
        hash.update(arg.as_ref().as_encoded_bytes());
        hash.update([0]);
    }
    hash.finalize()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The next place at the back of the waitlist.
pub fn next_seq(runs: &[Run]) -> u64 {
    runs.iter().map(|run| run.seq + 1).max().unwrap_or(1)
}

/// The runs folder in a store.
pub struct Runs {
    dir: PathBuf,
    lock: PathBuf,
}

/// Shows that `runs.lock` is held. Dropping it unlocks.
pub struct Guard {
    _file: File,
}

/// A run's own lock. While its `sublet` process holds it, nobody takes the
/// run back.
#[derive(Debug)]
pub struct Holder {
    ticket: String,
    dir: PathBuf,
    file: File,
}

impl Runs {
    pub fn open(root: &Path) -> Result<Self> {
        let dir = root.join(DIR);
        make_dir(&dir)?;
        Ok(Self {
            dir,
            lock: root.join(LOCK),
        })
    }

    /// The folder of records, which waiting runs watch.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Takes `runs.lock`, waiting up to `LOCK_LIMIT` for it.
    pub fn lock(&self) -> Result<Guard> {
        self.try_lock(LOCK_LIMIT)?.ok_or_else(busy)
    }

    /// Takes `runs.lock` if it comes free within `limit`, so that a process
    /// stopped while it holds the lock, such as by Ctrl-Z, cannot hold up
    /// every other one for good.
    pub fn try_lock(&self, limit: Duration) -> Result<Option<Guard>> {
        self.lock_unless(limit, || false)
    }

    /// Takes `runs.lock` if it comes free within `limit`, giving up early
    /// once `stop` says so.
    ///
    /// A helper thread blocks in `flock`, so the kernel hands the lock over
    /// as soon as it is free. Trying again every few milliseconds instead
    /// let a process lose to busier ones for the whole limit when many runs
    /// checked at once. The caller still waits on a channel with a timeout,
    /// because a signal does not end a blocked `flock`. When the caller has
    /// given up, the thread's send fails and dropping the file releases the
    /// lock it took too late.
    pub fn lock_unless(&self, limit: Duration, stop: impl Fn() -> bool) -> Result<Option<Guard>> {
        let file = self.open_lock()?;
        match file.try_lock() {
            Ok(()) => return Ok(Some(Guard { _file: file })),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(e)) => {
                return Err(anyhow::Error::from(e).context(format!("lock {LOCK}")));
            }
        }
        let deadline = Instant::now() + limit;
        let (send, taken) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let result = file.lock().map(|()| file);
            // A failed send drops the file, which releases the lock.
            let _ = send.send(result);
        });
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || stop() {
                return Ok(None);
            }
            match taken.recv_timeout(left.min(Duration::from_millis(20))) {
                Ok(Ok(file)) => return Ok(Some(Guard { _file: file })),
                Ok(Err(e)) => return Err(anyhow::Error::from(e).context(format!("lock {LOCK}"))),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    bail!("lock {LOCK}: the waiting thread stopped")
                }
            }
        }
    }

    /// Takes `runs.lock` only if it is free now, and starts no thread to wait
    /// for it. The dashboard reads runs this way, so that a process stopped
    /// while it holds the lock never holds up drawing or leaves threads
    /// behind.
    pub fn lock_now(&self) -> Result<Option<Guard>> {
        let file = self.open_lock()?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Guard { _file: file })),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(e)) => {
                Err(anyhow::Error::from(e).context(format!("lock {LOCK}")))
            }
        }
    }

    fn open_lock(&self) -> Result<File> {
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&self.lock)
            .with_context(|| format!("open {LOCK}"))
    }

    fn record(&self, ticket: &str) -> PathBuf {
        self.dir.join(format!("{ticket}.json"))
    }

    fn lock_file(&self, ticket: &str) -> PathBuf {
        self.dir.join(format!("{ticket}.lock"))
    }

    /// Every run, with records that cannot be read listed apart. Those are
    /// kept, and the caller counts them while their lock is held.
    pub fn list(&self) -> Result<(Vec<Run>, BadRecords)> {
        let (mut runs, mut bad) = (Vec::new(), Vec::new());
        for entry in fs::read_dir(&self.dir).with_context(|| format!("read {DIR}"))? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            let Some(ticket) = name.strip_suffix(".json") else {
                continue;
            };
            if name.starts_with(".new-") {
                continue;
            }
            let loaded = match is_ticket(ticket) {
                true => fs::read(self.dir.join(&name))
                    .map_err(anyhow::Error::from)
                    .and_then(|text| Run::parse(ticket, &text)),
                false => Err(anyhow!("not a run record")),
            };
            match loaded {
                Ok(run) => runs.push(run),
                // Removed while the folder was read.
                Err(e) if is_missing(&e) => {}
                Err(e) => bad.push((name, e)),
            }
        }
        runs.sort_by_key(|run| run.seq);
        Ok((runs, bad))
    }

    /// Adds a run under a new ticket, which it holds until `end`.
    pub fn join(&self, _lock: &Guard, run: &mut Run) -> Result<Holder> {
        let (ticket, file) = loop {
            let ticket = new_ticket()?;
            // Opened close-on-exec, as Rust opens every file, so the command
            // and its children never hold it.
            let opened = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(self.lock_file(&ticket));
            match opened {
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                opened => break (ticket, opened.context("create a run's lock")?),
            }
        };
        let holder = Holder {
            ticket,
            dir: self.dir.clone(),
            file,
        };
        let locked = holder.file.try_lock().map_err(|e| match e {
            TryLockError::WouldBlock => anyhow!("a new run's lock is held already"),
            TryLockError::Error(e) => anyhow::Error::from(e).context("lock a run"),
        });
        run.ticket = holder.ticket.clone();
        if let Err(e) = locked.and_then(|()| holder.save(run)) {
            let _ = fs::remove_file(self.lock_file(&holder.ticket));
            return Err(e);
        }
        Ok(holder)
    }

    /// Whether a run's `sublet` process still holds its lock. A lock that
    /// cannot be opened or tried, such as one that another user's `sublet`
    /// made, counts as held. That keeps its run counted and its files in
    /// place, instead of failing every run's pass.
    pub fn is_held(&self, _lock: &Guard, ticket: &str) -> bool {
        match File::open(self.lock_file(ticket)) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => false,
            Err(_) => true,
            Ok(file) => match file.try_lock() {
                Ok(()) => false,
                Err(TryLockError::WouldBlock | TryLockError::Error(_)) => true,
            },
        }
    }

    /// When a waiting run's `sublet` process last looked for room, from its
    /// lock file's time, which each pass sets. None if it cannot be read.
    fn last_seen(&self, ticket: &str) -> Option<u64> {
        let modified = fs::metadata(self.lock_file(ticket)).ok()?.modified().ok()?;
        let since = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
        Some(since.as_secs())
    }

    /// How many records that cannot be read are held by a live `sublet`.
    /// Those count at the default size, so a bad file cannot let in more
    /// than the Mac can take.
    pub fn count_held(&self, lock: &Guard, bad: &BadRecords) -> usize {
        let held = bad.iter().filter_map(|(name, _)| {
            name.strip_suffix(".json")
                .filter(|t| is_ticket(t))
                .filter(|ticket| self.is_held(lock, ticket))
        });
        held.count()
    }

    /// Removes a run whose lock nobody holds. Returns false, and changes
    /// nothing, while it is held.
    pub fn remove(&self, lock: &Guard, ticket: &str) -> Result<bool> {
        ensure!(is_ticket(ticket), "{ticket:?} is not a run ticket");
        if self.is_held(lock, ticket) {
            return Ok(false);
        }
        remove_files(&self.dir, ticket)?;
        Ok(true)
    }

    /// Takes a waiting or kept run off the waitlist. A waiting run's `sublet`
    /// process still holds its lock, so only the record goes. The next pass
    /// that process makes finds it gone, and it removes its own lock.
    pub fn withdraw(&self, lock: &Guard, ticket: &str) -> Result<()> {
        ensure!(is_ticket(ticket), "{ticket:?} is not a run ticket");
        if self.remove(lock, ticket)? {
            return Ok(());
        }
        let path = self.record(ticket);
        match fs::remove_file(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result.with_context(|| format!("remove {}", path.display())),
        }
    }

    /// Replaces the record of a run whose lock nobody holds.
    fn rewrite(&self, _lock: &Guard, run: &Run) -> Result<()> {
        write_brief(
            &self.record(&run.ticket),
            &serde_json::to_vec_pretty(run)?,
            0o600,
        )
    }

    /// Tidies the runs whose `sublet` process is gone. A waiting run keeps
    /// its place from when its process last looked for room, and a kept
    /// place is deleted after `KEEP`. A running run stays, orphaned, while
    /// its command or a process from its last sample lives with the same
    /// start time, and is taken back once none does. Returns the runs taken
    /// back, or that would be on a dry run.
    ///
    /// A file that cannot be changed is left for the next pass, so that one
    /// bad file never stops runs from starting.
    pub fn tidy(&self, lock: &Guard, now: u64, dry_run: bool) -> Result<Vec<Taken>> {
        let (runs, _) = self.list()?;
        let mut taken = Vec::new();
        for mut run in runs {
            if self.is_held(lock, &run.ticket) {
                continue;
            }
            match run.state {
                State::Waiting if !dry_run => {
                    // Its process may have died well before this pass, when
                    // no other run was waiting to notice.
                    let seen = self.last_seen(&run.ticket).unwrap_or(now);
                    run.state = State::Kept;
                    run.kept = Some(seen.min(now));
                    run.joined = run.joined.min(now);
                    let _ = self.rewrite(lock, &run);
                }
                State::Waiting => {}
                // A time in the future, after the clock moved back, is set to
                // now, so the place is not kept for longer.
                State::Kept => match run.kept {
                    Some(kept) if kept > now || run.joined > now => {
                        if !dry_run {
                            run.kept = Some(kept.min(now));
                            run.joined = run.joined.min(now);
                            let _ = self.rewrite(lock, &run);
                        }
                    }
                    Some(kept) if now - kept >= KEEP && !dry_run => {
                        let _ = remove_files(&self.dir, &run.ticket);
                    }
                    _ => {}
                },
                State::Running if run.is_orphaned(now) => {}
                State::Running => {
                    if !dry_run && remove_files(&self.dir, &run.ticket).is_err() {
                        continue;
                    }
                    taken.push(Taken {
                        program: run.program.clone(),
                        pid: run.command.unwrap_or(run.sublet).pid,
                    });
                }
            }
        }
        if !dry_run {
            self.remove_stray_locks(lock);
        }
        Ok(taken)
    }

    /// Removes lock files with no record, left by a `sublet` that died
    /// while it joined.
    fn remove_stray_locks(&self, lock: &Guard) {
        let Ok(entries) = fs::read_dir(&self.dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(ticket) = name.strip_suffix(".lock").filter(|t| is_ticket(t)) else {
                continue;
            };
            if !self.record(ticket).exists() && !self.is_held(lock, ticket) {
                let _ = remove_files(&self.dir, ticket);
            }
        }
    }

    /// Takes back a kept place with this ID and argument hash, if there is
    /// one. Returns its number and the time it first joined, so its wait
    /// counts from then.
    pub fn take_place(&self, lock: &Guard, id: &str, args: &str) -> Result<Option<(u64, u64)>> {
        let (runs, _) = self.list()?;
        let kept = runs
            .iter()
            .filter(|run| run.state == State::Kept && run.id == id && run.args == args);
        for run in kept {
            if self.remove(lock, &run.ticket)? {
                return Ok(Some((run.seq, run.joined)));
            }
        }
        Ok(None)
    }

    /// Notes runs taken back in `reap.log`, next to what cleanup logs.
    pub fn log_taken(&self, taken: &[Taken], now: u64) {
        if taken.is_empty() {
            return;
        }
        let Some(root) = self.dir.parent() else {
            return;
        };
        let opened = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(root.join("reap.log"));
        if let Ok(mut log) = opened {
            for run in taken {
                let _ = writeln!(log, "{} took back {}", clock::format(now), run.describe());
            }
        }
    }
}

/// A run taken back because its `sublet` process and its command are gone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Taken {
    pub program: String,
    /// The command's pid, or the `sublet` process's if the command never
    /// started.
    pub pid: i32,
}

impl Taken {
    /// Such as "a run whose sublet process stopped (cargo, pid 4321)".
    pub fn describe(&self) -> String {
        format!(
            "a run whose sublet process stopped ({}, pid {})",
            self.program, self.pid
        )
    }
}

/// How long a run must be idle before its cores count for other runs. A build
/// that waits for a download goes on sooner than this.
pub const IDLE: u64 = 2 * 60;

impl Run {
    /// Whether it did almost nothing for a while, such as a test that hangs.
    pub fn is_idle(&self, now: u64) -> bool {
        self.idle_since
            .is_some_and(|since| now.saturating_sub(since) >= IDLE)
    }

    /// The cores it holds now. An idle run holds one, so that a hung one does
    /// not stop every other run.
    pub fn cores(&self, now: u64) -> u32 {
        let granted = self.granted.unwrap_or(self.cpu);
        match self.is_idle(now) {
            true => granted.min(1),
            false => granted,
        }
    }

    /// Whether a running run whose `sublet` process is gone still has live
    /// processes. Only the user's own processes with the same start time
    /// count, so a reused pid never keeps a run.
    ///
    /// A run whose command was not recorded yet counts as orphaned for a few
    /// seconds after it started, because its `sublet` process may have died
    /// between starting the command and saving its pid.
    pub fn is_orphaned(&self, now: u64) -> bool {
        if self.state != State::Running {
            return false;
        }
        let starting = self.command.is_none()
            && self
                .started
                .is_some_and(|started| started <= now && now - started < STARTING);
        starting || self.command.iter().chain(&self.sampled).any(Proc::is_alive)
    }
}

impl Holder {
    #[cfg_attr(not(test), expect(dead_code, reason = "only tests need it so far"))]
    pub fn ticket(&self) -> &str {
        &self.ticket
    }

    /// Replaces the run's record in one step.
    pub fn save(&self, run: &Run) -> Result<()> {
        ensure!(run.ticket == self.ticket, "this run holds another ticket");
        let path = self.dir.join(format!("{}.json", self.ticket));
        write_brief(&path, &serde_json::to_vec_pretty(run)?, 0o600)
    }

    /// Notes that its `sublet` process is still looking for room, so that a
    /// place it leaves by dying is kept from about then. It sets the lock
    /// file's time, which wakes no waiting run, unlike a new record.
    pub fn touch(&self) {
        let _ = self.file.set_modified(std::time::SystemTime::now());
    }

    /// Ends the run: its record goes first, then its lock.
    pub fn end(self, _lock: &Guard) -> Result<()> {
        remove_files(&self.dir, &self.ticket)
    }

    /// Keeps the place of a run that stops waiting. It counts nothing, and
    /// is deleted after `KEEP` unless a run of the same command takes it
    /// back. Returns false, and writes nothing, when the run was taken off
    /// the waitlist, so it does not come back.
    pub fn keep(&self, _lock: &Guard, run: &mut Run, now: u64) -> Result<bool> {
        if !self.dir.join(format!("{}.json", self.ticket)).exists() {
            return Ok(false);
        }
        run.state = State::Kept;
        run.kept = Some(now);
        run.granted = None;
        run.started = None;
        run.joined = run.joined.min(now);
        self.save(run)?;
        Ok(true)
    }
}

/// Removes a run's record, then its lock file.
fn remove_files(dir: &Path, ticket: &str) -> Result<()> {
    for path in [
        dir.join(format!("{ticket}.json")),
        dir.join(format!("{ticket}.lock")),
    ] {
        match fs::remove_file(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            result => result.with_context(|| format!("remove {}", path.display()))?,
        }
    }
    Ok(())
}

/// The error for a `runs.lock` that stays busy.
pub fn busy() -> anyhow::Error {
    anyhow!("{LOCK} stayed busy. A sublet process that holds it may be stopped, such as by Ctrl-Z")
}

fn new_ticket() -> Result<String> {
    let mut bytes = [0; 8];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn is_missing(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<io::Error>()
        .is_some_and(|e| e.kind() == io::ErrorKind::NotFound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        merge::GitHub,
        store::{Outcome, Store},
    };
    use std::{process::Command, sync::Arc, thread};

    fn ask(name: &str) -> Ask {
        Ask {
            project: "/p/one".into(),
            name: name.into(),
            program: "cargo".into(),
            args: hash_args(&["cargo", "test"]),
            agent: Some("claude".into()),
            cpu: 6,
            memory: 9 << 30,
            source: Source::Flags,
        }
    }

    fn join(runs: &Runs, name: &str) -> (Run, Holder) {
        let lock = runs.lock().unwrap();
        let seq = next_seq(&runs.list().unwrap().0);
        let mut run = Run::new(ask(name), seq, 100).unwrap();
        let holder = runs.join(&lock, &mut run).unwrap();
        (run, holder)
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn the_lock_goes_to_a_waiter_and_a_late_one_is_let_go() {
        let dir = tempfile::tempdir().unwrap();
        let runs = Runs::open(dir.path()).unwrap();
        // Giving up while another process holds it.
        let held = runs.lock().unwrap();
        let start = Instant::now();
        assert!(runs.try_lock(Duration::from_millis(100)).unwrap().is_none());
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(
            runs.lock_unless(Duration::from_secs(30), || true)
                .unwrap()
                .is_none()
        );
        // The helper threads of those calls are still blocked in flock.
        // When the lock comes free, they must not keep it.
        drop(held);
        let deadline = Instant::now() + Duration::from_secs(30);
        let free = loop {
            if let Some(guard) = runs.try_lock(Duration::ZERO).unwrap() {
                break guard;
            }
            assert!(Instant::now() < deadline, "a late waiter kept the lock");
            thread::sleep(Duration::from_millis(10));
        };
        drop(free);
        // Many threads taking it in turn under contention all get it.
        let runs = Arc::new(runs);
        let workers: Vec<_> = (0..16)
            .map(|_| {
                let runs = Arc::clone(&runs);
                thread::spawn(move || {
                    for _ in 0..20 {
                        let guard = runs.try_lock(Duration::from_secs(30)).unwrap();
                        assert!(guard.is_some(), "starved");
                        thread::sleep(Duration::from_millis(2));
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
    }

    #[test]
    fn lock_now_never_waits() {
        let dir = tempfile::tempdir().unwrap();
        let runs = Runs::open(dir.path()).unwrap();
        let held = runs.lock().unwrap();
        let start = Instant::now();
        assert!(runs.lock_now().unwrap().is_none());
        assert!(start.elapsed() < Duration::from_secs(3));
        drop(held);
        assert!(runs.lock_now().unwrap().is_some());
    }

    #[test]
    fn a_run_is_recorded_until_it_ends() {
        let dir = tempfile::tempdir().unwrap();
        let runs = Runs::open(dir.path()).unwrap();
        let (mut run, holder) = join(&runs, "cargo");
        assert!(is_ticket(holder.ticket()), "{}", holder.ticket());
        assert_eq!(run.ticket, holder.ticket());
        assert_eq!(run.id, make_id(Path::new("/p/one"), "cargo"));
        assert_eq!(run.seq, 1);
        let (listed, bad) = runs.list().unwrap();
        assert!(bad.is_empty());
        assert_eq!(listed, [run.clone()]);
        run.state = State::Running;
        run.granted = Some(4);
        run.started = Some(101);
        holder.save(&run).unwrap();
        assert_eq!(runs.list().unwrap().0, [run.clone()]);
        let (second, other) = join(&runs, "lint");
        assert_eq!(second.seq, 2);
        let lock = runs.lock().unwrap();
        assert!(runs.is_held(&lock, &run.ticket));
        assert!(!runs.remove(&lock, &run.ticket).unwrap());
        holder.end(&lock).unwrap();
        assert_eq!(runs.list().unwrap().0, [second]);
        other.end(&lock).unwrap();
        assert!(files(&runs.dir).is_empty());
        assert!(dir.path().join(LOCK).exists());
    }

    #[test]
    fn a_run_whose_holder_died_can_be_removed() {
        let dir = tempfile::tempdir().unwrap();
        let runs = Runs::open(dir.path()).unwrap();
        let (run, holder) = join(&runs, "cargo");
        // The command and its children do not get the lock.
        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        drop(holder);
        // Another test may start a program at this moment, which holds every
        // open file until it starts.
        let held = || {
            let lock = runs.lock().unwrap();
            runs.is_held(&lock, &run.ticket)
        };
        let held = (0..50).all(|_| {
            thread::sleep(std::time::Duration::from_millis(20));
            held()
        });
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!held);
        assert_eq!(runs.list().unwrap().0.len(), 1);
        let lock = runs.lock().unwrap();
        assert!(runs.remove(&lock, &run.ticket).unwrap());
        assert!(files(&runs.dir).is_empty());
        assert!(runs.remove(&lock, "../x").is_err());
        drop(lock);
        // A record without a lock file is not held either.
        let (run, _holder) = join(&runs, "cargo");
        fs::remove_file(runs.lock_file(&run.ticket)).unwrap();
        let lock = runs.lock().unwrap();
        assert!(!runs.is_held(&lock, &run.ticket));
    }

    #[test]
    fn bad_records_are_kept_and_listed() {
        let dir = tempfile::tempdir().unwrap();
        let runs = Runs::open(dir.path()).unwrap();
        let (run, _holder) = join(&runs, "cargo");
        let text = fs::read_to_string(runs.record(&run.ticket)).unwrap();
        let other = "0123456789abcdef";
        let moved = text.replace(&run.ticket, other);
        let mut bad = vec![
            "{".to_string(),
            text.replace("\"version\": 1", "\"version\": 0"),
            text.replace("\"cpu\": 6", "\"cpu\": 0"),
            text.replace("\"waiting\"", "\"running\""),
            // A later state counts as running, which needs a grant.
            text.replace("\"waiting\"", "\"paused\""),
            text.replace("\"cargo\"", "\"/bin/cargo\""),
            text.replace("\"claude\"", "\"a\\u001b[2J\""),
            text.replace("/p/one", "/p/two"),
        ];
        bad.push(text.clone());
        for (number, text) in bad.iter().enumerate() {
            let ticket = format!("{number:016x}");
            fs::write(runs.record(&ticket), text).unwrap();
        }
        fs::write(runs.dir.join("notes.json"), "{}").unwrap();
        fs::write(runs.record(other), &moved).unwrap();
        // A later version's record, with a new field and source, is read.
        let later = "fedcba9876543210";
        let text = moved
            .replace(other, later)
            .replace("\"version\": 1", "\"version\": 2")
            .replace("\"flags\"", "\"measured\"")
            .replacen('{', "{\"peak\": 7,", 1);
        fs::write(runs.record(later), &text).unwrap();
        fs::write(runs.dir.join(".DS_Store"), "x").unwrap();
        fs::write(runs.dir.join(".new-sublet-1"), "x").unwrap();
        let (good, bad_records) = runs.list().unwrap();
        assert_eq!(good.len(), 3, "{good:#?}");
        assert!(good.iter().any(|r| r.ticket == other));
        assert!(good.iter().any(|r| r.ticket == later));
        // Every changed copy, the copy under another name, and the stray file.
        assert_eq!(bad_records.len(), 10, "{bad_records:#?}");
        let lock = runs.lock().unwrap();
        assert!(!runs.is_held(&lock, &format!("{:016x}", 0)));
        assert!(runs.record(&format!("{:016x}", 0)).exists());
        assert_eq!(runs.count_held(&lock, &bad_records), 0);
        // Tidying, now and after a kept place would go, leaves them all.
        runs.tidy(&lock, 200, false).unwrap();
        // The later version's place is kept, with its new field.
        let kept = fs::read_to_string(runs.record(later)).unwrap();
        assert!(
            kept.contains("\"peak\": 7")
                && kept.contains("\"version\": 2")
                && kept.contains("\"measured\""),
            "{kept}"
        );
        assert!(kept.contains("\"kept\""), "{kept}");
        runs.tidy(&lock, 200 + KEEP + 1, false).unwrap();
        for (name, _) in &bad_records {
            assert!(runs.dir.join(name).exists(), "{name}");
        }
        drop(lock);
        // A held run whose record was damaged still counts.
        let (held, _holder) = join(&runs, "lint");
        fs::write(runs.record(&held.ticket), "{").unwrap();
        let (_, bad_records) = runs.list().unwrap();
        let lock = runs.lock().unwrap();
        assert_eq!(runs.count_held(&lock, &bad_records), 1);
    }

    #[test]
    fn later_states_count_as_running() {
        let dir = tempfile::tempdir().unwrap();
        let runs = Runs::open(dir.path()).unwrap();
        let (mut run, _holder) = join(&runs, "cargo");
        run.state = State::Running;
        run.granted = Some(4);
        run.started = Some(101);
        let text = serde_json::to_string(&run)
            .unwrap()
            .replace("\"running\"", "\"paused\"")
            .replace("\"flags\"", "\"measured\"");
        let read = Run::parse(&run.ticket, text.as_bytes()).unwrap();
        assert_eq!(read.state, State::Running);
        assert_eq!(read.source, Source::Later("measured".into()));
        assert_eq!(read.granted, Some(4));
    }

    #[test]
    fn runs_joining_at_once_get_their_own_places() {
        let dir = tempfile::tempdir().unwrap();
        let runs = Arc::new(Runs::open(dir.path()).unwrap());
        let holders: Vec<_> = (0..8)
            .map(|_| {
                let runs = runs.clone();
                thread::spawn(move || join(&runs, "cargo"))
            })
            .collect();
        let holders: Vec<_> = holders.into_iter().map(|h| h.join().unwrap()).collect();
        let (listed, _) = runs.list().unwrap();
        let seqs: Vec<_> = listed.iter().map(|run| run.seq).collect();
        assert_eq!(seqs, (1..=8).collect::<Vec<_>>());
        let lock = runs.lock().unwrap();
        for (_, holder) in holders {
            holder.end(&lock).unwrap();
        }
        assert_eq!(next_seq(&runs.list().unwrap().0), 1);
    }

    /// Waits until nobody holds a run's lock. Another test may start a
    /// program at this moment, which holds every open file until it starts.
    fn unheld(runs: &Runs, ticket: &str) {
        for _ in 0..250 {
            if !runs.is_held(&runs.lock().unwrap(), ticket) {
                return;
            }
            thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("run {ticket} stayed held");
    }

    fn only(runs: &Runs) -> Run {
        let (listed, _) = runs.list().unwrap();
        assert_eq!(listed.len(), 1, "{listed:#?}");
        listed.into_iter().next().unwrap()
    }

    #[test]
    fn a_waiting_run_whose_sublet_died_keeps_its_place_for_2_minutes() {
        let dir = tempfile::tempdir().unwrap();
        let runs = Runs::open(dir.path()).unwrap();
        let (run, holder) = join(&runs, "cargo");
        drop(holder);
        unheld(&runs, &run.ticket);
        let now = 10_000;
        let lock = runs.lock().unwrap();
        assert!(runs.tidy(&lock, now, false).unwrap().is_empty());
        let kept = only(&runs);
        assert_eq!(
            (kept.state, kept.kept, kept.seq),
            (State::Kept, Some(now), 1)
        );
        runs.tidy(&lock, now + KEEP - 1, false).unwrap();
        assert_eq!(only(&runs).state, State::Kept);
        runs.tidy(&lock, now + KEEP, false).unwrap();
        assert!(files(&runs.dir).is_empty());
        // A kept place counts for numbering until it goes.
        drop(lock);
        let (mut run, holder) = join(&runs, "cargo");
        holder.keep(&runs.lock().unwrap(), &mut run, now).unwrap();
        drop(holder);
        unheld(&runs, &run.ticket);
        let lock = runs.lock().unwrap();
        assert_eq!(next_seq(&runs.list().unwrap().0), 2);
        // The clock moved back an hour: the place goes 2 minutes later, not 62.
        let back = now - 3600;
        runs.tidy(&lock, back, false).unwrap();
        assert_eq!(only(&runs).kept, Some(back));
        runs.tidy(&lock, back + KEEP, false).unwrap();
        assert!(runs.list().unwrap().0.is_empty());
    }

    #[test]
    fn a_place_is_kept_from_when_its_sublet_last_looked() {
        let dir = tempfile::tempdir().unwrap();
        let runs = Runs::open(dir.path()).unwrap();
        let (run, holder) = join(&runs, "cargo");
        let now = crate::scan::now();
        // It last looked 100 seconds ago, then was killed. Nothing noticed
        // until now.
        let ago = std::time::SystemTime::now() - std::time::Duration::from_secs(100);
        holder.file.set_modified(ago).unwrap();
        drop(holder);
        unheld(&runs, &run.ticket);
        let lock = runs.lock().unwrap();
        runs.tidy(&lock, now, false).unwrap();
        let kept = only(&runs).kept.unwrap();
        assert!((now - 101..=now - 99).contains(&kept), "{kept} {now}");
        runs.tidy(&lock, kept + KEEP, false).unwrap();
        assert!(files(&runs.dir).is_empty());
        drop(lock);
        // Each pass notes that it looked.
        let (_, holder) = join(&runs, "cargo");
        holder.file.set_modified(ago).unwrap();
        holder.touch();
        let seen = runs.last_seen(holder.ticket()).unwrap();
        assert!(seen + 5 >= crate::scan::now(), "{seen}");
    }

    #[test]
    fn the_same_command_takes_a_kept_place_back() {
        let dir = tempfile::tempdir().unwrap();
        let runs = Runs::open(dir.path()).unwrap();
        let (mut run, holder) = join(&runs, "cargo");
        let lock = runs.lock().unwrap();
        holder.keep(&lock, &mut run, 500).unwrap();
        // Not while its sublet still holds it.
        assert_eq!(runs.take_place(&lock, &run.id, &run.args).unwrap(), None);
        drop(holder);
        drop(lock);
        unheld(&runs, &run.ticket);
        let lock = runs.lock().unwrap();
        let other = hash_args(&["cargo", "build"]);
        assert_eq!(runs.take_place(&lock, &run.id, &other).unwrap(), None);
        let id = make_id(Path::new("/p/two"), "cargo");
        assert_eq!(runs.take_place(&lock, &id, &run.args).unwrap(), None);
        assert_eq!(
            runs.take_place(&lock, &run.id, &run.args).unwrap(),
            Some((run.seq, run.joined))
        );
        assert!(files(&runs.dir).is_empty());
    }

    #[test]
    fn orphaned_runs_count_until_their_processes_end() {
        let dir = tempfile::tempdir().unwrap();
        let runs = Runs::open(dir.path()).unwrap();
        let (mut run, holder) = join(&runs, "cargo");
        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        run.state = State::Running;
        run.granted = Some(6);
        run.started = Some(101);
        run.command = Proc::of(child.id() as i32);
        holder.save(&run).unwrap();
        drop(holder);
        unheld(&runs, &run.ticket);
        let lock = runs.lock().unwrap();
        // Its sublet is gone, but its command runs.
        assert!(runs.tidy(&lock, 200, false).unwrap().is_empty());
        let orphan = only(&runs);
        assert!(orphan.is_orphaned(200) && orphan.state == State::Running);
        // A process from its last sample keeps it too.
        let mut sampled = run.clone();
        sampled.command = Some(Proc { pid: 1, start: 1 });
        sampled.sampled = vec![Proc::of(child.id() as i32).unwrap()];
        assert!(sampled.is_orphaned(200));
        // A reused pid does not.
        let mut reused = run.clone();
        reused.command = reused.command.map(|p| Proc {
            start: p.start + 1,
            ..p
        });
        assert!(!reused.is_orphaned(200));
        // A run marked running a moment ago may have started its command
        // before its pid was saved, so it counts for a few seconds.
        let mut starting = run.clone();
        starting.command = None;
        let now = 1000;
        for (started, orphaned) in [(now, true), (now - STARTING, false), (now + 60, false)] {
            starting.started = Some(started);
            assert_eq!(starting.is_orphaned(now), orphaned, "{started}");
        }
        child.kill().unwrap();
        child.wait().unwrap();
        // A dry run only says so.
        let pid = child.id() as i32;
        let taken = vec![Taken {
            program: "cargo".into(),
            pid,
        }];
        assert_eq!(runs.tidy(&lock, 200, true).unwrap(), taken);
        assert_eq!(runs.list().unwrap().0.len(), 1);
        assert_eq!(runs.tidy(&lock, 200, false).unwrap(), taken);
        assert!(files(&runs.dir).is_empty());
        runs.log_taken(&taken, 0);
        let log = fs::read_to_string(dir.path().join("reap.log")).unwrap();
        assert_eq!(
            log,
            format!(
                "{} took back a run whose sublet process stopped (cargo, pid {pid})\n",
                clock::format(0)
            )
        );
    }

    #[test]
    fn cleanup_takes_runs_back() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let store = Store::at(&base.join("home")).unwrap();
        // Looking creates nothing.
        let mut outcomes = Vec::new();
        store
            .reap(true, &mut GitHub::with(None), |o| outcomes.push(o))
            .unwrap();
        assert!(!store.root().join(DIR).exists());
        let runs = Runs::open(store.root()).unwrap();
        // The Mac restarted with 3 runs recorded. No process has their start
        // times.
        for name in ["cargo", "lint", "web"] {
            let (mut run, holder) = join(&runs, name);
            run.state = State::Running;
            run.granted = Some(6);
            run.started = Some(101);
            run.command = Some(Proc { pid: 1, start: 1 });
            holder.save(&run).unwrap();
            drop(holder);
            unheld(&runs, &run.ticket);
        }
        // A record that cannot be read stays.
        let bad = runs.record("0123456789abcdef");
        fs::write(&bad, "{").unwrap();
        let reap = |dry_run| {
            let mut outcomes = Vec::new();
            store
                .reap(dry_run, &mut GitHub::with(None), |o| outcomes.push(o))
                .unwrap();
            outcomes
        };
        let taken = Taken {
            program: "cargo".into(),
            pid: 1,
        };
        let took = |outcomes: Vec<Outcome>, dry_run| {
            let back = Outcome::TookBack {
                run: taken.clone(),
                dry_run,
            };
            outcomes.iter().filter(|o| **o == back).count()
        };
        assert_eq!(took(reap(true), true), 3);
        assert_eq!(runs.list().unwrap().0.len(), 3);
        // Cleanup does not wait on another process that holds `runs.lock`,
        // such as one stopped by Ctrl-Z. Those runs wait for the next one.
        let held = runs.lock().unwrap();
        let start = std::time::Instant::now();
        let outcomes = reap(false);
        assert!(start.elapsed() < std::time::Duration::from_secs(30));
        // That is no problem with any folder.
        assert!(
            !outcomes.iter().any(|o| matches!(o, Outcome::Kept { .. })),
            "{outcomes:?}"
        );
        assert_eq!(took(outcomes, false), 0);
        assert_eq!(runs.list().unwrap().0.len(), 3);
        drop(held);
        assert_eq!(took(reap(false), false), 3);
        assert!(runs.list().unwrap().0.is_empty());
        assert!(bad.exists());
        assert_eq!(runs.list().unwrap().1.len(), 1);
    }

    #[test]
    fn stray_lock_files_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let runs = Runs::open(dir.path()).unwrap();
        let (run, _holder) = join(&runs, "cargo");
        fs::write(runs.lock_file("0123456789abcdef"), "").unwrap();
        runs.tidy(&runs.lock().unwrap(), 200, false).unwrap();
        let names = files(&runs.dir);
        assert_eq!(
            names,
            [
                format!("{}.json", run.ticket),
                format!("{}.lock", run.ticket)
            ]
        );
    }

    #[test]
    fn commands_are_hashed() {
        let hash = hash_args(&["cargo", "test"]);
        assert!(is_hash(&hash) && hash.len() == 16, "{hash}");
        assert_eq!(hash, hash_args(&["cargo".to_string(), "test".into()]));
        assert_ne!(hash, hash_args(&["cargo", "build"]));
        assert_ne!(hash_args(&["a b"]), hash_args(&["a", "b"]));
        assert_ne!(hash_args(&["ab"]), hash_args(&["a", "b"]));
    }

    /// This version's folder leases and cleanup ignore the files for runs.
    /// `version_0_3_0_works_beside_runs` checks the released 0.3.0.
    #[test]
    fn this_version_leases_beside_runs() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        fs::create_dir_all(base.join("one")).unwrap();
        fs::write(base.join("one/.git"), "gitdir: x").unwrap();
        let store = Store::at(&base.join("home")).unwrap();
        let runs = Runs::open(store.root()).unwrap();
        let (_, _holder) = join(&runs, "cargo");
        fs::write(store.root().join("host.json"), "{\"cpu\": 8}").unwrap();
        fs::write(store.root().join("estimates.json"), "{}").unwrap();
        store
            .lease(&base.join("one"), Some("default"), Some(172_800), None)
            .unwrap();
        let (leases, bad) = store.list().unwrap();
        assert_eq!((leases.len(), bad.len()), (1, 0));
        let mut outcomes = Vec::new();
        store
            .reap(true, &mut GitHub::with(None), |o| outcomes.push(o))
            .unwrap();
        let problems: Vec<_> = outcomes
            .iter()
            .filter(|o| !matches!(o, Outcome::Fresh { .. }))
            .map(|o| format!("{o:?}"))
            .collect();
        assert!(problems.is_empty(), "{problems:#?}");
        assert!(Store::at(store.root()).is_ok());
    }
}
