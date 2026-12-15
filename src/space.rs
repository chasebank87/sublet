//! Storage spaces: other disks that leased folders can live on.
//!
//! Records stay in the sublet folder. A space holds only leased folders and
//! trash, and is used only while its own ID can be read there.

use crate::{
    access, pending, run, scan,
    store::{self, Store, make_dir, write_atomic},
    text,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{self, Read as _},
    os::unix::fs::MetadataExt as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

const VERSION: u32 = 1;
const CONFIG: &str = "spaces.json";
/// Starts the name of a folder that a write check makes for a moment.
pub const PROBE: &str = ".new-sublet-probe";
const MARKER: &str = ".sublet-space";
/// A disk may have to spin up.
pub const LIMIT: Duration = Duration::from_secs(10);
/// A disk with less free space than this takes no more folders, unless its
/// space has a floor of its own.
pub const RESERVE: u64 = 1_000_000_000;
pub const LOCAL: &str = "local";
/// The default limit of the sublet folder while any space exists.
pub const LOCAL_LIMIT: u64 = 100_000_000_000;
/// The default max of a lease in the sublet folder.
pub const LOCAL_MAX: u64 = 50_000_000_000;
/// The default floor is this share of the internal disk, in percent...
const FLOOR_PERCENT: u64 = 10;
/// ...and at most this much.
pub const FLOOR_MOST: u64 = 100_000_000_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Space {
    /// Written on the disk too, so that another disk is not mistaken for it.
    pub id: String,
    pub name: String,
    pub path: PathBuf,
    /// The most bytes its folders should use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    /// The most one lease on it may use. None by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u64>,
    /// The free space to keep on its disk. A missing field means `RESERVE`,
    /// and `null` means none.
    #[serde(
        default,
        deserialize_with = "explicit",
        skip_serializing_if = "Option::is_none"
    )]
    pub min_free: Option<Option<u64>>,
}

/// Settings for the sublet folder. A missing field means the default, and
/// `null` means none.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Local {
    /// The most bytes its folders should use.
    #[serde(
        default,
        deserialize_with = "explicit",
        skip_serializing_if = "Option::is_none"
    )]
    pub limit: Option<Option<u64>>,
    /// The free space to keep on the internal disk.
    #[serde(
        default,
        deserialize_with = "explicit",
        skip_serializing_if = "Option::is_none"
    )]
    pub min_free: Option<Option<u64>>,
    /// The most one lease may use.
    #[serde(
        default,
        deserialize_with = "explicit",
        skip_serializing_if = "Option::is_none"
    )]
    pub max: Option<Option<u64>>,
}

/// Keeps `null` apart from a missing field.
fn explicit<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<u64>>, D::Error> {
    Option::<u64>::deserialize(d).map(Some)
}

impl Local {
    /// With a space, the sublet folder is only a fallback.
    pub fn limit(&self, has_spaces: bool) -> Option<u64> {
        match self.limit {
            Some(limit) => limit,
            None => has_spaces.then_some(LOCAL_LIMIT),
        }
    }

    /// The floor for a disk of this size. None is 0.
    pub fn min_free(&self, disk_size: u64) -> u64 {
        match self.min_free {
            Some(floor) => floor.unwrap_or(0),
            None => (disk_size / 100 * FLOOR_PERCENT).min(FLOOR_MOST),
        }
    }

    pub fn max(&self) -> Option<u64> {
        self.max.unwrap_or(Some(LOCAL_MAX))
    }

    fn is_default(&self) -> bool {
        *self == Self::default()
    }

    fn is_valid(&self) -> bool {
        [self.limit, self.min_free, self.max]
            .iter()
            .all(|value| *value != Some(Some(0)))
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    version: u32,
    /// The most preferred first. The sublet folder itself comes last.
    spaces: Vec<Space>,
    #[serde(default, skip_serializing_if = "Local::is_default")]
    local: Local,
}

impl Space {
    pub fn leases(&self) -> PathBuf {
        self.path.join("leases")
    }

    pub fn trash(&self) -> PathBuf {
        self.path.join("trash")
    }

    fn marker(&self) -> String {
        format!("{}\n", self.id)
    }

    /// Fails unless this space's own disk is there. A scheduled run does
    /// not touch a space that macOS may be holding, as `pending` says.
    pub fn check(&self) -> Result<()> {
        let space = self.clone();
        // A wait has its own report, which names the space.
        self.guard(|| {
            run::limited(check_limit(), move || space.check_now())
                .with_context(|| format!("storage space {} is not available", self.name))
        })
    }

    /// Runs `work`, an access to this space, as `pending::guard` does.
    pub fn guard<T>(&self, work: impl FnOnce() -> Result<T>) -> Result<T> {
        pending::guard(&self.id, work)
    }

    /// Runs `work`, which reads only a path's details or the free space of
    /// this space's disk, as `pending::guard_light` does.
    pub fn guard_light<T>(&self, work: impl FnOnce() -> Result<T>) -> Result<T> {
        pending::guard_light(&self.id, work)
    }

