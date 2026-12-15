//! The LaunchAgent that reaps every 15 minutes.

use crate::{
    clock, duration, run, scan,
    store::{self, write_atomic},
    text,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::{Command, Output},
};

const LAST_RUN: &str = "last-run.json";
const MAX_LOG: u64 = 1_000_000;
const LABEL: &str = "io.github.chasebank87.sublet";

pub fn plist_path() -> Result<PathBuf> {
    Ok(store::home()?.join(format!("Library/LaunchAgents/{LABEL}.plist")))
}

pub fn is_installed() -> bool {
    plist_path().is_ok_and(|path| path.exists())
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn plist(program: &str, log: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key><array><string>{}</string><string>reap</string></array>
  <key>StartInterval</key><integer>900</integer>
  <key>RunAtLoad</key><true/>
  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#,
        escape(program),
        log = escape(log),
    )
}

fn launchctl(args: &[&str]) -> Result<Output> {
    Command::new("/bin/launchctl")
        .args(args)
        .output()
        .context("run launchctl")
}

fn domain() -> String {
    format!("gui/{}", rustix::process::getuid().as_raw())
}

fn is_loaded() -> Result<bool> {
    Ok(launchctl(&["print", &format!("{}/{LABEL}", domain())])?
        .status
        .success())
}

