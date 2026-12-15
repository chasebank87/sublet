//! Reads a folder's size and last activity without changing either.

use anyhow::Result;
use std::{
    path::Path,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Whether this process walks in the background, as cleanup and the
/// dashboard do. Their walks then yield the disk to other programs.
static BACKGROUND: AtomicBool = AtomicBool::new(false);
/// Walks that someone waits for now, such as one under the lock that
/// `lease` waits for. Those are never throttled.
static URGENT: AtomicUsize = AtomicUsize::new(0);

/// Makes this process's walks yield the disk to other programs. `lease` and
/// `list` never call this: they wait for their walks, and throttled reads can
/// wait seconds behind a build that reads and writes a lot.
pub fn walk_in_background() {
    BACKGROUND.store(true, Ordering::Relaxed);
}

/// Runs `work`, whose walks are not throttled, because someone waits for
/// them.
pub fn urgent<T>(work: impl FnOnce() -> T) -> T {
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            URGENT.fetch_sub(1, Ordering::Relaxed);
        }
    }
    URGENT.fetch_add(1, Ordering::Relaxed);
    let _done = Done;
    work()
}

fn throttles() -> bool {
    BACKGROUND.load(Ordering::Relaxed) && URGENT.load(Ordering::Relaxed) == 0
}

/// The disk priority of the current thread, as `setiopolicy_np(3)` sets it.
#[cfg(target_os = "macos")]
mod priority {
    use std::ffi::c_int;

    // Missing from the `libc` crate. From `<sys/resource.h>`.
    unsafe extern "C" {
        fn getiopolicy_np(iotype: c_int, scope: c_int) -> c_int;
        fn setiopolicy_np(iotype: c_int, scope: c_int, policy: c_int) -> c_int;
    }
    const IOPOL_TYPE_DISK: c_int = 0;
    const IOPOL_SCOPE_THREAD: c_int = 1;
    const IOPOL_THROTTLE: c_int = 3;

    /// Keeps the thread throttled, and restores its policy when dropped.
    pub struct Throttled(Option<c_int>);

    impl Throttled {
        /// Throttles the thread's disk reads while a background walk runs.
        pub fn begin() -> Self {
            if !super::throttles() {
                return Self(None);
            }
            // SAFETY: both calls only read or set the calling thread's policy.
            let old = unsafe { getiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_THREAD) };
            if old < 0 {
                return Self(None);
            }
            // SAFETY: as above.
            let set =
                unsafe { setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_THREAD, IOPOL_THROTTLE) };
            #[cfg(test)]
            if set == 0 {
                tests::BEGUN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            Self((set == 0).then_some(old))
        }

        #[cfg(test)]
        pub fn current() -> c_int {
            // SAFETY: it only reads the calling thread's policy.
            unsafe { getiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_THREAD) }
        }
    }

    impl Drop for Throttled {
        fn drop(&mut self) {
            if let Some(old) = self.0 {
                // SAFETY: it only sets the calling thread's policy.
                unsafe { setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_THREAD, old) };
            }
        }
    }

    #[cfg(test)]
    pub(super) mod tests {
        use super::*;
        use std::{
            env,
            process::Command,
            sync::atomic::{AtomicUsize, Ordering},
            thread,
        };

        /// How many times `begin` throttled a thread.
        pub static BEGUN: AtomicUsize = AtomicUsize::new(0);

        /// Runs `throttling_in_its_own_process`, which changes flags that
        /// the whole process shares.
        #[test]
        fn a_background_walk_is_throttled_and_restored() {
            let output = Command::new(env::current_exe().unwrap())
                .args([
                    "--exact",
                    "--ignored",
                    "--nocapture",
                    "scan::priority::tests::throttling_in_its_own_process",
                ])
                .env("SUBLET_TEST_PRIORITY", "1")
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{text}");
            assert!(text.contains("1 passed"), "{text}");
        }

        #[test]
        #[ignore = "run by a_background_walk_is_throttled_and_restored"]
        fn throttling_in_its_own_process() {
            assert!(env::var_os("SUBLET_TEST_PRIORITY").is_some());
            // A thread of its own, because the setting is per thread.
            thread::spawn(|| {
                let before = Throttled::current();
                assert!(before >= 0);
                assert_ne!(before, IOPOL_THROTTLE);
                // Not in the background, as for `lease`: nothing changes.
                let walk = Throttled::begin();
                assert_eq!(Throttled::current(), before);
                drop(walk);
                super::super::walk_in_background();
                // In the background, a walk is throttled, and the old
                // policy comes back after it.
                let walk = Throttled::begin();
                assert_eq!(Throttled::current(), IOPOL_THROTTLE);
                drop(walk);
                assert_eq!(Throttled::current(), before);
                // A walk that someone waits for is not.
                super::super::urgent(|| {
                    let walk = Throttled::begin();
                    assert_eq!(Throttled::current(), before);
                    drop(walk);
                });
                // The walk itself throttles its threads, unless urgent.
                let dir = tempfile::tempdir().unwrap();
                std::fs::write(dir.path().join("a"), "a").unwrap();
                let begun = BEGUN.load(Ordering::Relaxed);
                super::super::scan(dir.path(), 0).unwrap();
                assert!(BEGUN.load(Ordering::Relaxed) > begun);
                assert_eq!(Throttled::current(), before);
                let begun = BEGUN.load(Ordering::Relaxed);
                super::super::urgent(|| super::super::scan(dir.path(), 0)).unwrap();
                assert_eq!(BEGUN.load(Ordering::Relaxed), begun);
            })
            .join()
            .unwrap();
        }
    }
}

