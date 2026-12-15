//! Runs other programs: with a time limit, or for `sublet run`, as the
//! caller's own command.

use anyhow::{Context, Result, bail};
use signal_hook::consts::{SIGHUP, SIGINT, SIGQUIT, SIGTERM};
use std::{
    env,
    io::{self, Read, Write},
    os::unix::process::{CommandExt, ExitStatusExt},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Output, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

/// Runs a command, sending it `input`. When the limit passes, the command and
/// its children are killed and the result is an error, never partial output.
pub fn output(command: &mut Command, input: &[u8], limit: Duration) -> Result<Output> {
    let end = Instant::now() + limit;
    let name = command.get_program().to_string_lossy().into_owned();
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .with_context(|| format!("run {name}"))?;
    let stdin = child.stdin.take();
    let input = input.to_vec();
    thread::spawn(move || stdin.map(|mut pipe| pipe.write_all(&input)));
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let Some(status) = wait(&mut child, end)? else {
        kill(child);
        bail!("{name} took longer than {} seconds", limit.as_secs());
    };
    // A grandchild can keep a pipe open after the command ends.
    let group = child.id();
    let read = |pipe: mpsc::Receiver<io::Result<Vec<u8>>>| -> Result<Vec<u8>> {
        match pipe.recv_timeout(end.saturating_duration_since(Instant::now())) {
            Ok(result) => Ok(result?),
            Err(_) => {
                kill_group(group);
                bail!("{name} did not close its output")
            }
        }
    };
    Ok(Output {
        status,
        stdout: read(stdout)?,
        stderr: read(stderr)?,
    })
}

fn drain(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<io::Result<Vec<u8>>> {
    let (send, receive) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = match pipe {
            Some(mut pipe) => pipe.read_to_end(&mut bytes).map(|_| bytes),
            None => Ok(bytes),
        };
        let _ = send.send(result);
    });
    receive
}

fn wait(child: &mut Child, end: Instant) -> Result<Option<std::process::ExitStatus>> {
    let mut pause = Duration::from_millis(1);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if Instant::now() >= end {
            return Ok(None);
        }
        thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(20));
    }
}

fn kill_group(id: u32) {
    if let Some(group) = rustix::process::Pid::from_raw(id as i32) {
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    }
}

/// Kills a process and its children without waiting. One that is stuck in the
/// kernel, such as on a dead network folder, ends only later.
fn kill(mut child: Child) {
    kill_group(child.id());
    let _ = child.kill();
    thread::spawn(move || child.wait());
}

pub const STALLED: &str = "a disk did not respond";

/// The error of `limited` when its limit passed. The work goes on in the
/// thread that was left behind, and this can still tell when it ends.
#[derive(Debug)]
pub struct Stalled(Arc<(Mutex<bool>, Condvar)>);

impl Stalled {
    /// Whether the work left behind ends within `limit`. A slow disk ends
    /// it soon after; an access that macOS holds for a prompt does not.
    pub fn ends_within(&self, limit: Duration) -> bool {
        let (done, changed) = &*self.0;
        let done = done.lock().unwrap_or_else(|e| e.into_inner());
        let (done, _) = changed
            .wait_timeout_while(done, limit, |done| !*done)
            .unwrap_or_else(|e| e.into_inner());
        *done
    }
}

impl std::fmt::Display for Stalled {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(STALLED)
    }
}

impl std::error::Error for Stalled {}

/// Runs `work` on a thread, because a dead network folder can block any file
/// lookup without end. After the limit, the thread is left behind, and the
/// error is a `Stalled`.
pub fn limited<T: Send + 'static>(
    limit: Duration,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let (send, receive) = mpsc::channel();
    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let ended = Arc::clone(&done);
    thread::spawn(move || {
        let result = work();
        let (done, changed) = &*ended;
        *done.lock().unwrap_or_else(|e| e.into_inner()) = true;
        changed.notify_all();
        let _ = send.send(result);
    });
    match receive.recv_timeout(limit) {
        Ok(result) => result,
        Err(_) => Err(Stalled(done).into()),
    }
}

/// How many folders are measured at once.
pub const MEASURERS: usize = 4;

