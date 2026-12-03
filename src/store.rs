//! Lease records and folders.

use crate::{
    duration, procs,
    scan::{self, FUTURE_SLACK, Scan},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    env,
    fs::{self, DirBuilder, File, OpenOptions, Permissions, TryLockError},
    io::{self, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU32, Ordering},
};

const VERSION: u32 = 1;
const MARKER: &str = "CACHEDIR.TAG";
const MARKER_TEXT: &str = "Signature: 8a477f597d28d172789f06886806bc55\n# Created by sublet.\n";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lease {
    version: u32,
    pub id: String,
    pub project: PathBuf,
    pub name: String,
    pub idle: u64,
    pub last_lease: u64,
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

    pub fn is_due(&self, last_used: u64, now: u64) -> bool {
        now.saturating_sub(last_used) > self.idle
    }
}

/// What a reap did, or would do, with one folder.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    Deleted { path: PathBuf, bytes: u64 },
    WouldDelete { path: PathBuf, bytes: u64 },
    Kept { what: String, reason: String },
}

/// Records that could not be read, with the reason.
pub type BadRecords = Vec<(String, anyhow::Error)>;

pub struct Store {
    root: PathBuf,
    /// Moves the clock forward in tests, because change times cannot be set.
    #[cfg(test)]
    skew: std::sync::atomic::AtomicU64,
}