    fn check_now(&self) -> Result<()> {
        #[cfg(test)]
        {
            touch(&self.path);
            while HANGING
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&self.path)
            {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        let marker = self.path.join(MARKER);
        if let Ok(meta) = fs::symlink_metadata(&marker) {
            ensure!(meta.is_file(), "its ID is not a file");
            let len = self.marker().len() as u64;
            ensure!(meta.len() == len, "another disk is in its place");
        }
        let text = match fs::read_to_string(marker) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => bail!("it is not connected"),
            Err(e) if access::is_denied(&e) => {
                return Err(access::Denied {
                    path: self.path.clone(),
                }
                .into());
            }
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                bail!("its folder's permissions do not let you read it")
            }
            result => result?,
        };
        ensure!(text == self.marker(), "another disk is in its place");
        ensure!(
            self.path.canonicalize()? == self.path,
            "its path leads elsewhere"
        );
        for dir in [self.leases(), self.trash()] {
            let meta = fs::symlink_metadata(&dir)?;
            ensure!(meta.is_dir(), "{} is not a folder", dir.display());
            ensure!(
                meta.dev() == fs::metadata(&self.path)?.dev(),
                "{} is on another disk",
                dir.display()
            );
        }
        Ok(())
    }

    /// Fails unless it can also take new files.
    pub fn check_writable(&self) -> Result<()> {
        self.check()?;
        let dirs = [self.leases(), self.trash()];
        let probe = self.leases().join(store::unique(PROBE));
        self.guard(|| {
            run::limited(LIMIT, move || {
                for dir in dirs {
                    rustix::fs::access(&dir, rustix::fs::Access::WRITE_OK)?;
                }
                // A sandbox can refuse what the permissions allow.
                fs::create_dir(&probe)?;
                fs::remove_dir(&probe)?;
                Ok(())
            })
            .with_context(|| format!("storage space {} cannot be written", self.name))
        })
    }

    pub fn free(&self) -> Result<u64> {
        self.guard_light(|| free(&self.path))
    }

    /// The free space to keep on its disk, with `reserve` as the default.
    /// None is 0.
    pub fn min_free(&self, reserve: u64) -> u64 {
        match self.min_free {
            Some(floor) => floor.unwrap_or(0),
            None => reserve,
        }
    }

    fn is_valid(&self) -> bool {
        self.id.len() == 16
            && self.id.bytes().all(|b| b.is_ascii_hexdigit())
            && is_name(&self.name)
            && self.path.is_absolute()
            && self.max != Some(0)
            && self.min_free != Some(Some(0))
    }
}

/// Paths that were read, in tests, so that a test can tell that a space
/// was left alone.
#[cfg(test)]
pub static TOUCHED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Spaces whose check does not end, as when macOS holds it, in tests.
#[cfg(test)]
static HANGING: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
thread_local! {
    /// Replaces `LIMIT` for checks that this thread starts, in tests.
    pub static TEST_LIMIT: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
}

/// Makes the check of the space at `path` hang or end, in tests.
#[cfg(test)]
pub fn hang(path: &Path, hangs: bool) {
    let mut hanging = HANGING.lock().unwrap_or_else(|e| e.into_inner());
    hanging.retain(|other| other != path);
    if hangs {
        hanging.push(path.to_path_buf());
    }
}

fn check_limit() -> Duration {
    #[cfg(test)]
    if let Some(limit) = TEST_LIMIT.with(std::cell::Cell::get) {
        return limit;
    }
    LIMIT
}

/// Notes a read of `path`, in tests.
#[cfg(test)]
pub fn touch(path: &Path) {
    let mut touched = TOUCHED.lock().unwrap_or_else(|e| e.into_inner());
    touched.push(path.to_path_buf());
}

/// How many reads were noted, in tests.
#[cfg(test)]
pub fn touches() -> usize {
    TOUCHED.lock().unwrap_or_else(|e| e.into_inner()).len()
}

/// Whether anything under `dir` was read after the first `since` reads, in
/// tests.
#[cfg(test)]
pub fn was_touched(dir: &Path, since: usize) -> bool {
    let touched = TOUCHED.lock().unwrap_or_else(|e| e.into_inner());
    touched.iter().skip(since).any(|path| path.starts_with(dir))
}

/// Free bytes on the disk that has `path`.
pub fn free(path: &Path) -> Result<u64> {
    #[cfg(test)]
    touch(path);
    let path = path.to_path_buf();
    run::limited(LIMIT, move || {
        // `statvfs` cannot count the blocks of a large disk.
        let stat = rustix::fs::statfs(&path)?;
        Ok(stat.f_bavail.saturating_mul(stat.f_bsize.into()))
    })
}

/// Bytes in use on the whole disk that has `path`.
pub fn disk_used(path: &Path) -> Result<u64> {
    #[cfg(test)]
    touch(path);
    let path = path.to_path_buf();
    run::limited(LIMIT, move || {
        let stat = rustix::fs::statfs(&path)?;
        let blocks = stat.f_blocks.saturating_sub(stat.f_bfree);
        Ok(blocks.saturating_mul(stat.f_bsize.into()))
    })
}

/// Whether `path` and `other` are on the same disk.
pub fn same_disk(path: &Path, other: &Path) -> Result<bool> {
    #[cfg(test)]
    touch(path);
    let (path, other) = (path.to_path_buf(), other.to_path_buf());
    run::limited(LIMIT, move || {
        Ok(fs::metadata(&path)?.dev() == fs::metadata(&other)?.dev())
    })
}

/// The size of the disk that has `path`.
pub fn disk_size(path: &Path) -> Result<u64> {
    #[cfg(test)]
    touch(path);
    let path = path.to_path_buf();
    run::limited(LIMIT, move || {
        let stat = rustix::fs::statfs(&path)?;
        Ok(stat.f_blocks.saturating_mul(stat.f_bsize.into()))
    })
}

