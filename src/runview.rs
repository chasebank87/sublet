//! `sublet runs`, and the Runs section of `sublet list`: one block per run,
//! running runs first, then the waitlist in order, then kept places.
//!
//! Reading takes `runs.lock` for a moment to see whose `sublet` process
//! still lives, but changes nothing. Tidying is left to the next pass.

use crate::{
    duration, host,
    runs::{self, Run, Runs, Source, State},
    store::BadRecords,
    text,
};
use anyhow::Result;
use std::{io, path::Path};

/// A run held this long may be a server that should not be in a run.
pub const LONG: u64 = 2 * 60 * 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Running,
    /// Its `sublet` process stopped, and its command still runs.
    Orphaned,
    /// On the waitlist, at this place from 1.
    Waiting(usize),
    /// On the waitlist, but its `sublet` process is stopped, such as by
    /// Ctrl-Z, so it holds up nobody until it goes on.
    Stopped,
    /// Its `sublet` process stopped waiting.
    Kept,
    /// Its `sublet` process and command are gone. The next pass takes it
    /// back.
    Ended,
}

#[derive(Debug, Clone)]
pub struct Shown {
    pub run: Run,
    pub status: Status,
}

/// Every run, in the order they are shown, with records that cannot be read
/// listed apart. Looking creates nothing.
pub fn read(root: &Path) -> Result<(Vec<Shown>, BadRecords)> {
    // A process stopped while it holds the lock must not hold up `sublet
    // list`, which shows folders first.
    read_with(root, |runs| {
        runs.try_lock(std::time::Duration::from_secs(5))
    })?
    .map(|(shown, bad, _)| (shown, bad))
    .ok_or_else(runs::busy)
}

/// Like `read`, but only if `runs.lock` is free now. None means it is busy.
/// The dashboard reads runs this way, so drawing never waits on the lock.
/// The count is of the unreadable records a live `sublet` still holds,
/// which an admission pass counts at the default size.
pub fn read_now(root: &Path) -> Result<Option<(Vec<Shown>, BadRecords, usize)>> {
    read_with(root, Runs::lock_now)
}

fn read_with(
    root: &Path,
    lock: impl FnOnce(&Runs) -> Result<Option<runs::Guard>>,
) -> Result<Option<(Vec<Shown>, BadRecords, usize)>> {
    if !root.join(runs::DIR).is_dir() {
        return Ok(Some((Vec::new(), Vec::new(), 0)));
    }
    let runs = Runs::open(root)?;
    let Some(lock) = lock(&runs)? else {
        return Ok(None);
    };
    let (all, bad) = runs.list()?;
    let now = crate::scan::now();
    let mut shown = Vec::new();
    for run in all {
        let held = runs.is_held(&lock, &run.ticket);
        let status = match run.state {
            State::Running if held => Status::Running,
            State::Running if run.is_orphaned(now) => Status::Orphaned,
            State::Running => Status::Ended,
            // Numbered as a pass numbers it, which leaves stopped runs out.
            State::Waiting if held && run.sublet.is_stopped() => Status::Stopped,
            // The next pass keeps the place of a run whose process is gone.
            State::Waiting if held => Status::Waiting(0),
            State::Waiting | State::Kept => Status::Kept,
        };
        shown.push(Shown { run, status });
    }
    let held_bad = runs.count_held(&lock, &bad);
    drop(lock);
    shown.sort_by_key(|shown| {
        let rank = match shown.status {
            Status::Running | Status::Orphaned | Status::Ended => 0,
            Status::Waiting(_) | Status::Stopped => 1,
            Status::Kept => 2,
        };
        (rank, shown.run.seq)
    });
    let mut place = 0;
    for shown in &mut shown {
        if let Status::Waiting(at) = &mut shown.status {
            place += 1;
            *at = place;
        }
    }
    Ok(Some((shown, bad, held_bad)))
}

