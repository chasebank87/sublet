//! Finds processes using leased folders, and tells processes apart.

use crate::run;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap, ffi::OsStr, fs::File, os::unix::fs::MetadataExt, path::Path,
    process::Command, time::Duration,
};

/// Lease IDs in use, with one process for each.
pub type InUse = HashMap<String, String>;

/// A stalled network folder can block lsof, and the caller holds a lock.
const LIMIT: Duration = Duration::from_secs(10);

/// One lsof at a time. Each one reads every process of the user, so several
/// at once mostly slow each other down past `LIMIT`.
static LSOF: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Lists the user's executables, working directories, open files and memory
/// maps once, and matches them against the leases folder. A listing that cannot
/// be trusted is an error, so that callers keep the folders.
pub fn in_use(leases: &Path) -> Result<InUse> {
    #[cfg(test)]
    crate::space::touch(leases);
    // lsof must list this open folder under its exact path. If it spells the
    // path differently, nothing else would match either.
    let control = leases.to_path_buf();
    let _control =
        run::limited(LIMIT, move || Ok(File::open(control)?)).context("open the leases folder")?;
    let turn = LSOF.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let output = run::output(
        Command::new("/usr/sbin/lsof")
            // -b avoids kernel calls that can block, such as a stat of a
            // disk that does not answer. Paths, devices and inodes still come
            // from each process's own file table.
            .args(["-b", "-n", "-P", "-w", "-F", "pcfatDin", "-u"])
            .arg(rustix::process::getuid().as_raw().to_string())
            .env("LC_ALL", "en_US.UTF-8"),
        &[],
        LIMIT,
    )?;
    drop(turn);
    // lsof exits with 1 when any process disappears while it looks, so also
    // require that it saw this process.
    let text = String::from_utf8_lossy(&output.stdout);
    if !matches!(output.status.code(), Some(0 | 1)) || !lists(&text, leases) {
        bail!("lsof could not list this user's processes");
    }
    let own = std::env::current_exe()
        .and_then(std::fs::metadata)
        .map(|meta| (format!("0x{:x}", meta.dev()), meta.ino().to_string()))
        .ok();
    let own = Own {
        pid: std::process::id().to_string(),
        program: own,
    };
    Ok(parse(&text, &format!("{}/", leases.display()), &own))
}

/// A process of this user. Its start time tells it apart from a later process
/// that gets the same pid.
///
/// Unknown fields are read, not refused, because run records from a later
/// version hold these too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proc {
    pub pid: i32,
    /// Microseconds since 1970.
    pub start: u64,
}

impl Proc {
    /// This process.
    pub fn current() -> Result<Self> {
        let pid = std::process::id() as i32;
        Self::of(pid).context("read this process's start time")
    }

    /// The process with this pid now, if it belongs to this user.
    pub fn of(pid: i32) -> Option<Self> {
        Some(Self {
            pid,
            start: started(pid)?,
        })
    }

    /// Whether the same process still runs.
    pub fn is_alive(&self) -> bool {
        Self::of(self.pid) == Some(*self)
    }

    /// Its process group, if it still runs.
    pub fn group(&self) -> Option<u32> {
        let info = bsd_info(self.pid)?;
        (info.start == self.start).then_some(info.group)
    }

    /// Whether the same process is stopped, such as by Ctrl-Z or SIGSTOP.
    pub fn is_stopped(&self) -> bool {
        bsd_info(self.pid).is_some_and(|info| info.start == self.start && info.stopped)
    }

    /// Whether this process is this one or one of its parents. Its start
    /// time must match, so a reused pid is never taken for it.
    pub fn is_ancestor(&self) -> bool {
        let mut pid = std::process::id() as i32;
        // A parent chain cannot be longer than the processes on the Mac.
        for _ in 0..100_000 {
            if pid == self.pid {
                return self.is_alive();
            }
            match bsd_info(pid) {
                Some(info) if info.ppid > 0 && info.ppid != pid => pid = info.ppid,
                _ => return false,
            }
        }
        false
    }
}

