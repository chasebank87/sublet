//! `sublet release --run`: ends a run, or takes it off the waitlist. Folder
//! leases do not change.
//!
//! A running or orphaned run's command and the processes under it get
//! SIGTERM, and SIGKILL if they still run 10 seconds later. Each is sent by
//! pid, never to a process group, because the command shares its group with
//! the agent that started it.

use crate::{
    procs::{self, Proc},
    runs::{Run, Runs, State},
    scan,
};
use anyhow::{Result, bail};
use rustix::process::{Pid, Signal, kill_process};
use std::{
    fmt,
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

/// How long the processes have to stop after SIGTERM.
const GRACE: Duration = Duration::from_secs(10);
/// How long to wait for a run that just started to record its command.
const STARTING: Duration = Duration::from_secs(5);

/// Which runs to end.
pub enum Which {
    /// The ticket that `sublet runs` shows.
    Ticket(String),
    /// This ticket, only while it waits or is kept. `sublet top` asks this
    /// way once the user agreed to take a run off the waitlist, so a run that
    /// started in the meantime is not ended without asking.
    Waiting(String),
    /// Every run with this project and name.
    Name { project: PathBuf, name: String },
}

/// No run has the ticket asked for. `was` is the state it had when the
/// call first read the records, if tidying took it back during the call,
/// such as a run whose processes were already gone.
#[derive(Debug)]
pub struct Missing {
    pub ticket: String,
    pub was: Option<State>,
}

impl fmt::Display for Missing {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(
            f,
            "no run has the ticket {}. `sublet runs` lists them",
            self.ticket
        )
    }
}

impl std::error::Error for Missing {}

/// Ends the runs, returning a line for each.
pub fn release(root: &Path, which: &Which) -> Result<Vec<String>> {
    release_with(root, which, GRACE)
}

fn release_with(root: &Path, which: &Which, grace: Duration) -> Result<Vec<String>> {
    let runs = Runs::open(root)?;
    let mut lines = Vec::new();
    let mut ending = Vec::new();
    {
        let lock = runs.lock()?;
        let now = scan::now();
        let (before, _) = runs.list()?;
        let taken = runs.tidy(&lock, now, false)?;
        runs.log_taken(&taken, now);
        let (all, _) = runs.list()?;
        let chosen: Vec<Run> = all
            .into_iter()
            .filter(|run| match which {
                Which::Ticket(ticket) | Which::Waiting(ticket) => run.ticket == *ticket,
                Which::Name { project, name } => run.project == *project && run.name == *name,
            })
            .collect();
        if chosen.is_empty() {
            match which {
                Which::Ticket(ticket) | Which::Waiting(ticket) => {
                    let was = before.iter().find(|run| run.ticket == *ticket);
                    return Err(Missing {
                        ticket: ticket.clone(),
                        was: was.map(|run| run.state),
                    }
                    .into());
                }
                Which::Name { name, .. } => {
                    bail!("no run in this project is named {name}. `sublet runs` lists them")
                }
            }
        }
        for run in chosen {
            match run.state {
                // Its `sublet run` finds the record gone, says so and exits 75.
                State::Waiting | State::Kept => {
                    runs.withdraw(&lock, &run.ticket)?;
                    lines.push(format!(
                        "Took run {} ({}) off the waitlist.",
                        run.ticket, run.program
                    ));
                }
                // The user agreed only to take it off the waitlist.
                State::Running if matches!(which, Which::Waiting(_)) => lines.push(format!(
                    "Run {} ({}) started in the meantime, so it still runs.",
                    run.ticket, run.program
                )),
                State::Running => ending.push(run),
            }
        }
    }
    for run in ending {
        lines.push(end(&runs, &run, grace)?);
    }
    Ok(lines)
}