/// Timestamps further ahead than this are ignored.
pub const FUTURE_SLACK: u64 = 300;

#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Scan {
    /// Latest plausible access, modification or change time, in Unix seconds.
    pub newest: u64,
    /// Allocated bytes, counting each inode once.
    pub bytes: u64,
    /// The part of `bytes` that deleting the folder gives back to the disk.
    /// It leaves out an inode that is also linked from outside the folder,
    /// and on macOS the blocks a file may share with a clone, such as one
    /// copied from a package cache.
    pub own: u64,
}

impl Scan {
    fn see(&mut self, time: i64, now: u64) {
        let time = u64::try_from(time).unwrap_or(0);
        if time <= now + FUTURE_SLACK {
            self.newest = self.newest.max(time);
        }
    }
}

/// A walk that ran out of time. The disk was still answering, so this does
/// not mean that the disk is away.
#[derive(Debug, Default)]
pub struct TooSlow {
    /// The latest time that the walk saw before it stopped. The folder was
    /// used then or later.
    pub newest: u64,
}

impl std::fmt::Display for TooSlow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("measuring took too long")
    }
}

impl std::error::Error for TooSlow {}

/// Whether `error` comes from a walk that ran out of time.
pub fn is_too_slow(error: &anyhow::Error) -> bool {
    seen_before_stop(error).is_some()
}

/// The latest time that a walk saw before it ran out of time, if `error`
/// comes from one.
pub fn seen_before_stop(error: &anyhow::Error) -> Option<u64> {
    let slow = error.chain().find_map(|e| e.downcast_ref::<TooSlow>())?;
    Some(slow.newest)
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
    #[cfg(target_os = "macos")]
    return bulk::scan(root, now, None);
    #[cfg(not(target_os = "macos"))]
    return walk(root, now);
}

/// Like `scan`, but gives up at `deadline`. A caller that stops waiting then
/// leaves no threads that start on new folders.
pub fn scan_until(root: &Path, now: u64, deadline: std::time::Instant) -> Result<Scan> {
    #[cfg(target_os = "macos")]
    return bulk::scan(root, now, Some(deadline));
    #[cfg(not(target_os = "macos"))]
    return {
        let _ = deadline;
        walk(root, now)
    };
}