/// The processes under `roots`, through every level of parents, with the
/// roots themselves. Only the user's own processes count, and each is told
/// apart by its start time, so a reused pid is never taken for one of them.
pub fn tree(roots: &[Proc]) -> Vec<Proc> {
    let mut found: Vec<Proc> = roots.iter().copied().filter(Proc::is_alive).collect();
    let all: Vec<(Proc, i32)> = all_pids()
        .into_iter()
        .filter_map(|pid| {
            let info = bsd_info(pid)?;
            Some((
                Proc {
                    pid,
                    start: info.start,
                },
                info.ppid,
            ))
        })
        .collect();
    let mut next = 0;
    while let Some(parent) = found.get(next).copied() {
        next += 1;
        for (child, ppid) in &all {
            // A child cannot start before its parent, which rules out a
            // parent pid that was reused.
            if *ppid == parent.pid && child.start >= parent.start && !found.contains(child) {
                found.push(*child);
            }
        }
    }
    found
}

/// What a process tree uses at one moment.
pub struct Sample {
    pub procs: Vec<Proc>,
    /// Memory, as Activity Monitor counts it.
    pub memory: u64,
    /// The processor time of each process so far, and when it was read, both
    /// in the same unit.
    time: Vec<(Proc, u64)>,
    at: u64,
}

/// A tree that uses less than this part of one core does nothing.
const IDLE_PART: u64 = 10;

impl Sample {
    pub fn of(roots: &[Proc]) -> Self {
        let procs = tree(roots);
        let at = ticks();
        let used: Vec<_> = procs
            .iter()
            .filter_map(|proc| Some((*proc, usage(proc.pid)?)))
            .collect();
        Self {
            memory: used.iter().map(|(_, (memory, _))| memory).sum(),
            time: used
                .iter()
                .map(|(proc, (_, time))| (*proc, *time))
                .collect(),
            procs,
            at,
        }
    }

    /// Whether the tree did almost nothing since `before`. A tree whose
    /// processes changed did something, as a build does that starts a
    /// compiler for each file.
    pub fn is_idle_since(&self, before: &Sample) -> bool {
        let same = self.time.len() == before.time.len();
        let mut used = 0u64;
        for (proc, time) in &self.time {
            let Some((_, earlier)) = before.time.iter().find(|(other, _)| other == proc) else {
                return false;
            };
            used = used.saturating_add(time.saturating_sub(*earlier));
        }
        same && used.saturating_mul(IDLE_PART) < self.at.saturating_sub(before.at)
    }
}

/// The memory and processor time of one process.
#[cfg(target_os = "macos")]
fn usage(pid: i32) -> Option<(u64, u64)> {
    // SAFETY: the struct is plain data, for which all zeros is valid.
    let mut info: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    // SAFETY: the call fills a struct of the version that it is told.
    let failed =
        unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V4, (&raw mut info).cast()) };
    (failed == 0).then(|| {
        (
            info.ri_phys_footprint,
            info.ri_user_time.saturating_add(info.ri_system_time),
        )
    })
}

#[cfg(not(target_os = "macos"))]
fn usage(_pid: i32) -> Option<(u64, u64)> {
    None
}

/// The time now, in the unit that macOS counts processor time in.
#[cfg(target_os = "macos")]
fn ticks() -> u64 {
    // SAFETY: the call only reads the clock.
    #[allow(deprecated)]
    unsafe {
        libc::mach_absolute_time()
    }
}

#[cfg(not(target_os = "macos"))]
fn ticks() -> u64 {
    0
}

/// Every pid on the Mac.
#[cfg(target_os = "macos")]
fn all_pids() -> Vec<i32> {
    // Processes start between the two calls, so the list gets room to spare.
    // SAFETY: with no buffer, the call only returns the number of pids.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    let Ok(count) = usize::try_from(count) else {
        return Vec::new();
    };
    let mut pids = vec![0i32; count + 64];
    let size = (pids.len() * std::mem::size_of::<i32>()) as i32;
    // SAFETY: the call writes at most `size` bytes, the buffer's own size.
    let written = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
    pids.truncate(usize::try_from(written).unwrap_or(0).min(pids.len()));
    pids
}

#[cfg(not(target_os = "macos"))]
fn all_pids() -> Vec<i32> {
    Vec::new()
}

/// What macOS says about one of the user's processes.
struct Info {
    ppid: i32,
    group: u32,
    /// Microseconds since 1970.
    start: u64,
    stopped: bool,
}

/// When a process of this user started. None for a process that is gone or
/// belongs to someone else, because only the user's own processes count.
fn started(pid: i32) -> Option<u64> {
    bsd_info(pid).map(|info| info.start)
}