impl Store {
    /// The store at `SUBLET_HOME`, or `~/.sublet`.
    pub fn open() -> Result<Self> {
        let root = match env::var_os("SUBLET_HOME").filter(|v| !v.is_empty()) {
            Some(root) => PathBuf::from(root),
            None => home()?.join(".sublet"),
        };
        Self::at(&root)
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
                    name == MARKER
                        || name == ".DS_Store"
                        || name.to_string_lossy().starts_with(".new-"),
                    "{} exists and is not a sublet folder",
                    root.display()
                );
            }
            write_atomic(&marker, MARKER_TEXT.as_bytes(), 0o600)?;
            // This takes about ten seconds, so do not wait for it.
            let _ = Command::new("/usr/bin/tmutil")
                .arg("addexclusion")
                .arg(&root)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn();
        }
        fs::set_permissions(&root, Permissions::from_mode(0o700))?;
        let spotlight = root.join(".metadata_never_index");
        if !spotlight.exists() {
            fs::write(spotlight, "")?;
        }
        let store = Self {
            root,
            #[cfg(test)]
            skew: 0.into(),
        };
        for dir in [store.leases(), store.records(), store.trash()] {
            make_dir(&dir)?;
        }
        Ok(store)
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

    fn trash(&self) -> PathBuf {
        self.root.join("trash")
    }

    pub fn path(&self, lease: &Lease) -> PathBuf {
        self.leases().join(&lease.id)
    }

    fn lock_file(&self, name: &str) -> Result<File> {
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(self.root.join(name))
            .with_context(|| format!("open {name}"))
    }

    /// The lock that orders leasing and deletion. Dropping it unlocks.
    fn lock(&self) -> Result<File> {
        let file = self.lock_file("lock")?;
        file.lock()?;
        Ok(file)
    }

    /// Leases a folder for the project that contains `cwd`.
    pub fn lease(&self, cwd: &Path, name: &str, idle: Option<u64>) -> Result<(Lease, PathBuf)> {
        ensure!(
            (1..=64).contains(&name.chars().count()) && !name.chars().any(char::is_control),
            "a name must have 1 to 64 characters and no control characters"
        );
        let project = project_root(cwd)?;
        ensure!(
            project.to_str().is_some(),
            "the project path is not valid UTF-8"
        );
        let id = make_id(&project, name);
        let _lock = self.lock()?;
        let now = self.now();
        let existing = match self.load(&id) {
            Ok(lease) => Some(lease),
            Err(e) if is_missing(&e) => None,
            Err(e) => return Err(e),
        };
        let lease = Lease {
            version: VERSION,
            id,
            project,
            name: name.into(),
            idle: idle
                .or(existing.map(|lease| lease.idle))
                .unwrap_or(duration::DEFAULT),
            last_lease: now,
        };
        let path = self.path(&lease);
        self.save(&lease)?;
        make_dir(&path)?;
        Ok((lease, path))
    }

    pub fn set_idle(&self, id: &str, idle: u64) -> Result<()> {
        ensure!(duration::is_valid(idle), "invalid lifespan");
        let _lock = self.lock()?;
        let mut lease = self.load(id)?;
        lease.idle = idle;
        lease.last_lease = self.now();
        self.save(&lease)
    }

    fn save(&self, lease: &Lease) -> Result<()> {
        let path = self.records().join(format!("{}.json", lease.id));
        write_atomic(&path, &serde_json::to_vec_pretty(lease)?, 0o600)
    }

    /// Reads a record and checks that it describes exactly this ID.
    fn load(&self, id: &str) -> Result<Lease> {
        ensure!(is_id(id), "{id:?} is not a lease ID");
        let path = self.records().join(format!("{id}.json"));
        let text = fs::read(&path).with_context(|| format!("no lease {id}"))?;
        let lease: Lease =
            serde_json::from_slice(&text).with_context(|| format!("unreadable record for {id}"))?;
        ensure!(
            lease.version == VERSION
                && lease.id == id
                && make_id(&lease.project, &lease.name) == id
                && duration::is_valid(lease.idle),
            "the record for {id} is not valid"
        );
        Ok(lease)
    }

    /// Every lease, with unreadable records reported separately.
    pub fn list(&self) -> Result<(Vec<Lease>, BadRecords)> {
        let (mut leases, mut bad) = (Vec::new(), Vec::new());
        for entry in fs::read_dir(self.records())? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if name.starts_with(".new-") || name == ".DS_Store" {
                continue;
            }
            let loaded = match name.strip_suffix(".json") {
                Some(id) => self.load(id),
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
        let path = self.path(lease);
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Scan::default()),
            _ => scan::scan(&path, now),
        }
    }

    /// Deletes one lease now. Returns the bytes freed.
    pub fn release(&self, id: &str) -> Result<u64> {
        let (bytes, trashed) = {
            let _lock = self.lock()?;
            let lease = self.load(id)?;
            let scan = self.scan(&lease, self.now())?;
            if let Some(process) = procs::in_use(&self.leases())?.get(id) {
                bail!("{id} is in use by {process}");
            }
            (scan.bytes, self.discard(&lease)?)
        };
        if let Some(trashed) = trashed {
            remove(&trashed)?;
        }
        Ok(bytes)
    }

    /// Deletes idle folders. `report` receives each outcome as it happens.
    pub fn reap(&self, dry_run: bool, mut report: impl FnMut(Outcome)) -> Result<()> {
        let _one_reap = if dry_run {
            None
        } else {
            let file = self.lock_file("reap.lock")?;
            match file.try_lock() {
                Ok(()) => Some(file),
                Err(TryLockError::WouldBlock) => bail!("another reap is running"),
                Err(TryLockError::Error(e)) => return Err(e.into()),
            }
        };
        if !dry_run {
            for entry in fs::read_dir(self.trash())? {
                let path = entry?.path();
                if let Err(e) = remove(&path) {
                    report(kept(path.display(), &e));
                }
            }
        }
        let (leases, bad) = self.list()?;
        for (name, error) in bad {
            report(kept(name, &error));
        }
        for name in self.unrecorded()? {
            report(kept(name, &anyhow!("it has no lease record")));
        }
        // Skip most folders before taking the lock that `lease` waits for.
        let mut due = Vec::new();
        for lease in leases {
            match self.due(&lease) {
                Ok(Some(_)) => due.push(lease),
                Ok(None) => {}
                Err(e) => report(kept(&lease.id, &e)),
            }
        }
        if due.is_empty() {
            return Ok(());
        }
        let busy = procs::in_use(&self.leases())?;
        for lease in due {
            if let Some(process) = busy.get(&lease.id) {
                report(kept(&lease.id, &anyhow!("in use by {process}")));
                continue;
            }
            match self.reap_one(&lease.id, dry_run) {
                Ok(Some(outcome)) => report(outcome),
                Ok(None) => {}
                Err(e) if is_missing(&e) => {}
                Err(e) => report(kept(&lease.id, &e)),
            }
        }
        Ok(())
    }

    /// Entries among the leased folders that no record describes.
    fn unrecorded(&self) -> Result<Vec<String>> {
        let _lock = self.lock()?;
        let mut names = Vec::new();
        for entry in fs::read_dir(self.leases())? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if name != ".DS_Store" && !self.records().join(format!("{name}.json")).exists() {
                names.push(name);
            }
        }
        Ok(names)
    }

    /// The folder's scan when the lease is due.
    fn due(&self, lease: &Lease) -> Result<Option<Scan>> {
        let now = self.now();
        if !lease.is_due(lease.leased_at(now), now) {
            return Ok(None);
        }
        let scan = self.scan(lease, now)?;
        Ok(lease
            .is_due(lease.last_used(&scan, now), now)
            .then_some(scan))
    }

    fn reap_one(&self, id: &str, dry_run: bool) -> Result<Option<Outcome>> {
        let (path, bytes, trashed) = {
            let _lock = self.lock()?;
            let lease = self.load(id)?;
            let Some(scan) = self.due(&lease)? else {
                return Ok(None);
            };
            if let Some(process) = procs::in_use(&self.leases())?.get(id) {
                bail!("in use by {process}");
            }
            // The process check takes a second, so look for new activity again.
            if self.due(&lease)?.is_none() {
                return Ok(None);
            }
            let path = self.path(&lease);
            if dry_run {
                return Ok(Some(Outcome::WouldDelete {
                    path,
                    bytes: scan.bytes,
                }));
            }
            (path, scan.bytes, self.discard(&lease)?)
        };
        if let Some(trashed) = trashed {
            remove(&trashed)?;
        }
        Ok(Some(Outcome::Deleted { path, bytes }))
    }

    /// Moves a checked folder to the trash and removes its record. The caller
    /// holds the lock.
    fn discard(&self, lease: &Lease) -> Result<Option<PathBuf>> {
        let path = self.path(lease);
        let trashed = match fs::symlink_metadata(&path) {
            Ok(meta) => {
                ensure!(meta.is_dir(), "{} is not a folder", path.display());
                // No longer than the ID, so paths inside do not grow too long.
                let target = self.trash().join(format!("{:016x}", unique_number()));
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
                Some(target)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        fs::remove_file(self.records().join(format!("{}.json", lease.id)))?;
        Ok(trashed)
    }
}

fn kept(what: impl ToString, reason: &anyhow::Error) -> Outcome {
    Outcome::Kept {
        what: what.to_string(),
        reason: format!("{reason:#}"),
    }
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
    let root = cwd.ancestors().find(|dir| {
        let git = dir.join(".git");
        git.is_file() || git.join("HEAD").exists()
    });
    Ok(root.unwrap_or(&cwd).to_path_buf())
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
fn make_id(project: &Path, name: &str) -> String {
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
fn make_dir(path: &Path) -> Result<()> {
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

/// The time in nanoseconds. The lock keeps callers from sharing one.
fn unique_number() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64
}

fn unique(prefix: &str) -> String {
    static COUNT: AtomicU32 = AtomicU32::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let count = COUNT.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{nanos}-{}-{count}", std::process::id())
}

/// Replaces a file in one step.
pub fn write_atomic(path: &Path, contents: &[u8], mode: u32) -> Result<()> {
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
        file.sync_all()?;
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.with_context(|| format!("write {}", path.display()))
}

/// Removes a trashed folder, making read-only folders writable if needed.
fn remove(path: &Path) -> Result<()> {
    let attempt = || match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(e) => Err(e),
    };
    let mut result = attempt();
    if matches!(&result, Err(e) if e.kind() != io::ErrorKind::NotFound) {
        change_owned(path, &["/usr/bin/chflags", "-h", "0"]);
        unlock(path);
        change_owned(path, &["/bin/chmod", "-h", "-N"]);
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
        .arg("-P")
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

/// Makes folders writable. `remove_dir_all` opens one file per level.
fn unlock(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    let _ = fs::set_permissions(path, Permissions::from_mode(0o700));
    for entry in fs::read_dir(path).into_iter().flatten().flatten() {
        unlock(&entry.path());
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
                .lease(&self.base.join(project), "default", Some(172_800))
                .unwrap()
        }

        fn age(&self, lease: &Lease, hours: u64) {
            self.store.skew.fetch_max(hours * 3600, Ordering::Relaxed);
            let mut lease = self.store.load(&lease.id).unwrap();
            lease.last_lease = self.store.now() - hours * 3600;
            self.store.save(&lease).unwrap();
        }

        fn reap(&self) -> Vec<Outcome> {
            let mut outcomes = Vec::new();
            self.store.reap(false, |o| outcomes.push(o)).unwrap();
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
        let named = f.store.lease(&f.base.join("one"), "db", None).unwrap();
        assert_ne!(named.1, path);
        assert_eq!(named.0.idle, duration::DEFAULT);
    }

    #[test]
    fn keeps_the_lifespan_unless_changed() {
        let f = fixture();
        let cwd = f.base.join("one");
        f.lease("one");
        assert_eq!(
            f.store.lease(&cwd, "default", None).unwrap().0.idle,
            172_800
        );
        assert_eq!(
            f.store.lease(&cwd, "default", Some(3600)).unwrap().0.idle,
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
                    store.lease(&cwd, "default", None).unwrap().1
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
            assert!(f.store.lease(&f.base, name, None).is_err());
        }
    }

    #[test]
    fn odd_names_stay_inside_the_store() {
        let f = fixture();
        for name in ["../../x", "/", "..", "é", "a/b"] {
            let (lease, path) = f.store.lease(&f.base, name, None).unwrap();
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
        assert!(matches!(&outcomes[..], [Outcome::Deleted { path, .. }] if *path == idle_path));
        assert!(!idle_path.exists() && recent_path.exists());
        assert_eq!(f.store.list().unwrap().0.len(), 1);
        assert_eq!(fs::read_dir(f.store.trash()).unwrap().count(), 0);
        assert_eq!(f.lease("one").1, idle_path);
        assert_eq!(fs::read_dir(&idle_path).unwrap().count(), 0);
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
        f.store.reap(true, |o| outcomes.push(o)).unwrap();
        assert!(matches!(outcomes[..], [Outcome::WouldDelete { .. }]));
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
            matches!(&outcomes[..], [Outcome::Kept { reason, .. }] if reason.contains("sleep"))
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
            assert!(f.store.lease(&f.base.join("one"), "default", None).is_err());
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
        assert!(f.store.lease(&f.base.join("two"), "default", None).is_err());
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
        for _ in 0..6 {
            let (lease, path) = f.lease("one");
            f.age(&lease, 49);
            let (store, cwd) = (f.store.clone(), f.base.join("one"));
            let reaper = {
                let store = f.store.clone();
                std::thread::spawn(move || store.reap(false, |_| {}).unwrap())
            };
            std::thread::sleep(Duration::from_millis(700));
            let (_, leased) = store.lease(&cwd, "default", None).unwrap();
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
        assert!(f.store.reap(false, |_| {}).is_err());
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
        assert!(matches!(&f.reap()[..], [Outcome::Deleted { .. }]));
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
        assert!(matches!(&f.reap()[..], [Outcome::Kept { what, .. }] if what == "orphan"));
        assert!(f.store.leases().join("orphan").exists());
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
}
