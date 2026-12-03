//! Finds processes using leased folders.

use anyhow::{Context, Result, bail};
use std::{
    collections::HashMap,
    fs::File,
    path::Path,
    process::{Command, Stdio},
};

/// Lease IDs in use, with one process for each.
pub type InUse = HashMap<String, String>;

/// Lists the user's executables, working directories, open files and memory
/// maps once, and matches them against the leases folder. A listing that cannot
/// be trusted is an error, so that callers keep the folders.
pub fn in_use(leases: &Path) -> Result<InUse> {
    // lsof must list this open folder under its exact path. If it spells the
    // path differently, nothing else would match either.
    let _control = File::open(leases).context("open the leases folder")?;
    let output = Command::new("/usr/sbin/lsof")
        .args(["-n", "-P", "-w", "-F", "pcn", "-u"])
        .arg(rustix::process::getuid().as_raw().to_string())
        .env("LC_ALL", "en_US.UTF-8")
        .stdin(Stdio::null())
        .output()
        .context("run lsof")?;
    // lsof exits with 1 when any process disappears while it looks, so also
    // require that it saw this process.
    let text = String::from_utf8_lossy(&output.stdout);
    if !matches!(output.status.code(), Some(0 | 1)) || !lists(&text, leases) {
        bail!("lsof could not list this user's processes");
    }
    Ok(parse(&text, &format!("{}/", leases.display())))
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

fn parse(text: &str, prefix: &str) -> InUse {
    let (mut pid, mut command) = ("", "");
    let mut found = InUse::new();
    for line in text.lines() {
        if let Some(value) = line.strip_prefix('p') {
            (pid, command) = (value, "");
        } else if let Some(value) = line.strip_prefix('c') {
            command = value;
        } else if let Some(path) = line.strip_prefix('n').and_then(|p| p.strip_prefix(prefix)) {
            let id = path.split(['/', ' ']).next().unwrap_or_default();
            found
                .entry(id.to_string())
                .or_insert_with(|| format!("{command} (process {pid})"));
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn matches_whole_ids() {
        let text =
            "p1\ncnode\nfcwd\nn/r/leases/a\nftxt\nn/r/leases/b-1/x y\np2\ncsh\nn/other/leases/c\n";
        let found = parse(text, "/r/leases/");
        assert_eq!(found.len(), 2);
        assert_eq!(found["a"], "node (process 1)");
        assert!(found.contains_key("b-1"));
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