#[cfg(target_os = "macos")]
fn bsd_info(pid: i32) -> Option<Info> {
    if pid <= 0 {
        return None;
    }
    // SAFETY: the struct is plain data, for which all zeros is valid.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    // SAFETY: the call writes at most `size` bytes, the struct's own size.
    let written =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    let own = info.pbi_uid == rustix::process::getuid().as_raw();
    // A process that ended but was not reaped yet holds nothing.
    let ended = info.pbi_status == libc::SZOMB;
    (written == size && own && !ended && info.pbi_pid == pid as u32).then(|| Info {
        ppid: info.pbi_ppid as i32,
        group: info.pbi_pgid,
        start: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
        stopped: info.pbi_status == libc::SSTOP,
    })
}

#[cfg(not(target_os = "macos"))]
fn bsd_info(_pid: i32) -> Option<Info> {
    None
}

/// Whether this process appears with the leases folder open.
fn lists(text: &str, leases: &Path) -> bool {
    let own = std::process::id().to_string();
    let expected = leases.display().to_string();
    let mut mine = false;
    text.lines().any(|line| {
        if let Some(pid) = line.strip_prefix('p') {
            mine = pid == own;
        }
        mine && line.strip_prefix('n') == Some(&expected)
    })
}

/// One open file.
#[derive(Default)]
struct Entry<'a> {
    fd: &'a str,
    access: &'a str,
    kind: &'a str,
    device: &'a str,
    inode: &'a str,
    name: &'a str,
}

/// Identifies this process, and others that run the same program.
#[derive(Default)]
struct Own {
    pid: String,
    /// The program's device and inode.
    program: Option<(String, String)>,
}

