//! Storage spaces: other disks that leased folders can live on.
//!
//! Records stay in the sublet folder. A space holds only leased folders and
//! trash, and is used only while its own ID can be read there.

use crate::{
    access, run, scan,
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
/// A disk with less free space than this takes no more folders.
#[cfg_attr(test, expect(dead_code))]
pub const RESERVE: u64 = 1_000_000_000;
pub const LOCAL: &str = "local";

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
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    version: u32,
    /// The most preferred first. The sublet folder itself comes last.
    spaces: Vec<Space>,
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

    /// Fails unless this space's own disk is there.
    pub fn check(&self) -> Result<()> {
        let space = self.clone();
        run::limited(LIMIT, move || space.check_now())
            .with_context(|| format!("storage space {} is not available", self.name))
    }

    fn check_now(&self) -> Result<()> {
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
    }

    pub fn free(&self) -> Result<u64> {
        free(&self.path)
    }

    fn is_valid(&self) -> bool {
        self.id.len() == 16
            && self.id.bytes().all(|b| b.is_ascii_hexdigit())
            && is_name(&self.name)
            && self.path.is_absolute()
    }
}

/// Free bytes on the disk that has `path`.
pub fn free(path: &Path) -> Result<u64> {
    let path = path.to_path_buf();
    run::limited(LIMIT, move || {
        // `statvfs` cannot count the blocks of a large disk.
        let stat = rustix::fs::statfs(&path)?;
        Ok(stat.f_bavail.saturating_mul(stat.f_bsize.into()))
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
    let text = match fs::read(root.join(CONFIG)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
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
            && unique(|space| &space.name),
        "{CONFIG} is not valid"
    );
    Ok(config.spaces)
}

/// Replaces the list. The caller holds the store's lock.
pub fn save(root: &Path, spaces: Vec<Space>) -> Result<()> {
    let config = Config {
        version: VERSION,
        spaces,
    };
    write_atomic(
        &root.join(CONFIG),
        &serde_json::to_vec_pretty(&config)?,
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
    let mut spaces = load(store.root())?;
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
    };
    prepare(&space)?;
    let place = position.map_or(spaces.len(), |p| p.saturating_sub(1).min(spaces.len()));
    spaces.insert(place, space.clone());
    save(store.root(), spaces)?;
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

/// Changes a space's limit or position.
pub fn set(store: &Store, name: &str, limit: Option<Limit>, position: Option<usize>) -> Result<()> {
    let _lock = store.lock()?;
    let mut spaces = load(store.root())?;
    let index = index(&spaces, name)?;
    if let Some(Limit(limit)) = limit {
        spaces[index].limit = limit;
    }
    if let Some(position) = position {
        let space = spaces.remove(index);
        spaces.insert(position.saturating_sub(1).min(spaces.len()), space);
    }
    save(store.root(), spaces)
}

/// Gives a space a new name. Leases refer to spaces by ID, so they stay on it.
pub fn rename(store: &Store, name: &str, new: &str) -> Result<()> {
    ensure!(
        is_name(new),
        "a name must have 1 to 32 lowercase letters, digits or -, and not be {LOCAL}"
    );
    let _lock = store.lock()?;
    let mut spaces = load(store.root())?;
    let index = index(&spaces, name)?;
    if name == new {
        return Ok(());
    }
    ensure!(
        spaces.iter().all(|space| space.name != new),
        "there is already a space named {new}"
    );
    spaces[index].name = new.into();
    save(store.root(), spaces)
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
    let mut spaces = load(store.root())?;
    let space = spaces.remove(index(&spaces, name)?);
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
    save(store.root(), spaces)?;
    if space.check().is_ok() {
        let _ = fs::remove_file(space.path.join(MARKER));
    }
    Ok(count)
}

pub fn list(store: &Store) -> Result<()> {
    let spaces = load(store.root())?;
    let unicode = text::unicode();
    let now = scan::now();
    let blocks = crate::blocked::load(store, now);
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
                let used = match store.used(space, scan::now()) {
                    Ok(bytes) => text::bytes(bytes),
                    Err(e) => text::clean(&format!("unknown, {e:#}"), unicode),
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
    }
    say!("{}. {LOCAL}", spaces.len() + 1);
    say!(
        "  path   {}",
        text::clean(&store.root().display().to_string(), unicode)
    );
    if let Ok(free) = free(store.root()) {
        say!("  free   {}", text::bytes(free));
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
        set(&store, "b", Some(Limit(Some(5))), Some(1)).unwrap();
        let spaces = load(store.root()).unwrap();
        assert_eq!((&*spaces[0].name, spaces[0].limit), ("b", Some(5)));
        fs::create_dir(space.leases().join("unknown")).unwrap();
        assert!(remove(&store, "a", false).is_err());
        fs::remove_dir(space.leases().join("unknown")).unwrap();
        assert_eq!(remove(&store, "a", false).unwrap(), 0);
        assert!(add(&base.join("a"), "a").is_ok());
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