fn is_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name != LOCAL
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The spaces, most preferred first. A file that cannot be trusted is an error,
/// because folders could be in a space that it should list.
pub fn load(root: &Path) -> Result<Vec<Space>> {
    read(root).map(|config| config.spaces)
}

/// The settings for the sublet folder.
pub fn load_local(root: &Path) -> Result<Local> {
    read(root).map(|config| config.local)
}

fn read(root: &Path) -> Result<Config> {
    let text = match fs::read(root.join(CONFIG)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(Config {
                version: VERSION,
                spaces: Vec::new(),
                local: Local::default(),
            });
        }
        result => result.with_context(|| format!("read {CONFIG}"))?,
    };
    let config: Config =
        serde_json::from_slice(&text).with_context(|| format!("unreadable {CONFIG}"))?;
    let unique = |key: fn(&Space) -> &str| {
        let mut keys: Vec<_> = config.spaces.iter().map(key).collect();
        keys.sort_unstable();
        keys.windows(2).all(|pair| pair[0] != pair[1])
    };
    ensure!(
        config.version == VERSION
            && config.spaces.iter().all(Space::is_valid)
            && unique(|space| &space.id)
            && unique(|space| &space.name)
            && config.local.is_valid(),
        "{CONFIG} is not valid"
    );
    Ok(config)
}

/// Replaces the file. The caller holds the store's lock.
fn save(root: &Path, config: &Config) -> Result<()> {
    write_atomic(
        &root.join(CONFIG),
        &serde_json::to_vec_pretty(config)?,
        0o600,
    )
}

/// Parses a size, such as `200gb`, into bytes.
pub fn parse_size(text: &str) -> Result<u64, String> {
    let error = || format!("invalid size {text:?}: use a whole number with mb, gb or tb");
    let split = text.find(|c: char| !c.is_ascii_digit()).ok_or_else(error)?;
    let (number, unit) = text.split_at(split);
    let unit: u64 = match unit.to_ascii_lowercase().as_str() {
        "mb" => 1_000_000,
        "gb" => 1_000_000_000,
        "tb" => 1_000_000_000_000,
        _ => return Err(error()),
    };
    number
        .parse::<u64>()
        .ok()
        .filter(|number| *number > 0)
        .and_then(|number| number.checked_mul(unit))
        .ok_or_else(error)
}

