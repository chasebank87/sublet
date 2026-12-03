//! Reads a folder's size and last activity without changing either.

use anyhow::{Context, Result, bail};
use std::{
    collections::HashSet,
    fs, io,
    os::unix::fs::MetadataExt,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Timestamps further ahead than this are ignored.
pub const FUTURE_SLACK: u64 = 300;

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Scan {
    /// Latest plausible access, modification or change time, in Unix seconds.
    pub newest: u64,
    /// Allocated bytes, counting each inode once.
    pub bytes: u64,
}

impl Scan {
    fn see(&mut self, time: i64, now: u64) {
        let time = u64::try_from(time).unwrap_or(0);
        if time <= now + FUTURE_SLACK {
            self.newest = self.newest.max(time);
        }
    }
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs()
}

/// Walks `root` without following symlinks or leaving its file system. A folder
/// that cannot be read in full is an error, so that callers keep it.
pub fn scan(root: &Path, now: u64) -> Result<Scan> {
    let top = fs::symlink_metadata(root).with_context(|| format!("read {}", root.display()))?;
    if !top.is_dir() {
        bail!("{} is not a folder", root.display());
    }
    let mut result = Scan::default();
    result.see(top.ctime(), now);
    let mut linked = HashSet::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound && dir != root => continue,
            Err(e) => return Err(e).with_context(|| format!("read {}", dir.display())),
        };
        for entry in entries {
            let path = entry
                .with_context(|| format!("read {}", dir.display()))?
                .path();
            let meta = match fs::symlink_metadata(&path) {
                Ok(meta) => meta,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
            };
            if meta.dev() != top.dev() {
                bail!("{} is on another file system", path.display());
            }
            if meta.nlink() < 2 || meta.is_dir() || linked.insert(meta.ino()) {
                result.bytes += meta.blocks() * 512;
            }
            // The change time also catches files moved in with old times.
            result.see(meta.ctime(), now);
            if meta.is_dir() {
                pending.push(path);
            } else if meta.is_file() {
                result.see(meta.mtime(), now);
                result.see(meta.atime(), now);
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::{File, FileTimes},
        os::unix::fs::symlink,
        process::Command,
    };

    fn set(path: &Path, atime: u64, mtime: u64) {
        let at = |s| UNIX_EPOCH + Duration::from_secs(s);
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(
                FileTimes::new()
                    .set_accessed(at(atime))
                    .set_modified(at(mtime)),
            )
            .unwrap();
    }

    #[test]
    fn takes_the_latest_plausible_time() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        fs::write(&file, "x").unwrap();
        let start = now();
        set(&file, start + 5_000, start + 4_000);
        assert_eq!(
            scan(dir.path(), start + 6_000).unwrap().newest,
            start + 5_000
        );
        assert_eq!(
            scan(dir.path(), start + 4_000).unwrap().newest,
            start + 4_000
        );
        assert!(scan(dir.path(), start).unwrap().newest <= start + 60);
    }

    #[test]
    fn moved_in_files_count_as_use() {
        let dir = tempfile::tempdir().unwrap();
        let start = now();
        let file = dir.path().join("f");
        fs::write(&file, "x").unwrap();
        set(&file, 1_000, 2_000);
        assert!(scan(dir.path(), start + 10).unwrap().newest >= start);
    }

    #[test]
    fn does_not_follow_symlinks() {
        let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fs::write(other.path().join("f"), vec![0; 1 << 20]).unwrap();
        symlink(other.path(), dir.path().join("link")).unwrap();
        let result = scan(dir.path(), now()).unwrap();
        assert!(result.bytes < 1 << 20);
        assert!(scan(&dir.path().join("link"), now()).is_err());
    }

    #[test]
    fn counts_hard_links_once_and_ignores_its_own_reads() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f");
        fs::write(&file, vec![1; 1 << 20]).unwrap();
        fs::hard_link(&file, dir.path().join("g")).unwrap();
        set(&file, 10, 20);
        let first = scan(dir.path(), now()).unwrap();
        assert!(first.bytes < 2 << 20);
        assert_eq!(scan(dir.path(), now()).unwrap(), first);
    }

    #[test]
    fn execution_counts_as_use() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("run");
        fs::copy("/bin/echo", &program).unwrap();
        // macOS kills a copied system program unless it is signed again.
        let sign = Command::new("/usr/bin/codesign")
            .args(["-f", "-s", "-"])
            .arg(&program)
            .output();
        assert!(sign.unwrap().status.success());
        set(&program, 1_000, 2_000);
        assert!(Command::new(&program).output().unwrap().status.success());
        let meta = fs::metadata(&program).unwrap();
        assert!(meta.atime() + 60 > now() as i64);
    }

    #[test]
    fn reports_unreadable_folders() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let locked = dir.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        assert!(scan(dir.path(), now()).is_err());
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    }
}
