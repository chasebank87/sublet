//! The `sublet` binary itself: how `run`, `runs`, `list` and `release --run`
//! are wired together. Each test has its own store in `SUBLET_HOME`, so the
//! real `~/.sublet` is never touched.

use std::{
    fs,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

/// A store and a project, each in a temporary folder.
struct Place {
    _dir: tempfile::TempDir,
    home: PathBuf,
    project: PathBuf,
}

impl Place {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let project = base.join("one");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join(".git"), "gitdir: x").unwrap();
        Self {
            _dir: dir,
            home: base.join("home"),
            project,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_sublet"));
        command
            .args(args)
            .current_dir(&self.project)
            .env("SUBLET_HOME", &self.home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // A `sublet run` around `cargo test` would make these runs nested.
        command.env_remove("SUBLET_RUN");
        command
    }

    fn output(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Whether this Mac's memory pressure is critical, when no run starts.
    /// The binary reads the real Mac, so tests that start a run skip then.
    fn is_critical(&self) -> bool {
        let critical = self
            .stdout(&["host"])
            .contains("critical, so no run starts");
        if critical {
            eprintln!("skipped: memory pressure on this Mac is critical");
        }
        critical
    }

    /// Runs it, expecting success, and returns stdout.
    fn stdout(&self, args: &[&str]) -> String {
        let output = self.output(args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?}: {stderr}");
        String::from_utf8(output.stdout).unwrap()
    }
}

/// Waits for a child, failing instead of waiting for longer than 30 seconds.
fn ended(mut child: Child) -> (i32, String) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            child.kill().unwrap();
        }
        thread::sleep(Duration::from_millis(20));
    }
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    (output.status.code().unwrap_or(-1), stderr)
}

/// Reads a child's first line of stdout, failing instead of waiting for
/// longer than 30 seconds.
fn first_line(child: &mut Child) -> String {
    let stdout = child.stdout.take().unwrap();
    let (send, receive) = mpsc::channel();
    thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(stdout).read_line(&mut line);
        let _ = send.send(line);
    });
    match receive.recv_timeout(Duration::from_secs(30)) {
        Ok(line) => line,
        Err(_) => {
            child.kill().unwrap();
            child.wait().unwrap();
            let mut stderr = String::new();
            child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut stderr)
                .unwrap();
            panic!("no line came: {stderr}");
        }
    }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !done() {
        assert!(Instant::now() < deadline, "{what} never happened");
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn usage_errors_in_run_exit_125() {
    let place = Place::new();
    // Not clap's 2, which could pass for the command's own code.
    let output = place.output(&["run", "--wait", "1d", "--", "/usr/bin/true"]);
    assert_eq!(output.status.code(), Some(125));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("invalid wait"), "{stderr}");
    assert!(output.stdout.is_empty());
}

#[test]
fn runs_are_listed_and_released() {
    let place = Place::new();
    assert_eq!(
        place.stdout(&["runs"]),
        "No runs. Start one with `sublet run -- COMMAND`.\n"
    );
    if place.is_critical() {
        return;
    }
    // One core, so a second run waits for the first.
    place.stdout(&["host", "set", "--cpu", "1"]);
    let folder = place.stdout(&["lease", "--name", "cargo", "--idle", "1d"]);
    assert!(Path::new(folder.trim()).is_dir(), "{folder}");
    let script = "echo ready; exec sleep 30";
    let mut first = place
        .command(&["run", "--name", "cargo", "--", "/bin/sh", "-c", script])
        .spawn()
        .unwrap();
    assert_eq!(first_line(&mut first), "ready\n");
    let second = place
        .command(&[
            "run",
            "--name",
            "lint",
            "--wait",
            "30s",
            "--",
            "/usr/bin/true",
        ])
        .spawn()
        .unwrap();
    until("the second run waits", || {
        place.stdout(&["runs"]).contains("waiting #1")
    });
    let runs = place.stdout(&["runs"]);
    let running = runs.find("state      running").expect(&runs);
    let waiting = runs.find("waiting #1").expect(&runs);
    assert!(running < waiting, "{runs}");
    // Runs come after the folders in `sublet list`.
    let list = place.stdout(&["list"]);
    let (lease, section) = (list.find("  name       cargo"), list.find("\nRuns\n"));
    assert!(
        lease.is_some() && section.is_some() && lease < section,
        "{list}"
    );
    assert!(list[section.unwrap()..].contains("waiting #1"), "{list}");
    // `--name` finds the runs of this project.
    let released = place.stdout(&["release", "--run", "--name", "lint"]);
    assert!(released.contains("off the waitlist"), "{released}");
    let (code, stderr) = ended(second);
    assert_eq!(code, 75, "{stderr}");
    let released = place.stdout(&["release", "--run", "--name", "cargo"]);
    assert!(released.starts_with("Ended run "), "{released}");
    assert_eq!(ended(first).0, 143);
    assert!(place.stdout(&["runs"]).starts_with("No runs."));
    // The folder lease stayed.
    assert!(Path::new(folder.trim()).is_dir());
}

#[test]
fn a_run_leaves_stdout_to_the_command() {
    let place = Place::new();
    if place.is_critical() {
        return;
    }
    let script = "printf hi; exit 101";
    let output = place.output(&["run", "--size", "small", "--", "/bin/sh", "-c", script]);
    assert_eq!(output.status.code(), Some(101));
    assert_eq!(output.stdout, b"hi");
    // Sublet says nothing when the command runs, unless a Mac short of
    // memory makes it start alone.
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr
            .lines()
            .all(|line| line.starts_with("sublet: starting alone")),
        "{stderr}"
    );
}