/// Runs `work` on each item on up to `workers` threads. `done` receives each
/// result with its index as soon as it is ready, and stops the rest by
/// returning false.
pub fn each<T: Sync, R: Send>(
    items: &[T],
    workers: usize,
    work: impl Fn(&T) -> R + Sync,
    mut done: impl FnMut(usize, R) -> bool,
) {
    let next = AtomicUsize::new(0);
    let (send, receive) = mpsc::channel();
    thread::scope(|scope| {
        for _ in 0..workers.clamp(1, items.len().max(1)) {
            let (send, next, work) = (send.clone(), &next, &work);
            scope.spawn(move || {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(index) else { break };
                    if send.send((index, work(item))).is_err() {
                        break;
                    }
                }
            });
        }
        drop(send);
        for (index, result) in receive {
            if !done(index, result) {
                // The workers stop at their next send.
                next.store(items.len(), Ordering::Relaxed);
                break;
            }
        }
    });
}

/// Finds a program by absolute path. launchd gives jobs a PATH without the
/// Homebrew folders.
pub fn find(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH").unwrap_or_default();
    env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .chain(["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"].map(PathBuf::from))
        .map(|dir| dir.join(name))
        .find(|file| is_program(file))
}

pub fn is_program(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

/// Where a `sublet run` is, for its signals.
enum Phase {
    /// On the waitlist. The first stopping signal withdraws it.
    Waiting(Option<i32>),
    /// Its command runs with this pid.
    Running(i32),
    /// Its command ended and was reaped, so its pid may belong to another
    /// process now.
    Ended,
}

/// Catches the signals that stop a waiting run, and once its command runs,
/// passes them on to it, unless they went to the whole process group and so
/// reached the command already.
///
/// A signal the caller ignored, such as SIGHUP under `nohup`, stays ignored,
/// so the command still ignores it too.
pub struct Watch {
    phase: Arc<Mutex<Phase>>,
    canary: Arc<Mutex<Canary>>,
    caught: Vec<i32>,
    handle: signal_hook::iterator::Handle,
}

impl Watch {
    pub fn new() -> Result<Self> {
        let caught: Vec<i32> = [SIGINT, SIGTERM, SIGHUP, SIGQUIT]
            .into_iter()
            .filter(|signal| !is_ignored(*signal))
            .collect();
        // Handlers, unlike ignoring, are reset when the command starts, so
        // the command gets the signals as usual.
        let mut signals = signal_hook::iterator::Signals::new(&caught)?;
        let handle = signals.handle();
        let phase = Arc::new(Mutex::new(Phase::Waiting(None)));
        let shared = phase.clone();
        let canary = Arc::new(Mutex::new(Canary(None)));
        let watched = canary.clone();
        thread::spawn(move || {
            for signal in signals.forever() {
                // Not under the lock of the phase, which `exec` waits for.
                let running = matches!(
                    *shared.lock().unwrap_or_else(|e| e.into_inner()),
                    Phase::Running(_)
                );
                let hit = running && watched.lock().unwrap_or_else(|e| e.into_inner()).was_hit();
                let mut phase = shared.lock().unwrap_or_else(|e| e.into_inner());
                match *phase {
                    Phase::Waiting(ref mut withdrawn) => {
                        withdrawn.get_or_insert(signal);
                    }
                    Phase::Running(pid) => {
                        if let Some(signal) = passed_on(signal)
                            && let Some(pid) = rustix::process::Pid::from_raw(pid)
                        {
                            // A command such as `timeout` moves to a group of
                            // its own, which the signal did not reach.
                            let group = rustix::process::getpgid(Some(pid));
                            if !hit || group != Ok(rustix::process::getpgrp()) {
                                let _ = rustix::process::kill_process(pid, signal);
                            }
                        }
                    }
                    Phase::Ended => {}
                }
            }
        });
        Ok(Self {
            phase,
            canary,
            caught,
            handle,
        })
    }

    /// The signals it catches, for a waiting run to wake on.
    pub fn caught(&self) -> &[i32] {
        &self.caught
    }

    /// The signal that withdrew a waiting run, if one came.
    pub fn withdrawn(&self) -> Option<i32> {
        match *self.phase.lock().unwrap_or_else(|e| e.into_inner()) {
            Phase::Waiting(withdrawn) => withdrawn,
            _ => None,
        }
    }

    /// Notes a signal seen by other means, before the handler thread saw it.
    pub fn withdraw(&self, signal: i32) {
        if let Phase::Waiting(withdrawn) =
            &mut *self.phase.lock().unwrap_or_else(|e| e.into_inner())
        {
            withdrawn.get_or_insert(signal);
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.handle.close();
    }
}

fn passed_on(signal: i32) -> Option<rustix::process::Signal> {
    match signal {
        SIGTERM => Some(rustix::process::Signal::TERM),
        SIGHUP => Some(rustix::process::Signal::HUP),
        SIGINT => Some(rustix::process::Signal::INT),
        SIGQUIT => Some(rustix::process::Signal::QUIT),
        _ => None,
    }
}

/// A small process in sublet's process group that does nothing. A signal sent
/// to the whole group, such as by Ctrl-C, ends it, and one sent to sublet
/// alone does not. A command that got a signal itself must not get it twice,
/// because many tools take a second SIGINT as an order to skip their cleanup.
struct Canary(Option<Child>);

/// How long the canary may take to end after a signal.
const CANARY_LIMIT: Duration = Duration::from_millis(200);

impl Canary {
    /// `cat` ends when its input closes, so it never outlives sublet.
    fn start() -> Self {
        let started = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        Self(started.ok())
    }

    /// Whether the signal that just came went to the whole group.
    fn was_hit(&mut self) -> bool {
        let Some(child) = &mut self.0 else {
            return false;
        };
        let hit = matches!(wait(child, Instant::now() + CANARY_LIMIT), Ok(Some(_)));
        if hit {
            *self = Self::start();
        }
        hit
    }
}

impl Drop for Canary {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(target_os = "macos")]
fn is_ignored(signal: i32) -> bool {
    // SAFETY: the struct is plain data, for which all zeros is valid.
    let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: with no new action, the call only writes the current one into
    // `old`.
    let read = unsafe { libc::sigaction(signal, std::ptr::null(), &raw mut old) };
    read == 0 && old.sa_sigaction == libc::SIG_IGN
}

#[cfg(not(target_os = "macos"))]
fn is_ignored(_signal: i32) -> bool {
    false
}

/// Why `exec` did not return the command's status.
#[derive(Debug)]
pub enum Failed {
    /// A signal withdrew the run before its command started.
    Withdrawn(i32),
    /// The command could not start.
    Start(io::Error),
    /// The command started, but its end could not be read.
    Wait(io::Error),
}

/// Runs the caller's command in the caller's process group, with its input
/// and output, so that a tool that kills its whole group stops the command
/// too, and a terminal's Ctrl-C reaches both. `started` gets the pid once it
/// runs.
pub fn exec(
    command: &mut Command,
    watch: &Watch,
    started: impl FnOnce(u32),
) -> Result<ExitStatus, Failed> {
    take_child_signal(command);
    *watch.canary.lock().unwrap_or_else(|e| e.into_inner()) = Canary::start();
    let mut child = {
        let mut phase = watch.phase.lock().unwrap_or_else(|e| e.into_inner());
        if let Phase::Waiting(Some(signal)) = *phase {
            return Err(Failed::Withdrawn(signal));
        }
        let child = command.spawn().map_err(Failed::Start)?;
        *phase = Phase::Running(child.id() as i32);
        child
    };
    started(child.id());
    // Waits without reaping first, so that a signal passed on can never
    // reach a later process that gets the same pid.
    let pid = rustix::process::Pid::from_child(&child);
    let options = rustix::process::WaitIdOptions::EXITED | rustix::process::WaitIdOptions::NOWAIT;
    while let Err(rustix::io::Errno::INTR) =
        rustix::process::waitid(rustix::process::WaitId::Pid(pid), options)
    {}
    *watch.phase.lock().unwrap_or_else(|e| e.into_inner()) = Phase::Ended;
    *watch.canary.lock().unwrap_or_else(|e| e.into_inner()) = Canary(None);
    child.wait().map_err(Failed::Wait)
}

/// A caller that ignores SIGCHLD makes macOS reap the command as soon as it
/// ends, so its exit code would be lost, and a signal passed on could reach a
/// later process with its pid. Sublet takes SIGCHLD back for itself, and the
/// command still starts with it ignored, as the caller left it.
#[cfg(target_os = "macos")]
fn take_child_signal(command: &mut Command) {
    if !is_ignored(libc::SIGCHLD) {
        return;
    }
    // SAFETY: setting a signal to its default action is always allowed.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };
    // SAFETY: `signal` is async-signal-safe, so it may run between fork and
    // exec.
    unsafe {
        command.pre_exec(|| {
            libc::signal(libc::SIGCHLD, libc::SIG_IGN);
            Ok(())
        });
    }
}

#[cfg(not(target_os = "macos"))]
fn take_child_signal(_command: &mut Command) {}

/// The exit code for a command's status: its own code, or 128 plus the
/// signal that ended it, as shells report it.
pub fn code(status: ExitStatus) -> u8 {
    match (status.code(), status.signal()) {
        (Some(code), _) => code as u8,
        (None, Some(signal)) => (128 + signal) as u8,
        (None, None) => 125,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn each_runs_every_item_once_and_can_stop() {
        let items: Vec<u64> = (0..100).collect();
        let mut seen = vec![0; 100];
        super::each(
            &items,
            4,
            |n| n * 2,
            |index, doubled| {
                assert_eq!(doubled, items[index] * 2);
                seen[index] += 1;
                true
            },
        );
        assert!(seen.iter().all(|&count| count == 1));
        let mut taken = 0;
        super::each(
            &items,
            4,
            |n| *n,
            |_, _| {
                taken += 1;
                taken < 3
            },
        );
        assert_eq!(taken, 3);
        super::each(&[] as &[u8], 4, |_| (), |_, ()| true);
    }

    use super::*;

    fn sh(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        command
    }

    #[test]
    fn a_stall_tells_when_the_work_ends() {
        let error = limited(Duration::from_millis(10), || {
            thread::sleep(Duration::from_millis(100));
            Ok(())
        })
        .unwrap_err()
        .context("storage space a is not available");
        assert!(format!("{error:#}").ends_with(STALLED));
        let stalled = error
            .chain()
            .find_map(|cause| cause.downcast_ref::<Stalled>())
            .unwrap();
        assert!(stalled.ends_within(Duration::from_secs(10)));
        let (send, receive) = mpsc::channel::<()>();
        let error = limited(Duration::from_millis(10), move || {
            let _ = receive.recv();
            Ok(())
        })
        .unwrap_err();
        let stalled = error.downcast_ref::<Stalled>().unwrap();
        assert!(!stalled.ends_within(Duration::from_millis(50)));
        drop(send);
        assert!(stalled.ends_within(Duration::from_secs(10)));
    }

    #[test]
    fn passes_input_and_returns_output() {
        let result = output(
            &mut sh("cat; echo e >&2; exit 3"),
            b"hi",
            Duration::from_secs(10),
        );
        let result = result.unwrap();
        assert_eq!(
            (&result.stdout[..], &result.stderr[..]),
            (&b"hi"[..], &b"e\n"[..])
        );
        assert_eq!(result.status.code(), Some(3));
    }

    #[test]
    fn large_output_does_not_block() {
        let script = "head -c 1000000 /dev/zero; head -c 1000000 /dev/zero >&2";
        let result = output(&mut sh(script), &[], Duration::from_secs(20)).unwrap();
        assert_eq!(
            (result.stdout.len(), result.stderr.len()),
            (1_000_000, 1_000_000)
        );
    }

    #[test]
    fn a_stalled_lookup_is_an_error() {
        let wait = |time| {
            limited(Duration::from_millis(500), move || {
                thread::sleep(Duration::from_millis(time));
                Ok(time)
            })
        };
        assert_eq!(wait(0).unwrap(), 0);
        assert!(wait(5000).is_err());
    }

    #[test]
    fn a_stall_is_an_error() {
        // The second case leaves a grandchild holding the pipe.
        for script in ["echo partial; sleep 60", "sleep 60 & echo partial"] {
            let start = Instant::now();
            assert!(output(&mut sh(script), &[], Duration::from_millis(500)).is_err());
            assert!(start.elapsed() < Duration::from_secs(10), "{script}");
        }
    }
}