/// The plain walk: one `lstat` per entry on one thread. Tests check the macOS
/// walk against it.
#[cfg(any(test, not(target_os = "macos")))]
fn walk(root: &Path, now: u64) -> Result<Scan> {
    use anyhow::{Context, bail};
    use std::{fs, io, os::unix::fs::MetadataExt};
    let top = fs::symlink_metadata(root).with_context(|| format!("read {}", root.display()))?;
    if !top.is_dir() {
        bail!("{} is not a folder", root.display());
    }
    let mut result = Scan::default();
    result.see(top.ctime(), now);
    // Each inode with more than one link: its bytes, links and links seen.
    let mut linked = std::collections::HashMap::new();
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
            let bytes = meta.blocks() * 512;
            if meta.nlink() < 2 || meta.is_dir() {
                result.bytes += bytes;
                result.own += bytes;
            } else {
                let (_, _, seen) = linked.entry(meta.ino()).or_insert((bytes, meta.nlink(), 0));
                *seen += 1;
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
    for (bytes, links, seen) in linked.into_values() {
        result.bytes += bytes;
        if seen >= links {
            result.own += bytes;
        }
    }
    Ok(result)
}

/// The macOS walk. Threads share a queue of folders and read each one with
/// `getattrlistbulk(2)`, which returns many entries' attributes per call
/// instead of one `lstat` each. It counts what `walk` counts, and it also
/// leaves blocks shared with clones out of `own`, which `lstat` cannot see.
#[cfg(target_os = "macos")]
mod bulk {
    use super::Scan;
    use anyhow::{Context, Result, anyhow, bail};
    use rustix::{
        fd::{AsRawFd, OwnedFd},
        fs::{AtFlags, FileType, Mode, OFlags},
        io::Errno,
    };
    use std::{
        collections::HashMap,
        ffi::{CStr, OsStr},
        fs, io,
        os::unix::{ffi::OsStrExt, fs::MetadataExt},
        path::{Path, PathBuf},
        sync::{Condvar, Mutex},
        thread,
        time::Instant,
    };

    /// Missing from the `libc` crate: a per-entry error code, packed right
    /// after the set of returned attributes.
    const ATTR_CMN_ERROR: u32 = 0x2000_0000;
    /// `enum vtype` values from `<sys/vnode.h>`.
    const VREG: u32 = 1;
    const VDIR: u32 = 2;
    const COMMON: u32 = libc::ATTR_CMN_RETURNED_ATTRS
        | ATTR_CMN_ERROR
        | libc::ATTR_CMN_NAME
        | libc::ATTR_CMN_DEVID
        | libc::ATTR_CMN_OBJTYPE
        | libc::ATTR_CMN_MODTIME
        | libc::ATTR_CMN_CHGTIME
        | libc::ATTR_CMN_ACCTIME
        | libc::ATTR_CMN_FILEID;
    const DIR: u32 = libc::ATTR_DIR_MOUNTSTATUS | libc::ATTR_DIR_ALLOCSIZE;
    const FILE: u32 = libc::ATTR_FILE_LINKCOUNT | libc::ATTR_FILE_ALLOCSIZE;
    /// From `<sys/attr.h>`: asks for the extended common attributes, which
    /// take the place of the fork attributes.
    const FSOPT_ATTR_CMN_EXTENDED: u64 = 0x20;
    /// The bytes that deleting the file would free now: not those shared
    /// with a clone, and not those a snapshot holds.
    const ATTR_CMNEXT_PRIVATESIZE: u32 = 0x08;
    const ATTR_CMNEXT_EXT_FLAGS: u32 = 0x200;
    /// From `<sys/stat.h>`: the file may share blocks with another file.
    const EF_MAY_SHARE_BLOCKS: u64 = 0x01;
    /// Only APFS answers these. Other file systems leave them out.
    const EXTENDED: u32 = ATTR_CMNEXT_PRIVATESIZE | ATTR_CMNEXT_EXT_FLAGS;
    /// Room for about a thousand entries per call.
    const BUFFER: usize = 128 << 10;
    /// Room for about 250 entries, for a walk with a deadline. On a busy disk
    /// a call can wait for each entry, and the deadline is checked between
    /// calls.
    const SHORT_BUFFER: usize = 32 << 10;
    const THREADS: usize = 8;

    /// What `walk` reads from `lstat` for one entry.
    struct Entry {
        dev: i32,
        kind: Kind,
        ino: u64,
        nlink: u64,
        bytes: u64,
        /// The part of `bytes` that is not shared with a clone.
        own: u64,
        ctime: i64,
        mtime: i64,
        atime: i64,
    }

    #[derive(PartialEq)]
    enum Kind {
        Dir,
        File,
        Other,
    }

    /// An inode with more than one link.
    struct Linked {
        bytes: u64,
        own: u64,
        links: u64,
        /// How many of its links the walk found.
        seen: u64,
    }

    /// One thread's share of the result.
    #[derive(Default)]
    struct Tally {
        scan: Scan,
        /// Each inode with more than one link.
        linked: HashMap<u64, Linked>,
    }

    impl Tally {
        fn add(&mut self, entry: &Entry, now: u64) {
            if entry.nlink < 2 || entry.kind == Kind::Dir {
                self.scan.bytes += entry.bytes;
                self.scan.own += entry.own;
            } else {
                self.link(entry.ino, entry.bytes, entry.own, entry.nlink, 1);
            }
            // The change time also catches files moved in with old times.
            self.scan.see(entry.ctime, now);
            if entry.kind == Kind::File {
                self.scan.see(entry.mtime, now);
                self.scan.see(entry.atime, now);
            }
        }

        fn link(&mut self, ino: u64, bytes: u64, own: u64, links: u64, seen: u64) {
            let linked = self.linked.entry(ino).or_insert(Linked {
                bytes,
                own,
                links,
                seen: 0,
            });
            linked.seen += seen;
        }

        /// Adds in each linked inode once. Deleting the folder frees one only
        /// when the folder holds all its links.
        fn finish(self) -> Scan {
            let mut scan = self.scan;
            for linked in self.linked.values() {
                scan.bytes += linked.bytes;
                if linked.seen >= linked.links {
                    scan.own += linked.own;
                }
            }
            scan
        }
    }

    /// Folders waiting to be read, shared by the threads.
    struct Queue {
        state: Mutex<State>,
        ready: Condvar,
        deadline: Option<Instant>,
    }

    struct State {
        dirs: Vec<PathBuf>,
        /// Threads reading a folder, which may add more.
        busy: usize,
        error: Option<anyhow::Error>,
    }

    impl Queue {
        /// The next folder, or `None` once all are read or one failed.
        fn take(&self) -> Option<PathBuf> {
            let mut state = self.state.lock().unwrap();
            loop {
                if state.error.is_some() {
                    return None;
                }
                if let Some(deadline) = self.deadline
                    && Instant::now() >= deadline
                {
                    state.error = Some(super::TooSlow::default().into());
                    self.ready.notify_all();
                    return None;
                }
                if let Some(dir) = state.dirs.pop() {
                    state.busy += 1;
                    return Some(dir);
                }
                if state.busy == 0 {
                    return None;
                }
                state = match self.deadline {
                    Some(deadline) => {
                        let left = deadline.saturating_duration_since(Instant::now());
                        self.ready.wait_timeout(state, left).unwrap().0
                    }
                    None => self.ready.wait(state).unwrap(),
                };
            }
        }

        /// Ends a `take` with the folders it found, or its error.
        fn done(&self, found: Result<Vec<PathBuf>>) {
            let mut state = self.state.lock().unwrap();
            state.busy -= 1;
            match found {
                Ok(dirs) => state.dirs.extend(dirs),
                Err(e) => {
                    state.error.get_or_insert(e);
                }
            }
            drop(state);
            self.ready.notify_all();
        }
    }

    pub fn scan(root: &Path, now: u64, deadline: Option<Instant>) -> Result<Scan> {
        #[cfg(test)]
        crate::space::touch(root);
        let _throttled = super::priority::Throttled::begin();
        let top = fs::symlink_metadata(root).with_context(|| format!("read {}", root.display()))?;
        if !top.is_dir() {
            bail!("{} is not a folder", root.display());
        }
        // `dev_t` is an `i32`, which `MetadataExt::dev` widens.
        let dev = top.dev() as i32;
        let mut tally = Tally::default();
        tally.scan.see(top.ctime(), now);
        let size = if deadline.is_some() {
            SHORT_BUFFER
        } else {
            BUFFER
        };
        let mut buf = vec![0; size];
        let mut dirs = Vec::new();
        if let Err(e) = read(
            root, true, dev, now, deadline, &mut buf, &mut tally, &mut dirs,
        ) {
            return Err(with_newest(e, tally.scan.newest));
        }
        if dirs.is_empty() {
            return Ok(tally.finish());
        }
        let queue = Queue {
            state: Mutex::new(State {
                dirs,
                busy: 0,
                error: None,
            }),
            ready: Condvar::new(),
            deadline,
        };
        let threads = thread::available_parallelism().map_or(1, |n| n.get().min(THREADS));
        let tallies: Vec<Tally> = thread::scope(|s| {
            let workers: Vec<_> = (0..threads)
                .map(|_| {
                    s.spawn(|| {
                        let _throttled = super::priority::Throttled::begin();
                        let mut tally = Tally::default();
                        let mut buf = vec![0; size];
                        while let Some(dir) = queue.take() {
                            let mut found = Vec::new();
                            let read = read(
                                &dir, false, dev, now, deadline, &mut buf, &mut tally, &mut found,
                            );
                            queue.done(read.map(|()| found));
                        }
                        tally
                    })
                })
                .collect();
            workers.into_iter().map(|w| w.join().unwrap()).collect()
        });
        if let Some(e) = queue.state.into_inner().unwrap().error {
            let seen = tallies.iter().map(|tally| tally.scan.newest).max();
            return Err(with_newest(e, tally.scan.newest.max(seen.unwrap_or(0))));
        }
        for other in tallies {
            tally.scan.newest = tally.scan.newest.max(other.scan.newest);
            tally.scan.bytes += other.scan.bytes;
            tally.scan.own += other.scan.own;
            for (ino, linked) in other.linked {
                tally.link(ino, linked.bytes, linked.own, linked.links, linked.seen);
            }
        }
        Ok(tally.finish())
    }

    /// Adds what the walk saw to the error of one that ran out of time.
    fn with_newest(error: anyhow::Error, newest: u64) -> anyhow::Error {
        match super::is_too_slow(&error) {
            true => super::TooSlow { newest }.into(),
            false => error,
        }
    }

    /// Reads one folder's entries into `tally` and lists its subfolders in
    /// `dirs`. A subfolder that is gone is skipped, as in `walk`. A folder
    /// with many entries on a slow disk can take many seconds, so `deadline`
    /// is checked after each batch of entries, not only between folders.
    #[allow(clippy::too_many_arguments)]
    fn read(
        dir: &Path,
        top: bool,
        dev: i32,
        now: u64,
        deadline: Option<Instant>,
        buf: &mut [u8],
        tally: &mut Tally,
        dirs: &mut Vec<PathBuf>,
    ) -> Result<()> {
        let context = || format!("read {}", dir.display());
        // A subfolder was a folder to `lstat`; if it has since become a
        // symlink, opening it fails rather than following it.
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let flags = if top { flags } else { flags | OFlags::NOFOLLOW };
        let fd = match rustix::fs::open(dir, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::NOENT) if !top => return Ok(()),
            Err(e) => return Err(io::Error::from(e)).with_context(context),
        };
        let mut list = libc::attrlist {
            bitmapcount: libc::ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: COMMON,
            volattr: 0,
            dirattr: DIR,
            fileattr: FILE,
            forkattr: EXTENDED,
        };
        loop {
            // SAFETY: `list` is a valid `attrlist`, and the call writes at
            // most `buf.len()` bytes into `buf`.
            let count = unsafe {
                libc::getattrlistbulk(
                    fd.as_raw_fd(),
                    (&raw mut list).cast(),
                    buf.as_mut_ptr().cast(),
                    buf.len(),
                    FSOPT_ATTR_CMN_EXTENDED,
                )
            };
            if count < 0 {
                return Err(io::Error::last_os_error()).with_context(context);
            }
            if count == 0 {
                return Ok(());
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(super::TooSlow::default().into());
            }
            let mut at = 0;
            for _ in 0..count {
                let record = Record::new(buf, at).with_context(context)?;
                at += record.data.len();
                let name = record.name().with_context(context)?;
                let path = || dir.join(OsStr::from_bytes(name.to_bytes()));
                let entry = match record.entry() {
                    Some(entry) => entry,
                    None => match stat(&fd, name) {
                        Ok(entry) => entry,
                        Err(Errno::NOENT) => continue,
                        Err(e) => {
                            return Err(io::Error::from(e))
                                .with_context(|| format!("read {}", path().display()));
                        }
                    },
                };
                if entry.dev != dev {
                    bail!("{} is on another file system", path().display());
                }
                tally.add(&entry, now);
                if entry.kind == Kind::Dir {
                    dirs.push(path());
                }
            }
        }
    }

    /// `lstat` of one entry, for anything the bulk call did not answer.
    fn stat(dir: &OwnedFd, name: &CStr) -> Result<Entry, Errno> {
        let meta = rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let kind = match FileType::from_raw_mode(meta.st_mode) {
            FileType::Directory => Kind::Dir,
            FileType::RegularFile => Kind::File,
            _ => Kind::Other,
        };
        let bytes = u64::try_from(meta.st_blocks).unwrap_or(0) * 512;
        Ok(Entry {
            dev: meta.st_dev,
            kind,
            ino: meta.st_ino,
            nlink: meta.st_nlink.into(),
            bytes,
            own: bytes,
            ctime: meta.st_ctime,
            mtime: meta.st_mtime,
            atime: meta.st_atime,
        })
    }

    /// One entry's packed attributes, laid out as `getattrlist(2)` describes:
    /// a length, the set of attributes returned, then each returned attribute
    /// in bit order. Values are not aligned, so they are copied out.
    struct Record<'a> {
        data: &'a [u8],
        common: u32,
        dir: u32,
        file: u32,
        extended: u32,
        /// Where the next attribute starts.
        at: usize,
    }

    fn malformed() -> anyhow::Error {
        anyhow!("malformed directory listing")
    }

    impl<'a> Record<'a> {
        fn new(buf: &'a [u8], at: usize) -> Result<Self> {
            let len = buf.get(at..at + 4).ok_or_else(malformed)?;
            let len = u32::from_ne_bytes(len.try_into().unwrap()) as usize;
            let data = buf.get(at..at + len).ok_or_else(malformed)?;
            let mut record = Record {
                data,
                common: 0,
                dir: 0,
                file: 0,
                extended: 0,
                at: 4,
            };
            // `attribute_set_t`: common, volume, directory, file, and fork,
            // which holds the extended common attributes.
            let mut set = || record.u32().ok_or_else(malformed);
            let [common, _, dir, file, extended] = [set()?, set()?, set()?, set()?, set()?];
            (record.common, record.dir, record.file) = (common, dir, file);
            record.extended = extended;
            if len == 0 || common & libc::ATTR_CMN_NAME == 0 {
                return Err(malformed());
            }
            Ok(record)
        }

        fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
            let bytes = self.data.get(self.at..self.at.checked_add(N)?)?;
            self.at += N;
            bytes.try_into().ok()
        }

        fn u32(&mut self) -> Option<u32> {
            self.take().map(u32::from_ne_bytes)
        }

        fn u64(&mut self) -> Option<u64> {
            self.take().map(u64::from_ne_bytes)
        }

        /// The seconds of a `struct timespec`.
        fn time(&mut self) -> Option<i64> {
            let seconds = self.take().map(i64::from_ne_bytes)?;
            self.take::<8>()?;
            Some(seconds)
        }

        /// The entry's name, which its `attrreference_t` locates relative to
        /// itself. It follows the attribute set and any error code.
        fn name(&self) -> Result<&'a CStr> {
            let at = if self.common & ATTR_CMN_ERROR != 0 {
                28
            } else {
                24
            };
            let field =
                |at: usize| -> Option<[u8; 4]> { self.data.get(at..at + 4)?.try_into().ok() };
            let offset = field(at).map(i32::from_ne_bytes).ok_or_else(malformed)?;
            let len = field(at + 4)
                .map(u32::from_ne_bytes)
                .ok_or_else(malformed)?;
            let start = usize::try_from(offset).ok().and_then(|o| o.checked_add(at));
            let bytes = start
                .and_then(|start| self.data.get(start..start.checked_add(len as usize)?))
                .ok_or_else(malformed)?;
            CStr::from_bytes_with_nul(bytes).map_err(|_| malformed())
        }

        /// The entry, if the call returned all that `walk` reads and it is not
        /// a mount point, whose attributes come from the covered folder.
        fn entry(mut self) -> Option<Entry> {
            let has = |set: u32, bits: u32| set & bits == bits;
            if self.common & ATTR_CMN_ERROR != 0 && self.u32()? != 0 {
                return None;
            }
            if !has(self.common, COMMON & !ATTR_CMN_ERROR) {
                return None;
            }
            self.take::<8>()?; // the name's reference
            let dev = self.u32()? as i32;
            let kind = match self.u32()? {
                VDIR => Kind::Dir,
                VREG => Kind::File,
                _ => Kind::Other,
            };
            let mtime = self.time()?;
            let ctime = self.time()?;
            let atime = self.time()?;
            let ino = self.u64()?;
            let (nlink, alloc) = if kind == Kind::Dir {
                if !has(self.dir, DIR) || self.file != 0 {
                    return None;
                }
                if self.u32()? & libc::DIR_MNTSTATUS_MNTPOINT != 0 {
                    return None;
                }
                (0, self.u64()?)
            } else {
                if !has(self.file, FILE) || self.dir != 0 {
                    return None;
                }
                (u64::from(self.u32()?), self.u64()?)
            };
            // `stat` counts whole 512-byte blocks.
            let bytes = alloc.div_ceil(512) * 512;
            // The extended attributes come last, in bit order. A file that
            // may share blocks frees only its private size. That size also
            // leaves out what snapshots hold, so it is used for those files
            // alone: the bytes of other files still count once snapshots
            // let go of them.
            let mut own = bytes;
            if kind != Kind::Dir {
                let private = match self.extended & ATTR_CMNEXT_PRIVATESIZE != 0 {
                    true => Some(self.u64()?),
                    false => None,
                };
                let flags = match self.extended & ATTR_CMNEXT_EXT_FLAGS != 0 {
                    true => self.u64()?,
                    false => 0,
                };
                if flags & EF_MAY_SHARE_BLOCKS != 0 {
                    own = own.min(private.unwrap_or(0));
                }
            }
            Some(Entry {
                dev,
                kind,
                ino,
                nlink,
                bytes,
                own,
                ctime,
                mtime,
                atime,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs::{self, File, FileTimes},
        os::unix::fs::{MetadataExt, symlink},
        process::Command,
        time::Instant,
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
    #[cfg(target_os = "macos")]
    fn the_deadline_counts_within_one_folder() {
        // A folder with no subfolders used to be read whole, however late.
        let dir = tempfile::tempdir().unwrap();
        for i in 0..50 {
            fs::write(dir.path().join(format!("f{i}")), "x").unwrap();
        }
        let past = std::time::Instant::now();
        let error = scan_until(dir.path(), now(), past).unwrap_err();
        assert!(is_too_slow(&error));
    }

    #[test]
    fn a_passed_deadline_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        for sub in ["a", "b", "a/c"] {
            fs::create_dir(dir.path().join(sub)).unwrap();
        }
        let past = std::time::Instant::now();
        let error = scan_until(dir.path(), now(), past).unwrap_err();
        assert!(is_too_slow(&error.context("measure x")));
        assert!(!is_too_slow(&anyhow::anyhow!("a disk did not respond")));
        let later = past + Duration::from_secs(60);
        assert_eq!(
            scan_until(dir.path(), now(), later).unwrap(),
            scan(dir.path(), now()).unwrap()
        );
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
        assert_eq!(first.own, first.bytes);
        assert_eq!(scan(dir.path(), now()).unwrap(), first);
    }

    #[test]
    fn a_file_linked_from_outside_is_not_freed() {
        let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let file = other.path().join("f");
        fs::write(&file, vec![1; 1 << 20]).unwrap();
        fs::hard_link(&file, dir.path().join("f")).unwrap();
        fs::write(dir.path().join("g"), vec![1; 1000]).unwrap();
        for result in [scan(dir.path(), now()), walk(dir.path(), now())] {
            let result = result.unwrap();
            assert!(result.bytes > 1 << 20, "{result:?}");
            assert!(result.own < 1 << 19, "{result:?}");
        }
    }

    /// A clone shares its blocks, as when uv copies a package from its cache.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_clone_is_not_freed() {
        let (dir, other) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let file = other.path().join("f");
        fs::write(&file, vec![1; 1 << 20]).unwrap();
        let copied = Command::new("/bin/cp")
            .arg("-c")
            .arg(&file)
            .arg(dir.path().join("f"))
            .status();
        assert!(copied.unwrap().success());
        fs::write(dir.path().join("g"), vec![1; 1000]).unwrap();
        let result = scan(dir.path(), now()).unwrap();
        assert!(result.bytes > 1 << 20, "{result:?}");
        assert!(result.own < 1 << 19, "{result:?}");
        assert_eq!(result.bytes, walk(dir.path(), now()).unwrap().bytes);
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
        assert!(walk(dir.path(), now()).is_err());
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();
    }

    /// Builds a tree with every kind of entry the walk treats differently.
    fn tricky(root: &Path, start: u64) {
        let deep = root.join("a/b/c/d/e/f/g");
        fs::create_dir_all(&deep).unwrap();
        fs::create_dir_all(root.join("empty/inner")).unwrap();
        fs::write(deep.join("data"), vec![7; 300_000]).unwrap();
        fs::write(root.join("a/odd"), vec![7; 1_234]).unwrap();
        fs::write(root.join("a/zero"), "").unwrap();
        let shared = root.join("a/b/shared");
        fs::write(&shared, vec![3; 700_000]).unwrap();
        fs::hard_link(&shared, root.join("a/b/c/again")).unwrap();
        fs::hard_link(&shared, root.join("empty/again")).unwrap();
        fs::hard_link(&shared, root.join("third")).unwrap();
        symlink(root.join("a"), root.join("to-dir")).unwrap();
        symlink(&shared, root.join("a/to-file")).unwrap();
        symlink("/nowhere", root.join("dangling")).unwrap();
        // A hard link to a symlink itself: `linkat` without following.
        rustix::fs::linkat(
            rustix::fs::CWD,
            root.join("dangling"),
            rustix::fs::CWD,
            root.join("a/b/dangling-again"),
            rustix::fs::AtFlags::empty(),
        )
        .unwrap();
        let fifo = root.join("a/b/fifo");
        assert!(
            Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let future = root.join("a/b/c/future");
        fs::write(&future, "x").unwrap();
        set(&future, start + 100_000, start + 50_000);
        let past = root.join("a/past");
        fs::write(&past, "x").unwrap();
        set(&past, 1_000, 2_000);
        let many = root.join("many");
        fs::create_dir(&many).unwrap();
        for i in 0..3_000 {
            let name = format!("{i:04}-{}", "n".repeat(i % 200));
            fs::write(many.join(name), vec![1; i % 5_000]).unwrap();
        }
        for i in 0..40 {
            fs::create_dir(many.join(format!("dir{i}"))).unwrap();
            fs::write(many.join(format!("dir{i}/f")), vec![2; i * 1_000]).unwrap();
        }
    }

    #[test]
    fn matches_the_plain_walk() {
        let dir = tempfile::tempdir().unwrap();
        let start = now();
        tricky(dir.path(), start);
        for now in [start, start + 60_000, start + 200_000] {
            let old = walk(dir.path(), now).unwrap();
            assert_eq!(scan(dir.path(), now).unwrap(), old);
        }
        for inner in ["a", "a/b/c/d/e/f/g", "empty", "many"] {
            let path = dir.path().join(inner);
            assert_eq!(scan(&path, start).unwrap(), walk(&path, start).unwrap());
        }
        for bad in ["to-dir", "a/to-file", "dangling", "a/b/fifo", "missing"] {
            let path = dir.path().join(bad);
            assert!(walk(&path, start).is_err());
            assert!(scan(&path, start).is_err());
        }
    }

    /// Compares both walks on real folders named in `SUBLET_SCAN_DIRS`,
    /// separated by `:`, without changing them.
    #[test]
    #[ignore]
    fn matches_the_plain_walk_on_real_folders() {
        let dirs = std::env::var("SUBLET_SCAN_DIRS").unwrap();
        let now = now();
        for dir in dirs.split(':').map(Path::new) {
            let started = Instant::now();
            let old = walk(dir, now);
            let old_time = started.elapsed();
            let started = Instant::now();
            let new = scan(dir, now);
            let new_time = started.elapsed();
            println!(
                "{}: old {old_time:?} {old:?}, new {new_time:?} {new:?}",
                dir.display()
            );
            // Only the macOS walk sees blocks shared with clones.
            let (old, new) = (old.unwrap(), new.unwrap());
            assert_eq!((old.newest, old.bytes), (new.newest, new.bytes));
            assert!(new.own <= old.own);
        }
    }

    /// A mounted disk image inside the folder is another file system.
    #[test]
    #[ignore]
    fn refuses_mounted_volumes() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("disk.dmg");
        let mount = dir.path().join("mnt");
        fs::create_dir(&mount).unwrap();
        let hdiutil = |args: &[&str], path: &Path| {
            let status = Command::new("hdiutil").args(args).arg(path).status();
            assert!(status.unwrap().success());
        };
        hdiutil(&["create", "-size", "2m", "-fs", "APFS", "-quiet"], &image);
        let image_arg = image.to_str().unwrap();
        hdiutil(
            &["attach", "-quiet", "-nobrowse", image_arg, "-mountpoint"],
            &mount,
        );
        let old = walk(dir.path(), now());
        let new = scan(dir.path(), now());
        hdiutil(&["detach", "-quiet"], &mount);
        assert!(old.unwrap_err().to_string().contains("another file system"));
        assert!(new.unwrap_err().to_string().contains("another file system"));
    }
}