/// Stops a running run's processes. Its `sublet run` then ends the run with
/// the command's exit code. An orphaned run is taken back here.
fn end(runs: &Runs, run: &Run, grace: Duration) -> Result<String> {
    let mut roots: Vec<Proc> = run.command.iter().chain(&run.sampled).copied().collect();
    if run.command.is_none() {
        // It was marked running a moment ago, and its command is starting.
        let deadline = Instant::now() + STARTING;
        while Instant::now() < deadline {
            if let Some(command) = recorded_command(runs, &run.ticket)? {
                roots.push(command);
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        // SIGTERM to `sublet` itself passes on to a command that starts, or
        // withdraws a run that has not. Its record goes first, so a run
        // withdrawn that way finds it gone, exits 75 and keeps no place. A
        // command that starts anyway writes its record back.
        if roots.is_empty() && run.sublet.is_alive() {
            let lock = runs.lock()?;
            let (all, _) = runs.list()?;
            let recorded = all.iter().find(|other| other.ticket == run.ticket);
            match recorded.and_then(|other| other.command) {
                // It was recorded just now.
                Some(command) => roots.push(command),
                None => {
                    runs.withdraw(&lock, &run.ticket)?;
                    roots.push(run.sublet);
                }
            }
        }
    }
    let killed = stop(&roots, grace);
    {
        let lock = runs.lock()?;
        let now = scan::now();
        let taken = runs.tidy(&lock, now, false)?;
        runs.log_taken(&taken, now);
        // A run withdrawn before its command started keeps no place.
        let (all, _) = runs.list()?;
        if all
            .iter()
            .any(|other| other.ticket == run.ticket && other.state != State::Running)
        {
            runs.withdraw(&lock, &run.ticket)?;
        }
    }
    let pid = run.command.or(roots.first().copied()).map(|p| p.pid);
    let what = match pid {
        Some(pid) => format!("{}, pid {pid}", run.program),
        None => run.program.clone(),
    };
    Ok(match killed {
        0 => format!("Ended run {} ({what}).", run.ticket),
        _ => format!(
            "Ended run {} ({what}). Some of its processes still ran {}s after SIGTERM, so they \
             got SIGKILL.",
            run.ticket,
            grace.as_secs()
        ),
    })
}

/// The command a run recorded, if it is still running.
fn recorded_command(runs: &Runs, ticket: &str) -> Result<Option<Proc>> {
    let _lock = runs.lock()?;
    let (all, _) = runs.list()?;
    Ok(all
        .into_iter()
        .find(|run| run.ticket == ticket)
        .and_then(|run| run.command))
}

/// How long a process may take to end after SIGKILL. One that is stuck in the
/// kernel takes longer, and the next cleanup takes its run back.
const KILLED: Duration = Duration::from_secs(2);

/// Sends SIGTERM to the processes and every process under them, then SIGKILL
/// to those still running after `grace`. Returns how many got SIGKILL.
fn stop(roots: &[Proc], grace: Duration) -> usize {
    // The whole tree is found first, because a child whose parent ends is
    // moved to launchd and can no longer be found under it.
    let mut found = procs::tree(roots);
    for proc in &found {
        send(*proc, Signal::TERM);
    }
    let deadline = Instant::now() + grace;
    loop {
        let alive: Vec<Proc> = found.iter().copied().filter(Proc::is_alive).collect();
        if alive.is_empty() {
            return 0;
        }
        // Children started while it stops get the signal too.
        for proc in procs::tree(&alive) {
            if !found.contains(&proc) {
                send(proc, Signal::TERM);
                found.push(proc);
            }
        }
        if Instant::now() >= deadline {
            let alive: Vec<Proc> = found.iter().copied().filter(Proc::is_alive).collect();
            for proc in &alive {
                send(*proc, Signal::KILL);
            }
            // SIGKILL takes a moment, and a run whose processes still live is
            // not taken back.
            let gone = Instant::now() + KILLED;
            while alive.iter().any(Proc::is_alive) && Instant::now() < gone {
                thread::sleep(Duration::from_millis(5));
            }
            return alive.len();
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Signals one process by pid, only while it is the same process.
fn send(proc: Proc, signal: Signal) {
    if proc.is_alive()
        && let Some(pid) = Pid::from_raw(proc.pid)
    {
        let _ = kill_process(pid, signal);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        host::GB,
        runs::{self, Ask, Source},
    };
    use std::{fs, process::Command};

    fn ask(name: &str) -> Ask {
        Ask {
            project: "/p/a".into(),
            name: name.into(),
            program: "sh".into(),
            args: runs::hash_args(&[name]),
            agent: None,
            cpu: 2,
            memory: GB,
            source: Source::Flags,
        }
    }

    /// A running run whose `sublet` process is gone, with this command.
    fn orphan(runs: &Runs, name: &str, command: &mut Command) -> (Run, std::process::Child) {
        let child = command.spawn().unwrap();
        let lock = runs.lock().unwrap();
        let seq = runs::next_seq(&runs.list().unwrap().0);
        // The holder is dropped, as if its sublet was killed.
        let mut run = Run::new(ask(name), seq, scan::now()).unwrap();
        let holder = runs.join(&lock, &mut run).unwrap();
        run.state = State::Running;
        run.granted = Some(2);
        run.started = Some(scan::now());
        run.command = Proc::of(child.id() as i32);
        holder.save(&run).unwrap();
        drop((holder, lock));
        wait_unheld(runs, &run.ticket);
        (run, child)
    }

    /// A process that another test forks can hold a copy of a run's lock
    /// until it starts its program.
    fn wait_unheld(runs: &Runs, ticket: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while runs.is_held(&runs.lock().unwrap(), ticket) {
            assert!(Instant::now() < deadline, "the run's lock is still held");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn an_orphaned_run_is_stopped_and_taken_back() {
        let dir = tempfile::tempdir().unwrap();
        let runs = Runs::open(dir.path()).unwrap();
        let pid_file = dir.path().join("pid");
        // The command ignores SIGTERM, and so does the process under it.
        let script = "trap '' TERM; /bin/sh -c 'trap \"\" TERM; echo $$ > \"$0\"; sleep 30' \"$1\"";
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script, "sh"]).arg(&pid_file);
        let (run, mut child) = orphan(&runs, "cargo", &mut command);
        let deadline = Instant::now() + Duration::from_secs(30);
        let inner = loop {
            let pid = fs::read_to_string(&pid_file)
                .ok()
                .and_then(|text| text.trim().parse().ok());
            if let Some(inner) = pid.and_then(Proc::of) {
                break inner;
            }
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        };
        let which = Which::Name {
            project: "/p/a".into(),
            name: "cargo".into(),
        };
        let start = Instant::now();
        let lines = release_with(dir.path(), &which, Duration::from_millis(500)).unwrap();
        assert!(start.elapsed() < Duration::from_secs(20));
        assert_eq!(lines.len(), 1);
        assert!(
            lines[0].starts_with(&format!(
                "Ended run {} (sh, pid {}). Some of its processes",
                run.ticket,
                child.id()
            )),
            "{lines:?}"
        );
        child.wait().unwrap();
        assert!(!inner.is_alive());
        assert!(runs.list().unwrap().0.is_empty());
        let log = fs::read_to_string(dir.path().join("reap.log")).unwrap();
        assert!(log.contains("took back a run whose sublet process stopped (sh, pid"));
        // Nothing is left to end.
        let error = release_with(dir.path(), &which, GRACE).unwrap_err();
        assert!(format!("{error}").contains("no run in this project is named cargo"));
        let error = release_with(dir.path(), &Which::Ticket(run.ticket), GRACE).unwrap_err();
        assert!(format!("{error}").contains("no run has the ticket"));
    }

    #[test]
    fn sigterm_is_enough_for_most_commands() {
        let dir = tempfile::tempdir().unwrap();
        let runs = Runs::open(dir.path()).unwrap();
        let (run, mut child) = orphan(&runs, "cargo", Command::new("/bin/sleep").arg("30"));
        let lines = release_with(dir.path(), &Which::Ticket(run.ticket.clone()), GRACE).unwrap();
        assert_eq!(
            lines,
            [format!(
                "Ended run {} (sh, pid {}).",
                run.ticket,
                child.id()
            )]
        );
        child.wait().unwrap();
        assert!(runs.list().unwrap().0.is_empty());
    }

    #[test]
    fn a_run_that_started_is_not_ended_as_a_waiting_one() {
        let dir = tempfile::tempdir().unwrap();
        let runs = Runs::open(dir.path()).unwrap();
        let (run, mut child) = orphan(&runs, "cargo", Command::new("/bin/sleep").arg("30"));
        let which = Which::Waiting(run.ticket.clone());
        let lines = release_with(dir.path(), &which, GRACE).unwrap();
        assert_eq!(
            lines,
            [format!(
                "Run {} (sh) started in the meantime, so it still runs.",
                run.ticket
            )]
        );
        assert!(Proc::of(child.id() as i32).is_some_and(|p| p.is_alive()));
        assert_eq!(runs.list().unwrap().0.len(), 1);
        child.kill().unwrap();
        child.wait().unwrap();
        // Once its processes are gone, tidying takes it back, and the call
        // fails as before for `sublet release --run`, saying what it was.
        let missing = |which: &Which| {
            let error = release_with(dir.path(), which, GRACE).unwrap_err();
            assert!(
                format!("{error}").contains("no run has the ticket"),
                "{error}"
            );
            error.downcast::<Missing>().unwrap().was
        };
        assert_eq!(
            missing(&Which::Ticket(run.ticket.clone())),
            Some(State::Running)
        );
        assert!(runs.list().unwrap().0.is_empty());
        assert_eq!(missing(&which), None);
    }

    #[test]
    fn a_kept_place_whose_time_ran_out_is_missing_as_kept() {
        let dir = tempfile::tempdir().unwrap();
        let runs = Runs::open(dir.path()).unwrap();
        let lock = runs.lock().unwrap();
        let mut run = Run::new(ask("lint"), 1, scan::now()).unwrap();
        let holder = runs.join(&lock, &mut run).unwrap();
        holder.keep(&lock, &mut run, 1).unwrap();
        drop((holder, lock));
        wait_unheld(&runs, &run.ticket);
        let which = Which::Ticket(run.ticket.clone());
        let error = release_with(dir.path(), &which, GRACE).unwrap_err();
        let missing = error.downcast::<Missing>().unwrap();
        assert_eq!(missing.was, Some(State::Kept));
        assert!(runs.list().unwrap().0.is_empty());
    }

    #[test]
    fn kept_places_are_taken_off_the_waitlist() {
        let dir = tempfile::tempdir().unwrap();
        let runs = Runs::open(dir.path()).unwrap();
        let lock = runs.lock().unwrap();
        let mut run = Run::new(ask("lint"), 1, scan::now()).unwrap();
        let holder = runs.join(&lock, &mut run).unwrap();
        holder.keep(&lock, &mut run, scan::now()).unwrap();
        drop((holder, lock));
        wait_unheld(&runs, &run.ticket);
        let which = Which::Name {
            project: "/p/a".into(),
            name: "lint".into(),
        };
        let lines = release_with(dir.path(), &which, GRACE).unwrap();
        assert_eq!(
            lines,
            [format!("Took run {} (sh) off the waitlist.", run.ticket)]
        );
        assert!(runs.list().unwrap().0.is_empty());
        assert_eq!(fs::read_dir(runs.dir()).unwrap().count(), 0);
    }
}