fn unload() -> Result<()> {
    if is_loaded()? {
        let output = launchctl(&["bootout", &format!("{}/{LABEL}", domain())])?;
        // bootout can return before the job is gone.
        for _ in 0..50 {
            if !is_loaded()? {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        bail!(
            "launchctl: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

pub fn install(store_root: &Path) -> Result<()> {
    ensure!(
        env::var_os("SUBLET_HOME").is_none_or(|v| v.is_empty()),
        "the service uses ~/.sublet, so unset SUBLET_HOME first"
    );
    let program = env::current_exe()?;
    let real = program.canonicalize()?;
    let spaces = crate::space::load(store_root)?;
    ensure!(
        !real.starts_with(store_root) && !spaces.iter().any(|s| real.starts_with(&s.path)),
        "sublet is running from a leased folder; install it elsewhere first"
    );
    let program = program
        .to_str()
        .context("the sublet path is not valid UTF-8")?;
    let log = store_root.join("reap.log");
    let path = plist_path()?;
    fs::create_dir_all(path.parent().context("no parent folder")?)?;
    unload()?;
    let log = log.to_str().context("the log path is not valid UTF-8")?;
    write_atomic(&path, plist(program, log).as_bytes(), 0o644)?;
    let target = path
        .to_str()
        .context("the service path is not valid UTF-8")?;
    let output = launchctl(&["bootstrap", &domain(), target])?;
    if !output.status.success() {
        let _ = fs::remove_file(&path);
        bail!(
            "launchctl: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    say!("Installed. Sublet cleans up every 15 minutes with {program}.");
    Ok(())
}

pub fn uninstall() -> Result<()> {
    unload()?;
    match fs::remove_file(plist_path()?) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    say!("Uninstalled. All leased folders remain.");
    Ok(())
}

/// Whether launchd started this process.
pub fn is_scheduled_run() -> bool {
    env::var_os("XPC_SERVICE_NAME").is_some_and(|name| name == LABEL)
}

/// Starts a new log when it is large, keeping the last one. launchd opens the
/// log before each run, so this run still writes to the old file.
pub fn rotate_log(store_root: &Path) {
    let log = store_root.join("reap.log");
    if fs::symlink_metadata(&log).is_ok_and(|meta| meta.is_file() && meta.len() > MAX_LOG) {
        let _ = fs::rename(&log, store_root.join("reap.log.1"));
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct LastRun {
    finished: u64,
    ok: bool,
    deleted: usize,
    /// Why merges could not be checked.
    unchecked: Option<String>,
    /// Storage spaces that could not be used.
    #[serde(default)]
    unavailable: Vec<String>,
    /// Folders kept because they could not be checked, with the reason.
    #[serde(default)]
    kept: Vec<String>,
    /// Why each place stayed low on space.
    #[serde(
        default,
        deserialize_with = "one_or_more",
        serialize_with = "as_older",
        skip_serializing_if = "Vec::is_empty"
    )]
    low_space: Vec<String>,
}

/// Writes one reason as older versions did, so that they can still read
/// the run unless more than one place was low.
fn as_older<S: serde::Serializer>(reasons: &[String], s: S) -> Result<S::Ok, S::Error> {
    match reasons {
        [one] => s.serialize_str(one),
        more => more.serialize(s),
    }
}

/// Reads a list, or the single reason or `null` that older versions wrote.
fn one_or_more<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMore {
        One(Option<String>),
        More(Vec<String>),
    }
    Ok(match OneOrMore::deserialize(d)? {
        OneOrMore::One(one) => one.into_iter().collect(),
        OneOrMore::More(more) => more,
    })
}

pub struct Run {
    pub ok: bool,
    pub deleted: usize,
    pub unchecked: Option<String>,
    pub unavailable: Vec<String>,
    pub kept: Vec<String>,
    pub low_space: Vec<String>,
}

pub fn record_run(store_root: &Path, run: Run) {
    let run = LastRun {
        finished: scan::now(),
        ok: run.ok,
        deleted: run.deleted,
        unchecked: run.unchecked,
        unavailable: run.unavailable,
        kept: run.kept,
        low_space: run.low_space,
    };
    let saved = serde_json::to_vec(&run)
        .map_err(Into::into)
        .and_then(|text| write_atomic(&store_root.join(LAST_RUN), &text, 0o600));
    if let Err(e) = saved {
        warn!("sublet: {e:#}");
    }
}

/// The storage spaces the last recorded run could not use.
pub fn last_unavailable(store_root: &Path) -> Vec<String> {
    fs::read(store_root.join(LAST_RUN))
        .ok()
        .and_then(|text| serde_json::from_slice::<LastRun>(&text).ok())
        .map(|run| run.unavailable)
        .unwrap_or_default()
}

/// The program the LaunchAgent runs.
fn installed_program(plist: &Path) -> Option<PathBuf> {
    let output = Command::new("/usr/bin/plutil")
        .args(["-extract", "ProgramArguments.0", "raw", "-o", "-"])
        .arg(plist)
        .output()
        .ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    output
        .status
        .success()
        .then(|| PathBuf::from(text.trim_end_matches('\n')))
}

/// The last exit code, from text whose format Apple does not promise.
fn last_exit(text: &str) -> Option<i32> {
    text.lines()
        .find_map(|line| line.trim().strip_prefix("last exit code = "))
        .and_then(|value| value.split([':', ' ']).next()?.parse().ok())
}

/// The signal that ended the last run, if one did.
fn last_signal(text: &str) -> Option<&str> {
    text.lines()
        .find_map(|line| line.trim().strip_prefix("last terminating signal = "))
        .filter(|signal| !signal.starts_with('0'))
}

/// Why launchd could not start the job, such as after an upgrade replaced
/// the program that it had checked.
fn spawn_failure(text: &str) -> Option<String> {
    let value = |key: &str| {
        text.lines()
            .find_map(|line| line.trim().strip_prefix(key))
            .map(str::trim)
    };
    // A reason alone may be left from a failure that a later start fixed.
    if value("job state = ") != Some("spawn failed") {
        return None;
    }
    Some(match value("last exit reason = ") {
        Some(reason) => format!("launchd could not start it: {reason}"),
        None => "launchd could not start it".into(),
    })
}

/// Whether the last run had problems. A space that stalled, rather than one
/// whose disk was away, is one.
fn had_problems(run: &LastRun) -> bool {
    !run.ok || run.unavailable.iter().any(|why| why.contains(run::STALLED))
}

/// The first line of `status` and the problems that launchd shows, from
/// what `launchctl print` printed.
fn job_summary(
    installed: bool,
    loaded: bool,
    text: &str,
    unicode: bool,
) -> (&'static str, Vec<String>) {
    let mut problems = Vec::new();
    let failure = spawn_failure(text).filter(|_| loaded);
    let headline = match (installed, loaded) {
        (true, true) if failure.is_some() => "Installed, but it cannot start.",
        (true, true) => "Installed. It runs every 15 minutes.",
        (true, false) => "Installed but not loaded. Run `sublet service install` again.",
        (false, true) => "Loaded, but its file is missing. Run `sublet service install` again.",
        (false, false) => "Not installed.",
    };
    match failure {
        // The exit code that launchd sets then is not from a run.
        Some(failure) => problems.push(format!(
            "{}. Run `sublet service install` again.",
            text::clean(&failure, unicode)
        )),
        None if loaded => {
            if let Some(code) = last_exit(text).filter(|code| *code != 0) {
                problems.push(format!("the last run ended with code {code}."));
            }
            if let Some(signal) = last_signal(text) {
                problems.push(format!(
                    "the last run was stopped by {}.",
                    text::clean(signal, unicode)
                ));
            }
        }
        None => {}
    }
    (headline, problems)
}

pub fn status() -> Result<()> {
    let printed = launchctl(&["print", &format!("{}/{LABEL}", domain())])?;
    let loaded = printed.status.success();
    let text = String::from_utf8_lossy(&printed.stdout);
    let unicode = text::unicode();
    let (headline, problems) = job_summary(is_installed(), loaded, &text, unicode);
    say!("{headline}");
    if is_installed() {
        match installed_program(&plist_path()?) {
            Some(program) if !run::is_program(&program) => say!(
                "Problem: {} cannot be run. Run `sublet service install` again.",
                text::clean(&program.display().to_string(), unicode)
            ),
            Some(_) => {}
            None => say!("Problem: its file cannot be read. Run `sublet service install` again."),
        }
    }
    let root = store::home()?.join(".sublet");
    for problem in problems {
        say!("Problem: {problem}");
    }
    let last = fs::read(root.join(LAST_RUN))
        .ok()
        .and_then(|text| serde_json::from_slice::<LastRun>(&text).ok());
    if let Some(run) = last {
        say!(
            "Last finished run: {} ({} ago), {}, {} deleted.",
            clock::format(run.finished),
            duration::format(scan::now().saturating_sub(run.finished)),
            if had_problems(&run) {
                "with problems"
            } else {
                "no problems"
            },
            run.deleted
        );
        if let Some(why) = run.unchecked {
            say!(
                "It could not check for merges: {}",
                text::clean(&why, unicode)
            );
        }
        for why in run.unavailable {
            say!("It skipped folders: {}", text::clean(&why, unicode));
        }
        for why in run.kept {
            say!("It kept {}", text::clean(&why, unicode));
        }
        for why in run.low_space {
            say!("It was low on space: {}", text::clean(&why, unicode));
        }
    } else if loaded {
        say!("No finished run is recorded yet.");
    }
    let now = scan::now();
    let spaces = crate::space::load(&root).unwrap_or_default();
    for block in crate::blocked::load_at(&root, now) {
        let name = spaces
            .iter()
            .find(|space| space.id == block.space)
            .map_or("a storage space", |space| &space.name);
        let line = crate::blocked::line(&block, name, now);
        let line = format!("Agents: {line}. {}.", block.message);
        say!("{}", text::clean(&line, unicode));
    }
    if crate::setup::is_outdated() {
        say!("{}", crate::setup::OUTDATED);
    }
    let log = root.join("reap.log").display().to_string();
    say!("Log: {}", text::clean(&log, unicode));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_is_valid() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.plist");
        fs::write(&file, plist("/a & b/<sublet>", "/l & g")).unwrap();
        let run = |args: &[&str]| {
            Command::new("/usr/bin/plutil")
                .args(args)
                .arg(&file)
                .output()
                .unwrap()
        };
        assert!(run(&["-lint"]).status.success());
        let program = run(&["-extract", "ProgramArguments.0", "raw", "-o", "-"]);
        assert_eq!(
            String::from_utf8_lossy(&program.stdout).trim(),
            "/a & b/<sublet>"
        );
    }

    #[test]
    fn reads_the_program_and_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.plist");
        assert_eq!(installed_program(&file), None);
        fs::write(&file, plist("/a & b/<sublet>", "/l")).unwrap();
        assert_eq!(installed_program(&file), Some("/a & b/<sublet>".into()));
        for (text, code) in [
            ("\tlast exit code = 1\n", Some(1)),
            ("\tlast exit code = 78: EX_CONFIG\n", Some(78)),
            ("\tlast exit code = (never exited)\n", None),
            ("something else", None),
        ] {
            assert_eq!(last_exit(text), code, "{text}");
        }
    }

    #[test]
    fn reads_the_signal() {
        let text = "\tlast terminating signal = Killed: 9\n";
        assert_eq!(last_signal(text), Some("Killed: 9"));
        assert_eq!(last_signal("\tlast exit code = 0\n"), None);
    }

    #[test]
    fn reads_a_failed_start() {
        let failed = "io.github.chasebank87.sublet = {\n\tactive count = 0\n\tstate = not running\n\
            \tlast exit code = 78: EX_CONFIG\n\tlast exit reason = OS_REASON_CODESIGNING\n\
            \tendpoints = {\n\t\t\"x\" = {\n\t\t\tstate = active\n\t\t}\n\t}\n\
            \tjob state = spawn failed\n}\n";
        assert_eq!(
            spawn_failure(failed).as_deref(),
            Some("launchd could not start it: OS_REASON_CODESIGNING")
        );
        let no_reason = "\tjob state = spawn failed\n";
        assert_eq!(
            spawn_failure(no_reason).as_deref(),
            Some("launchd could not start it")
        );
        let fine = "\tlast exit code = 0\n\tlast exit reason = OS_REASON_CODESIGNING\n\
            \tjob state = exited\n";
        assert_eq!(spawn_failure(fine), None);
        assert_eq!(spawn_failure(""), None);
    }

    #[test]
    fn status_says_a_job_that_cannot_start() {
        let failed = "\tlast exit code = 78: EX_CONFIG\n\
            \tlast exit reason = OS_REASON_CODESIGNING\n\tjob state = spawn failed\n";
        let (headline, problems) = job_summary(true, true, failed, false);
        assert_eq!(headline, "Installed, but it cannot start.");
        // The exit code is launchd's, not one from a run.
        assert_eq!(
            problems,
            [
                "launchd could not start it: OS_REASON_CODESIGNING. Run `sublet service install` \
              again."
            ]
        );
        // A job that is not loaded shows nothing from launchd.
        let (headline, problems) = job_summary(true, false, failed, false);
        assert_eq!(
            headline,
            "Installed but not loaded. Run `sublet service install` again."
        );
        assert!(problems.is_empty(), "{problems:?}");
        let ran = "\tlast exit code = 1\n\tjob state = exited\n";
        let (headline, problems) = job_summary(true, true, ran, false);
        assert_eq!(headline, "Installed. It runs every 15 minutes.");
        assert_eq!(problems, ["the last run ended with code 1."]);
    }

    #[test]
    fn a_stalled_space_is_a_problem() {
        let last = |ok, unavailable: &str| LastRun {
            finished: 1,
            ok,
            deleted: 0,
            unchecked: None,
            unavailable: vec![unavailable.to_string()],
            kept: Vec::new(),
            low_space: Vec::new(),
        };
        let away = "storage space a is not available: it is not connected";
        assert!(!had_problems(&last(true, away)));
        assert!(had_problems(&last(false, away)));
        let stalled = format!("storage space a is not available: {}", run::STALLED);
        assert!(had_problems(&last(true, &stalled)));
    }

    #[test]
    fn large_logs_are_rotated_once() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("reap.log");
        fs::write(&log, "small").unwrap();
        rotate_log(dir.path());
        assert!(log.exists());
        fs::write(dir.path().join("reap.log.1"), "older").unwrap();
        fs::write(&log, vec![b'x'; MAX_LOG as usize + 1]).unwrap();
        rotate_log(dir.path());
        assert!(!log.exists());
        assert!(fs::metadata(dir.path().join("reap.log.1")).unwrap().len() > MAX_LOG);
    }

    #[test]
    fn runs_are_recorded() {
        let dir = tempfile::tempdir().unwrap();
        let run = Run {
            ok: true,
            deleted: 2,
            unchecked: Some("why".into()),
            unavailable: vec!["away".into()],
            kept: vec!["/leases/x: it has no lease record".into()],
            low_space: vec!["the internal disk has 1 GB free".into()],
        };
        record_run(dir.path(), run);
        let text = fs::read(dir.path().join(LAST_RUN)).unwrap();
        let run: LastRun = serde_json::from_slice(&text).unwrap();
        assert!(run.ok && run.deleted == 2 && run.unchecked.as_deref() == Some("why"));
        assert_eq!(run.kept, ["/leases/x: it has no lease record"]);
        assert_eq!(run.low_space, ["the internal disk has 1 GB free"]);
        assert_eq!(last_unavailable(dir.path()), ["away"]);
        // Older versions read one reason as a string, and none as missing.
        let old = |text: &[u8]| serde_json::from_slice::<serde_json::Value>(text).unwrap();
        assert_eq!(old(&text)["low_space"], "the internal disk has 1 GB free");
        let reasons = |low_space: Vec<&str>| Run {
            ok: true,
            deleted: 0,
            unchecked: None,
            unavailable: Vec::new(),
            kept: Vec::new(),
            low_space: low_space.into_iter().map(String::from).collect(),
        };
        record_run(dir.path(), reasons(vec![]));
        let text = fs::read(dir.path().join(LAST_RUN)).unwrap();
        assert!(old(&text).get("low_space").is_none());
        // Each place that stayed low is kept, in order.
        let both = vec![
            "the internal disk has 1 GB free",
            "leases on storage space a use 6 MB, over their limit of 2.5 MB",
        ];
        record_run(dir.path(), reasons(both.clone()));
        let text = fs::read(dir.path().join(LAST_RUN)).unwrap();
        let run: LastRun = serde_json::from_slice(&text).unwrap();
        assert_eq!(run.low_space, both);
        // Older versions wrote one reason, or none.
        let old = r#"{"finished":1,"ok":true,"deleted":0,"unchecked":null"#;
        for (rest, low_space) in [
            ("}", vec![]),
            (",\"low_space\":null}", vec![]),
            (",\"low_space\":\"x\"}", vec!["x"]),
        ] {
            let run: LastRun = serde_json::from_str(&format!("{old}{rest}")).unwrap();
            assert_eq!(run.low_space, low_space);
        }
    }
}
