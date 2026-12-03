//! The LaunchAgent that reaps every 15 minutes.

use crate::store::{self, write_atomic};
use anyhow::{Context, Result, bail, ensure};
use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::{Command, Output},
};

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
    ensure!(
        !program.canonicalize()?.starts_with(store_root),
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

pub fn status() -> Result<()> {
    say!(
        "{}",
        match (is_installed(), is_loaded()?) {
            (true, true) => "Installed and running every 15 minutes.",
            (true, false) => "Installed but not loaded. Run `sublet service install` again.",
            (false, true) => "Loaded, but its file is missing. Run `sublet service install` again.",
            (false, false) => "Not installed.",
        }
    );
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
}