/// Writes one block per run.
pub fn print(out: &mut impl io::Write, shown: &[Shown], now: u64, unicode: bool) -> io::Result<()> {
    for Shown { run, status } in shown {
        let clean = |text: &str| text::clean(text, unicode);
        writeln!(out, "{}", run.ticket)?;
        let project = clean(&run.project.display().to_string());
        writeln!(out, "  project    {project}")?;
        writeln!(out, "  name       {}", clean(&run.name))?;
        writeln!(out, "  program    {}", clean(&run.program))?;
        let agent = run.agent.as_deref().unwrap_or("-");
        writeln!(out, "  agent      {agent}")?;
        let cores = match run.granted {
            Some(granted) if granted != run.cpu => format!("{granted}, asked for {}", run.cpu),
            _ => run.cpu.to_string(),
        };
        writeln!(out, "  cpu        {cores}")?;
        let live = match run.live {
            Some(live) => format!(", {} in use", host::memory(live)),
            None => String::new(),
        };
        writeln!(out, "  memory     {}{live}", host::memory(run.memory))?;
        let state = match status {
            Status::Running => "running".to_string(),
            Status::Orphaned => {
                "orphaned: its sublet process stopped, and its command still runs".into()
            }
            Status::Waiting(place) => format!("waiting #{place}"),
            Status::Stopped => {
                "stopped: its sublet process is paused, so other runs go ahead of it".into()
            }
            Status::Kept => "kept: the same command run again takes this place back".into(),
            Status::Ended => "ended: the next check takes it back".into(),
        };
        let idle = match run.idle_since {
            Some(since) if *status == Status::Running && run.is_idle(now) => format!(
                ", idle for {}, so it counts as 1 core",
                duration::format(now.saturating_sub(since))
            ),
            _ => String::new(),
        };
        writeln!(out, "  state      {state}{idle}")?;
        match (status, run.started) {
            (Status::Running | Status::Orphaned | Status::Ended, Some(started)) => {
                let held = now.saturating_sub(started);
                // A run is meant for one build or test suite, not a server.
                let long = match held > LONG && *status != Status::Ended {
                    true => format!(
                        ", over 2h. If it is a server or a watcher, end it with `sublet release \
                         --run {}`",
                        run.ticket
                    ),
                    false => String::new(),
                };
                writeln!(out, "  held       {}{long}", ago(held))?;
            }
            _ => writeln!(out, "  waited     {}", ago(now.saturating_sub(run.joined)))?,
        }
        let source = match &run.source {
            Source::Flags => "--cpu or --memory".to_string(),
            Source::Size => "--size".into(),
            Source::BuiltIn => format!("the built-in size for {}", clean(&run.program)),
            Source::Default => "the host default".into(),
            Source::Later(source) => format!("{}, from a later sublet", clean(source)),
        };
        writeln!(out, "  sized by   {source}")?;
    }
    Ok(())
}

/// Such as `40s`, `12m` or `3h 4m`.
pub fn ago(seconds: u64) -> String {
    match seconds {
        s if s < 60 => format!("{s}s"),
        s => duration::format(s),
    }
}

