//! Finds processes using leased folders.

use crate::run;
use anyhow::{Context, Result, bail};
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
    // lsof must list this open folder under its exact path. If it spells the
    // path differently, nothing else would match either.
    let control = leases.to_path_buf();
    let _control =
        run::limited(LIMIT, move || Ok(File::open(control)?)).context("open the leases folder")?;
    let turn = LSOF.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let output = run::output(
        Command::new("/usr/sbin/lsof")
            .args(["-n", "-P", "-w", "-F", "pcfatDin", "-u"])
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
