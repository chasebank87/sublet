//! Runs other programs with a time limit.

use anyhow::{Context, Result, bail};
use std::{
    env,
    io::{self, Read, Write},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{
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

/// Runs `work` on a thread, because a dead network folder can block any file
/// lookup without end. After the limit, the thread is left behind.
pub fn limited<T: Send + 'static>(
    limit: Duration,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let (send, receive) = mpsc::channel();
    thread::spawn(move || {
        let _ = send.send(work());
    });
    match receive.recv_timeout(limit) {
        Ok(result) => result,
        Err(_) => bail!(STALLED),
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