/// Like `parse_size`, or `none` for no limit.
pub fn parse_limit(text: &str) -> Result<Limit, String> {
    if text.eq_ignore_ascii_case("none") {
        return Ok(Limit(None));
    }
    parse_size(text).map(|bytes| Limit(Some(bytes)))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limit(pub Option<u64>);

/// Adds a space at a 1-based position, or after the others.
pub fn add(
    store: &Store,
    path: &Path,
    name: Option<String>,
    limit: Option<u64>,
    position: Option<usize>,
) -> Result<Space> {
    let parent = path
        .parent()
        .filter(|_| path.is_absolute())
        .context("use an absolute path to a folder, such as /Volumes/SSD/sublet")?;
    // Creating more would leave a plain folder where a disk belongs.
    let parent = parent
        .canonicalize()
        .with_context(|| format!("read {}", parent.display()))?;
    let path = parent.join(path.file_name().context("name a folder")?);
    let name = match name {
        Some(name) => name,
        None => default_name(&path),
    };
    ensure!(
        is_name(&name),
        "a name must have 1 to 32 lowercase letters, digits or -, and not be {LOCAL}; use --name"
    );
    ensure!(
        path.to_str()
            .is_some_and(|p| !p.chars().any(|c| c.is_control() || c == '\\')),
        "the path is not supported"
    );
    let stat = rustix::fs::statfs(&parent).context("read the disk")?;
    let kind: Vec<u8> = stat
        .f_fstypename
        .iter()
        .map(|c| *c as u8)
        .take_while(|c| *c != 0)
        .collect();
    ensure!(
        matches!(&kind[..], b"apfs" | b"hfs"),
        "the disk must be formatted as APFS or Mac OS Extended, and this is {}",
        String::from_utf8_lossy(&kind)
    );
    let _lock = store.lock()?;
    let mut config = read(store.root())?;
    let spaces = &mut config.spaces;
    ensure!(
        spaces.iter().all(|space| space.name != name),
        "there is already a space named {name}"
    );
    let check_apart = |path: &Path| -> Result<()> {
        for other in spaces.iter().map(|s| &*s.path).chain([store.root()]) {
            ensure!(
                !path.starts_with(other) && !other.starts_with(path),
                "{} overlaps {}",
                path.display(),
                other.display()
            );
        }
        Ok(())
    };
    check_apart(&path)?;
    ensure!(
        !path.is_symlink(),
        "{} is a link; use the folder itself",
        path.display()
    );
    // Setting up the top of a disk would change all of it.
    if let Ok(meta) = path.symlink_metadata() {
        ensure!(
            meta.dev() == parent.metadata()?.dev(),
            "{0} is a whole disk; use a folder on it, such as {0}/sublet",
            path.display()
        );
    }
    make_dir(&path)?;
    // Another name for the same folder would differ from what `lsof` prints.
    let path = path.canonicalize()?;
    check_apart(&path)?;
    let mut bytes = [0; 8];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    let id = format!("{:016x}", u64::from_ne_bytes(bytes));
    let space = Space {
        id,
        name,
        path,
        limit,
        max: None,
        min_free: None,
    };
    prepare(&space)?;
    let place = position.map_or(spaces.len(), |p| p.saturating_sub(1).min(spaces.len()));
    spaces.insert(place, space.clone());
    save(store.root(), &config)?;
    Ok(space)
}

/// Whether a folder has nothing of value.
fn is_clear(dir: &Path) -> Result<bool> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let kind = entry.file_type()?;
        // An interrupted write check leaves an empty folder.
        let clear = (name == ".DS_Store" && kind.is_file())
            || (name.starts_with(PROBE)
                && kind.is_dir()
                && fs::read_dir(entry.path())?.next().is_none());
        if !clear {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Sets up the folder. One that has anything else in it is refused.
fn prepare(space: &Space) -> Result<()> {
    let root = &space.path;
    for entry in fs::read_dir(root)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        // A space that was removed leaves these, and empty.
        let path = root.join(&name);
        let meta = fs::symlink_metadata(&path)?;
        let left = match &*name {
            "leases" | "trash" => {
                meta.is_dir() && meta.dev() == fs::metadata(root)?.dev() && is_clear(&path)?
            }
            ".metadata_never_index" => meta.is_file() && meta.len() == 0,
            "CACHEDIR.TAG" => {
                meta.is_file()
                    && meta.len() == store::MARKER_TEXT.len() as u64
                    && fs::read(&path)? == store::MARKER_TEXT.as_bytes()
            }
            MARKER => {
                meta.is_file()
                    && meta.len() == 17
                    && fs::read(&path)?.iter().enumerate().all(|(i, b)| {
                        if i == 16 {
                            *b == b'\n'
                        } else {
                            b.is_ascii_hexdigit()
                        }
                    })
            }
            _ => false,
        };
        ensure!(
            left || (name == ".DS_Store" && meta.is_file()),
            "{} has other files; use a new folder in it, such as {}",
            root.display(),
            root.join("sublet").display()
        );
    }
    fs::set_permissions(root, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    write_atomic(
        &root.join("CACHEDIR.TAG"),
        store::MARKER_TEXT.as_bytes(),
        0o600,
    )?;
    write_atomic(&root.join(".metadata_never_index"), b"", 0o600)?;
    make_dir(&space.leases())?;
    make_dir(&space.trash())?;
    crate::procs::in_use(&space.leases())
        .context("process checks do not work for this path; use a simpler one")?;
    write_atomic(&root.join(MARKER), space.marker().as_bytes(), 0o600)?;
    // This is slow, so do not wait for it.
    let _ = Command::new("/usr/bin/tmutil")
        .arg("addexclusion")
        .arg(root)
        // It must not keep the disk of the current folder busy.
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    space.check()
}

/// The volume's name, or the folder's.
fn default_name(path: &Path) -> String {
    let part = match path.strip_prefix("/Volumes") {
        Ok(rest) => rest.iter().next(),
        Err(_) => path.file_name(),
    };
    let mut name = String::new();
    for c in part.unwrap_or_default().to_string_lossy().chars() {
        if name.len() == 32 {
            break;
        }
        if c.is_ascii_alphanumeric() {
            name.push(c.to_ascii_lowercase());
        } else if !name.is_empty() && !name.ends_with('-') {
            name.push('-');
        }
    }
    name.trim_matches('-').into()
}

/// What `set` changes. Fields left out stay as they are.
#[derive(Default)]
pub struct Change {
    pub limit: Option<Limit>,
    /// A 1-based position.
    pub priority: Option<usize>,
    pub max: Option<Limit>,
    pub min_free: Option<Limit>,
}

/// Changes a space, or the settings of `local`.
pub fn set(store: &Store, name: &str, change: Change) -> Result<()> {
    let _lock = store.lock()?;
    let mut config = read(store.root())?;
    if name == LOCAL {
        if change.priority.is_some() {
            bail!("local always comes last");
        }
        let local = &mut config.local;
        for (field, value) in [
            (&mut local.limit, change.limit),
            (&mut local.min_free, change.min_free),
            (&mut local.max, change.max),
        ] {
            if let Some(Limit(value)) = value {
                *field = Some(value);
            }
        }
        return save(store.root(), &config);
    }
    let spaces = &mut config.spaces;
    let index = index(spaces, name)?;
    if let Some(Limit(limit)) = change.limit {
        spaces[index].limit = limit;
    }
    if let Some(Limit(max)) = change.max {
        spaces[index].max = max;
    }
    if let Some(Limit(floor)) = change.min_free {
        if let Some(floor) = floor {
            check_floor(&spaces[index].path, floor)?;
        }
        spaces[index].min_free = Some(floor);
    }
    if let Some(position) = change.priority {
        let space = spaces.remove(index);
        spaces.insert(position.saturating_sub(1).min(spaces.len()), space);
    }
    save(store.root(), &config)
}

/// Refuses a floor that the disk at `path` can never have free, which is
/// more likely a limit given as a floor. A disk that is not connected is
/// not checked.
fn check_floor(path: &Path, floor: u64) -> Result<()> {
    if let Ok(size) = disk_size(path) {
        ensure!(
            floor < size,
            "its disk holds {}, so it can never have {} free; --limit caps what its folders use",
            text::bytes(size),
            text::bytes(floor)
        );
    }
    Ok(())
}

/// Adds a space as `add` does, with a max per lease and a floor.
pub fn add_with(
    store: &Store,
    path: &Path,
    name: Option<String>,
    limit: Option<u64>,
    position: Option<usize>,
    max: Option<u64>,
    min_free: Option<Limit>,
) -> Result<Space> {
    // Checked first, so that a floor that is refused adds no space.
    if let (Some(Limit(Some(floor))), Some(parent)) = (min_free, path.parent()) {
        check_floor(parent, floor)?;
    }
    let space = add(store, path, name, limit, position)?;
    if max.is_some() || min_free.is_some() {
        let change = Change {
            max: max.map(|max| Limit(Some(max))),
            min_free,
            ..Default::default()
        };
        set(store, &space.name, change)?;
    }
    Ok(load(store.root())?
        .into_iter()
        .find(|added| added.id == space.id)
        .unwrap_or(space))
}

/// Gives a space a new name. Leases refer to spaces by ID, so they stay on it.
pub fn rename(store: &Store, name: &str, new: &str) -> Result<()> {
    ensure!(
        is_name(new),
        "a name must have 1 to 32 lowercase letters, digits or -, and not be {LOCAL}"
    );
    let _lock = store.lock()?;
    let mut config = read(store.root())?;
    let spaces = &mut config.spaces;
    let index = index(spaces, name)?;
    if name == new {
        return Ok(());
    }
    ensure!(
        spaces.iter().all(|space| space.name != new),
        "there is already a space named {new}"
    );
    spaces[index].name = new.into();
    save(store.root(), &config)
}

fn index(spaces: &[Space], name: &str) -> Result<usize> {
    spaces
        .iter()
        .position(|space| space.name == name)
        .with_context(|| format!("no storage space named {name:?}"))
}

/// Stops using a space. With `forget`, also drops the records of folders that
/// are still on it, and leaves those folders where they are.
pub fn remove(store: &Store, name: &str, forget: bool) -> Result<usize> {
    let _lock = store.lock()?;
    let mut config = read(store.root())?;
    let space = config.spaces.remove(index(&config.spaces, name)?);
    if !forget {
        space
            .check()
            .context("connect it, or use --forget to leave its folders there")?;
        let is_empty = |dir: PathBuf| run::limited(LIMIT, move || is_clear(&dir));
        store.forget_space(&space.id, false)?;
        ensure!(
            is_empty(space.trash())?,
            "its trash is not empty; run `sublet reap`, or use --forget to leave it there"
        );
        ensure!(
            is_empty(space.leases())?,
            "it has folders in leases that Sublet did not make; move them, or use --forget to \
             leave them there"
        );
    }
    let count = store.forget_space(&space.id, forget)?;
    // The records go first, because they need the space's path.
    save(store.root(), &config)?;
    // Scheduled cleanup no longer waits for it.
    if let Err(e) = pending::clear(store.root(), &space.id) {
        warn!("sublet: {e:#}");
    }
    if space.check().is_ok() {
        let _ = fs::remove_file(space.path.join(MARKER));
    }
    Ok(count)
}

/// Where each disk is mounted, as macOS knows it now, without asking a disk.
#[cfg(target_os = "macos")]
pub fn mounts() -> Result<Vec<PathBuf>> {
    use std::os::unix::ffi::OsStringExt;
    // SAFETY: without a buffer, the call only returns the number of disks.
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    let count = usize::try_from(count).map_err(|_| std::io::Error::last_os_error())?;
    // SAFETY: the struct is plain data, for which all zeros is valid.
    // A disk can be mounted between the calls, so there is room to spare.
    let mut stats: Vec<libc::statfs> = vec![unsafe { std::mem::zeroed() }; count + 16];
    let size = i32::try_from(std::mem::size_of_val(stats.as_slice()))?;
    // SAFETY: the call writes at most `size` bytes, the buffer's own size.
    let count = unsafe { libc::getfsstat(stats.as_mut_ptr(), size, libc::MNT_NOWAIT) };
    stats.truncate(usize::try_from(count).map_err(|_| std::io::Error::last_os_error())?);
    let path = |stat: &libc::statfs| {
        let name = stat.f_mntonname.iter().take_while(|c| **c != 0);
        PathBuf::from(std::ffi::OsString::from_vec(
            name.map(|c| *c as u8).collect(),
        ))
    };
    Ok(stats.iter().map(path).collect())
}

#[cfg(not(target_os = "macos"))]
pub fn mounts() -> Result<Vec<PathBuf>> {
    Ok(Vec::new())
}

/// How `list` shows a space's floor.
fn floor_line(min_free: Option<Option<u64>>) -> String {
    match min_free {
        Some(None) => "none".into(),
        Some(Some(floor)) => format!("{} free", text::bytes(floor)),
        None => format!("{} free (default)", text::bytes(RESERVE)),
    }
}

/// What a place used when it was last measured, when it cannot be now.
fn used_before(store: &Store, key: &str, e: &anyhow::Error, now: u64, unicode: bool) -> String {
    match crate::usage::last_place(store.root(), key) {
        Some((bytes, at)) if scan::is_too_slow(e) => format!(
            "{}, measured {} ago",
            text::bytes(bytes),
            crate::duration::format(now.saturating_sub(at))
        ),
        _ => text::clean(&format!("unknown, {e:#}"), unicode),
    }
}

pub fn list(store: &Store) -> Result<()> {
    let Config { spaces, local, .. } = read(store.root())?;
    let unicode = text::unicode();
    let now = scan::now();
    let blocks = crate::blocked::load(store, now);
    let since = crate::usage::mark(store.root());
    let mut measured = Vec::new();
    for (number, space) in spaces.iter().enumerate() {
        say!("{}. {}", number + 1, space.name);
        say!(
            "  path   {}",
            text::clean(&space.path.display().to_string(), unicode)
        );
        let mut checked = space.check();
        if checked.as_ref().is_err_and(access::any_denied)
            && access::request(&space.name, &space.path)?
        {
            checked = space.check();
        }
        match checked {
            Err(e) => say!("  state  {}", text::clean(&format!("{e:#}"), unicode)),
            Ok(()) => {
                let used = match store.used(Some(space), now) {
                    Ok(bytes) => {
                        measured.push((space.id.clone(), bytes));
                        text::bytes(bytes)
                    }
                    Err(e) => used_before(store, &space.id, &e, now, unicode),
                };
                say!("  used   {used}");
                if let Ok(free) = space.free() {
                    say!("  free   {}", text::bytes(free));
                }
            }
        }
        // This app's own refusal is the state above.
        let others = blocks
            .iter()
            .filter(|block| block.space == space.id && block.app != access::app_name());
        for block in others {
            let note = format!(
                "blocked for {} since {} ago. {}.",
                block.app,
                crate::duration::format(now.saturating_sub(block.since)),
                block.message
            );
            say!("  note   {}", text::clean(&note, unicode));
        }
        match space.limit {
            Some(limit) => say!("  limit  {}", text::bytes(limit)),
            None => say!("  limit  none"),
        }
        say!("  floor  {}", floor_line(space.min_free));
        if let Some(max) = space.max {
            say!("  max    {} per lease", text::bytes(max));
        }
    }
    say!("{}. {LOCAL}", spaces.len() + 1);
    say!(
        "  path   {}",
        text::clean(&store.root().display().to_string(), unicode)
    );
    let used = match store.used(None, now) {
        Ok(bytes) => {
            measured.push((crate::usage::LOCAL_KEY.into(), bytes));
            text::bytes(bytes)
        }
        Err(e) => used_before(store, crate::usage::LOCAL_KEY, &e, now, unicode),
    };
    say!("  used   {used}");
    crate::usage::record(store.root(), since, &measured, &[], now);
    if let Ok(free) = free(store.root()) {
        say!("  free   {}", text::bytes(free));
    }
    let size = |value: Option<u64>| value.map_or_else(|| "none".into(), text::bytes);
    let limit = size(local.limit(!spaces.is_empty()));
    match (local.limit, spaces.is_empty()) {
        (Some(_), _) => say!("  limit  {limit}"),
        (None, false) => say!("  limit  {limit} (default while other spaces exist)"),
        (None, true) => say!("  limit  {limit} (default)"),
    }
    match local.min_free {
        Some(None) => say!("  floor  none"),
        Some(Some(floor)) => say!("  floor  {} free", text::bytes(floor)),
        None => {
            if let Ok(disk) = disk_size(store.root()) {
                say!(
                    "  floor  {} free (default)",
                    text::bytes(local.min_free(disk))
                );
            }
        }
    }
    match (local.max, local.max()) {
        (_, None) => say!("  max    none"),
        (Some(_), Some(max)) => say!("  max    {} per lease", text::bytes(max)),
        (None, Some(max)) => say!("  max    {} per lease (default)", text::bytes(max)),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sizes() {
        assert_eq!(parse_size("200gb"), Ok(200_000_000_000));
        assert_eq!(parse_size("1TB"), Ok(1_000_000_000_000));
        assert_eq!(parse_limit("none"), Ok(Limit(None)));
        for bad in [
            "",
            "gb",
            "0gb",
            "1",
            "1.5gb",
            "-1gb",
            "99999999999999tb",
            "1kb",
        ] {
            assert!(parse_size(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn names_come_from_the_volume() {
        for (path, name) in [
            ("/Volumes/My SSD/sublet", "my-ssd"),
            ("/Users/x/fast", "fast"),
            ("/Volumes/é", ""),
        ] {
            assert_eq!(default_name(Path::new(path)), name);
        }
    }

    #[test]
    fn a_bad_list_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load(dir.path()).unwrap().is_empty());
        let good = r#"{"version":1,"spaces":[{"id":"0123456789abcdef","name":"a","path":"/a"}]}"#;
        fs::write(dir.path().join(CONFIG), good).unwrap();
        assert_eq!(load(dir.path()).unwrap().len(), 1);
        for bad in [
            "{".to_string(),
            good.replace("\"version\":1", "\"version\":2"),
            good.replace("0123456789abcdef", "../../etc/passwd"),
            good.replace("\"a\"", "\"local\""),
            good.replace("\"/a\"", "\"a\""),
            good.replace(
                "}]",
                "},{\"id\":\"0123456789abcdef\",\"name\":\"b\",\"path\":\"/b\"}]",
            ),
        ] {
            fs::write(dir.path().join(CONFIG), &bad).unwrap();
            assert!(load(dir.path()).is_err(), "{bad}");
        }
    }

    #[test]
    fn local_settings_are_optional() {
        let dir = tempfile::tempdir().unwrap();
        let good = r#"{"version":1,"spaces":[{"id":"0123456789abcdef","name":"a","path":"/a"}]}"#;
        fs::write(dir.path().join(CONFIG), good).unwrap();
        assert_eq!(load(dir.path()).unwrap().len(), 1);
        assert_eq!(load_local(dir.path()).unwrap(), Local::default());
        let set = good.replace("}]}", r#"}],"local":{"limit":null,"min_free":5000000}}"#);
        fs::write(dir.path().join(CONFIG), &set).unwrap();
        assert_eq!(load(dir.path()).unwrap().len(), 1);
        let local = load_local(dir.path()).unwrap();
        assert_eq!(local.limit, Some(None));
        assert_eq!(local.min_free, Some(Some(5_000_000)));
        assert_eq!(local.max, None);
        for bad in [
            set.replace("\"limit\"", "\"other\""),
            set.replace("null", "0"),
            good.replace("\"/a\"", "\"/a\",\"max\":0"),
        ] {
            fs::write(dir.path().join(CONFIG), &bad).unwrap();
            assert!(load(dir.path()).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_space_floor_is_optional() {
        let dir = tempfile::tempdir().unwrap();
        let good = r#"{"version":1,"spaces":[{"id":"0123456789abcdef","name":"a","path":"/a"}]}"#;
        fs::write(dir.path().join(CONFIG), good).unwrap();
        let space = &load(dir.path()).unwrap()[0];
        assert_eq!((space.min_free, space.min_free(RESERVE)), (None, RESERVE));
        for (floor, field, bytes) in [
            ("null", Some(None), 0),
            ("5000000", Some(Some(5_000_000)), 5_000_000),
        ] {
            let set = good.replace("\"/a\"", &format!("\"/a\",\"min_free\":{floor}"));
            fs::write(dir.path().join(CONFIG), &set).unwrap();
            let space = &load(dir.path()).unwrap()[0];
            assert_eq!((space.min_free, space.min_free(RESERVE)), (field, bytes));
        }
        let bad = good.replace("\"/a\"", "\"/a\",\"min_free\":0");
        fs::write(dir.path().join(CONFIG), &bad).unwrap();
        assert!(load(dir.path()).is_err(), "{bad}");
    }

    #[test]
    fn local_defaults() {
        let local = Local::default();
        assert_eq!(local.min_free(4_000_000_000_000), 100_000_000_000);
        assert_eq!(local.min_free(512_000_000_000), 51_200_000_000);
        assert_eq!(local.limit(true), Some(LOCAL_LIMIT));
        assert_eq!(local.limit(false), None);
        assert_eq!(local.max(), Some(LOCAL_MAX));
        let off = Local {
            limit: Some(None),
            min_free: Some(None),
            max: Some(None),
        };
        assert_eq!(off.limit(true), None);
        assert_eq!(off.min_free(4_000_000_000_000), 0);
        assert_eq!(off.max(), None);
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            version: VERSION,
            spaces: Vec::new(),
            local,
        };
        save(dir.path(), &config).unwrap();
        let text = fs::read_to_string(dir.path().join(CONFIG)).unwrap();
        assert!(!text.contains("local"), "{text}");
    }

    #[test]
    fn a_space_floor_is_set_when_added() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let store = Store::at(&base.join("home")).unwrap();
        let floor = Some(Limit(Some(5_000_000)));
        let a = add_with(
            &store,
            &base.join("a"),
            Some("a".into()),
            None,
            None,
            Some(9),
            floor,
        )
        .unwrap();
        assert_eq!((a.min_free, a.max), (Some(Some(5_000_000)), Some(9)));
        let none = Some(Limit(None));
        let b = add_with(
            &store,
            &base.join("b"),
            Some("b".into()),
            None,
            None,
            None,
            none,
        )
        .unwrap();
        assert_eq!(b.min_free, Some(None));
        let c = add_with(
            &store,
            &base.join("c"),
            Some("c".into()),
            None,
            None,
            None,
            None,
        )
        .unwrap();
        assert_eq!((c.min_free, c.max), (None, None));
        let saved: Vec<_> = load(store.root()).unwrap();
        assert_eq!(saved, [a.clone(), b, c]);
        // A floor that the disk can never have free adds nothing.
        let size = disk_size(&base).unwrap();
        let huge = Some(Limit(Some(size)));
        let error = add_with(
            &store,
            &base.join("d"),
            Some("d".into()),
            None,
            None,
            None,
            huge,
        )
        .unwrap_err();
        assert!(error.to_string().contains("--limit"), "{error}");
        assert_eq!(load(store.root()).unwrap().len(), 3);
        assert!(!base.join("d").exists());
        let change = Change {
            min_free: huge,
            ..Default::default()
        };
        assert!(set(&store, "a", change).is_err());
        assert_eq!(load(store.root()).unwrap()[0], a);
    }

    #[test]
    fn a_space_floor_is_listed() {
        assert_eq!(floor_line(None), "1.0 GB free (default)");
        assert_eq!(floor_line(Some(None)), "none");
        assert_eq!(floor_line(Some(Some(50_000_000_000))), "50.0 GB free");
    }

    #[test]
    fn local_settings_stay() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let store = Store::at(&base.join("home")).unwrap();
        let first = Change {
            priority: Some(1),
            ..Default::default()
        };
        let error = set(&store, LOCAL, first).unwrap_err();
        assert_eq!(error.to_string(), "local always comes last");
        let change = Change {
            limit: Some(Limit(None)),
            min_free: Some(Limit(Some(5_000_000))),
            max: Some(Limit(Some(7_000_000))),
            ..Default::default()
        };
        set(&store, LOCAL, change).unwrap();
        let local = Local {
            limit: Some(None),
            min_free: Some(Some(5_000_000)),
            max: Some(Some(7_000_000)),
        };
        assert_eq!(load_local(store.root()).unwrap(), local);
        let text = fs::read_to_string(store.root().join(CONFIG)).unwrap();
        assert!(text.contains("\"limit\": null"), "{text}");

        add(&store, &base.join("a"), Some("a".into()), None, None).unwrap();
        add(&store, &base.join("b"), Some("b".into()), None, None).unwrap();
        let floor = Change {
            min_free: Some(Limit(Some(1_000_000))),
            ..Default::default()
        };
        set(&store, "a", floor).unwrap();
        let a = &load(store.root()).unwrap()[0];
        assert_eq!(
            (a.min_free, a.min_free(RESERVE)),
            (Some(Some(1_000_000)), 1_000_000)
        );
        let max = Change {
            max: Some(Limit(Some(9_000_000))),
            ..Default::default()
        };
        set(&store, "a", max).unwrap();
        assert_eq!(load(store.root()).unwrap()[0].max, Some(9_000_000));
        rename(&store, "b", "c").unwrap();
        remove(&store, "c", false).unwrap();
        assert_eq!(load_local(store.root()).unwrap(), local);
        let none = Change {
            max: Some(Limit(None)),
            ..Default::default()
        };
        set(&store, "a", none).unwrap();
        assert_eq!(load(store.root()).unwrap()[0].max, None);
        assert_eq!(load_local(store.root()).unwrap(), local);
    }

    #[test]
    fn a_space_can_be_renamed() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let store = Store::at(&base.join("home")).unwrap();
        let one = add(&store, &base.join("one"), Some("one".into()), None, None).unwrap();
        add(&store, &base.join("two"), Some("two".into()), None, None).unwrap();
        for (from, to) in [("one", "two"), ("one", LOCAL), ("one", "Bad"), ("x", "y")] {
            assert!(rename(&store, from, to).is_err(), "{from} {to}");
        }
        rename(&store, "one", "one").unwrap();
        rename(&store, "one", "dev-boy").unwrap();
        let spaces = load(store.root()).unwrap();
        assert_eq!(spaces[0].name, "dev-boy");
        assert_eq!((&spaces[0].id, &spaces[0].path), (&one.id, &one.path));
        assert_eq!(spaces[1].name, "two");
        spaces[0].check().unwrap();
    }

    #[test]
    fn only_an_empty_or_new_folder_becomes_a_space() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let store = Store::at(&base.join("home")).unwrap();
        let add = |path: &Path, name: &str| add(&store, path, Some(name.into()), None, None);
        let full = base.join("full");
        fs::create_dir(&full).unwrap();
        fs::write(full.join("mine"), "x").unwrap();
        std::os::unix::fs::symlink(&full, base.join("link")).unwrap();
        for bad in [
            full.clone(),
            base.join("link"),
            base.join("missing/a"),
            base.join("home/a"),
            base.clone(),
            "relative".into(),
            "/".into(),
        ] {
            assert!(add(&bad, "a").is_err(), "{}", bad.display());
        }
        assert_eq!(fs::read_dir(&full).unwrap().count(), 1);
        // Files with Sublet's names are not written to, or through.
        for (number, entry) in [".metadata_never_index", "CACHEDIR.TAG", "leases", MARKER]
            .into_iter()
            .enumerate()
        {
            for linked in [false, true] {
                let path = base.join(format!("odd-{number}-{linked}"));
                fs::create_dir(&path).unwrap();
                let file = path.join(entry);
                let text = "not an ID, ok...\n";
                match linked {
                    true => std::os::unix::fs::symlink(full.join("mine"), &file).unwrap(),
                    false => fs::write(&file, text).unwrap(),
                }
                assert!(add(&path, "odd").is_err(), "{entry}");
                assert_eq!(
                    fs::read_to_string(&file).unwrap(),
                    if linked { "x" } else { text }
                );
                assert_eq!(fs::read_dir(&path).unwrap().count(), 1);
            }
        }
        let space = add(&base.join("a"), "a").unwrap();
        space.check_writable().unwrap();
        assert!(add(&base.join("b"), "a").is_err());
        assert!(add(&base.join("a"), "b").is_err());
        assert!(add(&base.join("a/sub"), "b").is_err());
        add(&base.join("b"), "b").unwrap();
        let change = Change {
            limit: Some(Limit(Some(5))),
            priority: Some(1),
            ..Default::default()
        };
        set(&store, "b", change).unwrap();
        let spaces = load(store.root()).unwrap();
        assert_eq!((&*spaces[0].name, spaces[0].limit), ("b", Some(5)));
        fs::create_dir(space.leases().join("unknown")).unwrap();
        assert!(remove(&store, "a", false).is_err());
        fs::remove_dir(space.leases().join("unknown")).unwrap();
        assert_eq!(remove(&store, "a", false).unwrap(), 0);
        if let Err(e) = add(&base.join("a"), "a") {
            panic!("adding the folder again failed: {e:#}");
        }
    }

    #[test]
    fn a_space_is_used_only_with_its_own_marker() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let store = Store::at(&base.join("home")).unwrap();
        let space = add(&store, &base.join("a"), None, None, None).unwrap();
        space.check().unwrap();
        fs::write(base.join("a").join(MARKER), "0123456789abcdef\n").unwrap();
        assert!(format!("{:#}", space.check().unwrap_err()).contains("another disk"));
        fs::rename(base.join("a"), base.join("b")).unwrap();
        assert!(format!("{:#}", space.check().unwrap_err()).contains("not connected"));
        fs::write(base.join("b").join(MARKER), space.marker()).unwrap();
        std::os::unix::fs::symlink(base.join("b"), base.join("a")).unwrap();
        assert!(format!("{:#}", space.check().unwrap_err()).contains("leads elsewhere"));
    }
}