/// Prints `sublet runs`.
pub fn list(root: &Path) -> Result<()> {
    let unicode = text::unicode();
    let (shown, bad) = read(root)?;
    let mut out = io::stdout().lock();
    if shown.is_empty() {
        io::Write::write_all(
            &mut out,
            b"No runs. Start one with `sublet run -- COMMAND`.\n",
        )?;
    }
    print(&mut out, &shown, crate::scan::now(), unicode)?;
    for (name, error) in bad {
        warn!(
            "sublet: {}",
            text::clean(&format!("{name}: {error:#}"), unicode)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{host::GB, procs::Proc, runs::Ask, scan};
    use std::{fs, process::Command};

    #[test]
    fn an_unreadable_record_with_no_sublet_is_not_held() {
        let dir = tempfile::tempdir().unwrap();
        Runs::open(dir.path()).unwrap();
        let record = dir.path().join(runs::DIR).join("0123456789abcdef.json");
        fs::write(record, "not json").unwrap();
        let (shown, bad, held) = read_now(dir.path()).unwrap().unwrap();
        assert!(shown.is_empty());
        assert_eq!((bad.len(), held), (1, 0));
    }

    fn ask(project: &str, name: &str, cpu: u32) -> Ask {
        Ask {
            project: project.into(),
            name: name.into(),
            program: "cargo".into(),
            args: runs::hash_args(&["cargo", "test"]),
            agent: Some("claude".into()),
            cpu,
            memory: 9 * GB,
            source: Source::BuiltIn,
        }
    }

    fn text(shown: &[Shown], now: u64) -> String {
        let mut out = Vec::new();
        print(&mut out, shown, now, true).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn running_runs_come_first_then_the_waitlist() {
        let dir = tempfile::tempdir().unwrap();
        // Looking creates nothing.
        assert!(read(dir.path()).unwrap().0.is_empty());
        assert!(!dir.path().join(runs::DIR).exists());
        let runs = Runs::open(dir.path()).unwrap();
        let lock = runs.lock().unwrap();
        let now = scan::now();
        let mut holders = Vec::new();
        let mut join = |project: &str, cpu: u32, running: Option<u32>| {
            let seq = runs::next_seq(&runs.list().unwrap().0);
            let mut run = Run::new(ask(project, "cargo", cpu), seq, now - 600).unwrap();
            let holder = runs.join(&lock, &mut run).unwrap();
            if let Some(granted) = running {
                run.state = State::Running;
                run.granted = Some(granted);
                run.started = Some(now - 3 * 60 * 60);
                run.live = Some(3 * GB);
                holder.save(&run).unwrap();
            }
            holders.push(holder);
            run
        };
        let waiting = join("/p/a", 6, None);
        let first = join("/p/b", 6, Some(4));
        let second = join("/p/c", 2, Some(2));
        let last = join("/p/d", 6, None);
        drop(lock);
        let (shown, bad) = read(dir.path()).unwrap();
        assert!(bad.is_empty());
        let order: Vec<_> = shown.iter().map(|s| (&s.run.ticket, s.status)).collect();
        assert_eq!(
            order,
            [
                (&first.ticket, Status::Running),
                (&second.ticket, Status::Running),
                (&waiting.ticket, Status::Waiting(1)),
                (&last.ticket, Status::Waiting(2)),
            ]
        );
        let text = text(&shown, now);
        let block = format!(
            "{}\n  project    /p/b\n  name       cargo\n  program    cargo\n  agent      claude\n  \
             cpu        4, asked for 6\n  memory     9 GB, 3 GB in use\n  state      running\n  \
             held       3h, over 2h. If it is a server or a watcher, end it with `sublet release \
             --run {}`\n  sized by   the built-in size for cargo\n",
            first.ticket, first.ticket
        );
        assert!(text.starts_with(&block), "{text}");
        assert!(
            text.contains("  state      waiting #2\n  waited     10m\n"),
            "{text}"
        );
        // A run held under 2 hours has no warning.
        let short = text_of(&shown[1], now - 3 * 60 * 60 + 59 * 60);
        assert!(short.contains("  held       59m\n"), "{short}");
        drop(holders);
        // With their sublet processes gone, waiting runs show as kept and
        // running ones as ended. A process that another test forks can hold
        // a copy of a lock until it starts its program, so this may take a
        // moment.
        let gone = [Status::Ended, Status::Ended, Status::Kept, Status::Kept];
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let shown = loop {
            let (shown, _) = read(dir.path()).unwrap();
            let states: Vec<_> = shown.iter().map(|s| s.status).collect();
            if states == gone {
                break shown;
            }
            assert!(std::time::Instant::now() < deadline, "{states:?}");
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert!(!text_of(&shown[0], now).contains("over 2h"));
    }

    fn text_of(shown: &Shown, now: u64) -> String {
        text(std::slice::from_ref(shown), now)
    }

    #[test]
    fn an_orphaned_run_shows_as_orphaned() {
        let dir = tempfile::tempdir().unwrap();
        let runs = Runs::open(dir.path()).unwrap();
        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        {
            let lock = runs.lock().unwrap();
            let mut run = Run::new(ask("/p/a", "cargo", 6), 1, scan::now()).unwrap();
            let holder = runs.join(&lock, &mut run).unwrap();
            run.state = State::Running;
            run.granted = Some(6);
            run.started = Some(scan::now());
            run.command = Proc::of(child.id() as i32);
            holder.save(&run).unwrap();
        }
        // A process that another test forks can hold a copy of the lock
        // until it starts its program.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let shown = loop {
            let (shown, _) = read(dir.path()).unwrap();
            if shown[0].status != Status::Running {
                break shown;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        assert_eq!(shown[0].status, Status::Orphaned);
        assert!(text_of(&shown[0], scan::now()).contains("  state      orphaned: "));
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(read(dir.path()).unwrap().0[0].status, Status::Ended);
        // A record that cannot be read is listed apart.
        fs::write(dir.path().join("runs/0123456789abcdef.json"), "{").unwrap();
        assert_eq!(read(dir.path()).unwrap().1.len(), 1);
    }
}