fn parse(text: &str, prefix: &str, own: &Own) -> InUse {
    let (mut pid, mut command) = ("", "");
    let mut entries: Vec<Entry> = Vec::new();
    let mut found = InUse::new();
    let mut finish = |pid: &str, command: &str, entries: &mut Vec<Entry>| {
        // The first is the program, and the rest are its libraries.
        let program = entries.iter().find(|e| e.fd == "txt");
        let same_program = matches!(
            (program, &own.program),
            (Some(p), Some((d, i))) if p.device == d && p.inode == i
        );
        // An upgrade changes the file that other checks would compare. Another
        // version of sublet, such as a dashboard started before an upgrade,
        // measures too.
        let named_sublet = command == "sublet"
            && program.is_some_and(|p| Path::new(p.name).file_name() == Some(OsStr::new("sublet")));
        let is_sublet = same_program || pid == own.pid || named_sublet;
        for entry in entries.drain(..) {
            // Sublet opens folders to measure them, which is not use.
            let measuring = is_sublet
                && entry.kind == "DIR"
                && entry.access == "r"
                && !entry.fd.is_empty()
                && entry.fd.bytes().all(|b| b.is_ascii_digit());
            let Some(path) = entry.name.strip_prefix(prefix).filter(|_| !measuring) else {
                continue;
            };
            let id = path.split(['/', ' ']).next().unwrap_or_default();
            found
                .entry(id.to_string())
                .or_insert_with(|| format!("{command} (process {pid})"));
        }
    };
    for line in text.lines() {
        let Some((field, value)) = line.split_at_checked(1) else {
            continue;
        };
        match field {
            "p" => {
                finish(pid, command, &mut entries);
                (pid, command) = (value, "");
            }
            "c" => command = value,
            "f" => entries.push(Entry {
                fd: value,
                ..Entry::default()
            }),
            _ => {
                let Some(entry) = entries.last_mut() else {
                    continue;
                };
                match field {
                    "a" => entry.access = value.trim(),
                    "t" => entry.kind = value,
                    "D" => entry.device = value,
                    "i" => entry.inode = value,
                    "n" => entry.name = value,
                    _ => {}
                }
            }
        }
    }
    finish(pid, command, &mut entries);
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, process::Stdio};

    #[test]
    fn a_process_is_told_apart_by_its_start() {
        let me = Proc::current().unwrap();
        assert!(me.is_alive());
        assert_eq!(Proc::of(me.pid), Some(me));
        let later = Proc {
            start: me.start + 1,
            ..me
        };
        assert!(!later.is_alive());
        let mut child = Command::new("/usr/bin/true").spawn().unwrap();
        let pid = child.id() as i32;
        child.wait().unwrap();
        assert_eq!(Proc::of(pid), None);
        // launchd belongs to root.
        assert_eq!(Proc::of(1), None);
        assert_eq!(Proc::of(0), None);
    }

    #[test]
    fn a_tree_has_every_level_under_its_roots() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        // A shell, a shell under it, and a sleep under that.
        let script = "/bin/sh -c 'echo $$ > \"$0\"; /bin/sleep 30; :' \"$1\" & wait";
        let mut child = Command::new("/bin/sh")
            .args(["-c", script, "sh"])
            .arg(&pid_file)
            .spawn()
            .unwrap();
        let root = Proc::of(child.id() as i32).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let inner = loop {
            let pid = fs::read_to_string(&pid_file)
                .ok()
                .and_then(|t| t.trim().parse().ok());
            if let Some(pid) = pid
                && let Some(inner) = Proc::of(pid)
            {
                break inner;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let found = loop {
            let found = tree(&[root]);
            if found.len() >= 3 {
                break found;
            }
            assert!(std::time::Instant::now() < deadline, "{found:?}");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(found[0], root);
        assert!(found.contains(&inner), "{found:?}");
        assert!(!found.contains(&Proc::current().unwrap()));
        // A root that is gone, or whose pid was reused, has no tree.
        let reused = Proc {
            start: root.start + 1,
            ..root
        };
        assert!(tree(&[reused]).is_empty());
        for proc in found.iter().rev() {
            let _ = rustix::process::kill_process(
                rustix::process::Pid::from_raw(proc.pid).unwrap(),
                rustix::process::Signal::KILL,
            );
        }
        child.wait().unwrap();
    }

    #[test]
    fn a_sample_tells_busy_from_idle() {
        let idle_after = |program: &str, args: &[&str]| {
            let mut child = Command::new(program)
                .args(args)
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            let root = Proc::of(child.id() as i32).unwrap();
            std::thread::sleep(Duration::from_millis(300));
            let before = Sample::of(&[root]);
            std::thread::sleep(Duration::from_millis(700));
            let after = Sample::of(&[root]);
            child.kill().unwrap();
            child.wait().unwrap();
            assert_eq!(after.procs, [root]);
            assert!(after.memory > 0);
            after.is_idle_since(&before)
        };
        assert!(idle_after("/bin/sleep", &["30"]));
        assert!(!idle_after("/usr/bin/yes", &[]));
    }

    #[test]
    fn ancestors_are_found_by_pid_and_start() {
        let me = Proc::current().unwrap();
        assert!(me.is_ancestor());
        // The test runner's parent, such as cargo, belongs to the user too.
        let parent = bsd_info(me.pid).unwrap().ppid;
        if let Some(parent) = Proc::of(parent) {
            assert!(parent.is_ancestor());
            let reused = Proc {
                start: parent.start + 1,
                ..parent
            };
            assert!(!reused.is_ancestor());
        }
        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let sleeping = Proc::of(child.id() as i32).unwrap();
        assert!(sleeping.is_alive() && !sleeping.is_ancestor());
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn matches_whole_ids() {
        let text =
            "p1\ncnode\nfcwd\nn/r/leases/a\nftxt\nn/r/leases/b-1/x y\np2\ncsh\nn/other/leases/c\n";
        let found = parse(text, "/r/leases/", &Own::default());
        assert_eq!(found.len(), 2);
        assert_eq!(found["a"], "node (process 1)");
        assert!(found.contains_key("b-1"));
    }

    #[test]
    fn measuring_is_not_use() {
        let mut own = Own {
            pid: "9".into(),
            program: Some(("0x1".into(), "7".into())),
        };
        let process = |own: &Own, command: &str, path: &str, inode: &str, entry: &str| {
            let text = format!(
                "p1\nc{command}\nfcwd\na \ntDIR\nD0x1\ni2\nn/\nftxt\na \ntREG\nD0x1\ni{inode}\nn{path}\nftxt\na \ntREG\nD0x1\ni8\nn/usr/lib/dyld\n{entry}\nD0x1\ni9\nn/r/leases/a/b\n"
            );
            parse(&text, "/r/leases/", own).contains_key("a")
        };
        let (node, node_path) = ("node", "/usr/local/bin/node");
        let (sublet, sublet_path) = ("sublet", "/bin/sublet");
        assert!(!process(&own, sublet, sublet_path, "7", "f5\nar\ntDIR"));
        assert!(!process(&own, node, node_path, "7", "f5\nar\ntDIR"));
        // Another program, a writer, a file, or a working directory is use.
        for (command, path, inode, entry) in [
            (node, node_path, "6", "f5\nar\ntDIR"),
            (node, node_path, "8", "f5\nar\ntDIR"),
            (sublet, sublet_path, "7", "f5\nau\ntDIR"),
            (sublet, sublet_path, "7", "f5\nar\ntREG"),
            (sublet, sublet_path, "7", "fcwd\na \ntDIR"),
            (sublet, sublet_path, "7", "ftxt\na \ntREG"),
        ] {
            assert!(
                process(&own, command, path, inode, entry),
                "{command} {inode} {entry}"
            );
        }
        // Another version of sublet measures too, but still uses folders.
        let old = "/opt/homebrew/Cellar/sublet/0.2.5/bin/sublet";
        assert!(!process(&own, sublet, old, "6", "f5\nar\ntDIR"));
        for (command, path, entry) in [
            (sublet, old, "fcwd\na \ntDIR"),
            (sublet, old, "f5\nau\ntDIR"),
            (sublet, "/bin/sh", "f5\nar\ntDIR"),
            (node, old, "f5\nar\ntDIR"),
        ] {
            assert!(
                process(&own, command, path, "6", entry),
                "{command} {path} {entry}"
            );
        }
        own.pid = "1".into();
        assert!(!process(&own, node, node_path, "6", "f5\nar\ntDIR"));
        assert!(process(&own, node, node_path, "6", "fcwd\na \ntDIR"));
    }

    #[test]
    fn this_process_measuring_is_not_use() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir(root.join("a")).unwrap();
        let _open = File::open(root.join("a")).unwrap();
        assert!(!in_use(&root).unwrap().contains_key("a"));
        fs::write(root.join("a/f"), "x").unwrap();
        let _file = File::open(root.join("a/f")).unwrap();
        assert!(in_use(&root).unwrap().contains_key("a"));
    }

    #[test]
    fn unexpected_path_spelling_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a\\b", "a\tb", "a\nb"] {
            let root = dir.path().canonicalize().unwrap().join(name);
            fs::create_dir(&root).unwrap();
            assert!(in_use(&root).is_err(), "{name:?}");
        }
    }

    #[test]
    fn finds_each_kind_of_use() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for id in ["cwd", "open", "exec", "map", "free"] {
            fs::create_dir(root.join(id)).unwrap();
        }
        fs::copy("/bin/sleep", root.join("exec/s")).unwrap();
        // macOS kills a copied system program unless it is signed again.
        let sign = Command::new("/usr/bin/codesign")
            .args(["-f", "-s", "-"])
            .arg(root.join("exec/s"))
            .output();
        assert!(sign.unwrap().status.success());
        fs::write(root.join("open/f"), "x").unwrap();
        fs::write(root.join("map/f"), vec![0; 65536]).unwrap();
        let map = "import mmap,sys,time\nf=open(sys.argv[1],'rb')\nm=mmap.mmap(f.fileno(),0,prot=mmap.PROT_READ)\nf.close()\nm[0]\nprint('ok',flush=True)\ntime.sleep(60)";
        let mut mapper = Command::new("/usr/bin/python3")
            .args(["-I", "-c", map])
            .arg(root.join("map/f"))
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut ready = [0; 2];
        std::io::Read::read_exact(mapper.stdout.as_mut().unwrap(), &mut ready).unwrap();
        let mut children = vec![
            Command::new("/bin/sleep")
                .arg("60")
                .current_dir(root.join("cwd"))
                .spawn()
                .unwrap(),
            Command::new("/bin/sleep")
                .arg("60")
                .stdin(fs::File::open(root.join("open/f")).unwrap())
                .spawn()
                .unwrap(),
            Command::new(root.join("exec/s")).arg("60").spawn().unwrap(),
            mapper,
        ];
        std::thread::sleep(std::time::Duration::from_millis(500));
        let found = in_use(&root);
        for child in &mut children {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        let found = found.unwrap();
        for id in ["cwd", "open", "exec", "map"] {
            assert!(found.contains_key(id), "{id}: {found:?}");
        }
        assert!(!found.contains_key("free"));
    }
}
