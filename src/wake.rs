//! Wakes a waiting run when anything in `runs/` changes or a signal comes.
//!
//! A run that ends removes its record, so the next run in line hears of it
//! at once instead of at its next look. Free memory changes without any file
//! changing, so a waiting run also looks again after a time limit.

use std::{path::Path, thread, time::Duration};

pub struct Waker {
    #[cfg(target_os = "macos")]
    queue: Option<Queue>,
}

impl Waker {
    /// Watches `dir` and `signals`. If the watch cannot be set up, waiting
    /// still works, only without the early wakeup.
    #[cfg(target_os = "macos")]
    pub fn new(dir: &Path, signals: &[i32]) -> Self {
        Self {
            queue: Queue::new(dir, signals),
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub fn new(_dir: &Path, _signals: &[i32]) -> Self {
        Self {}
    }

    /// Waits until something in the folder changes, a signal comes, or
    /// `limit` passes. Returns the signal, if one came. `stop` is checked
    /// while it sleeps without a watch.
    pub fn wait(&self, limit: Duration, stop: impl Fn() -> bool) -> Option<i32> {
        #[cfg(target_os = "macos")]
        if let Some(queue) = &self.queue
            && let Some(woke) = queue.wait(limit)
        {
            return woke;
        }
        let step = Duration::from_millis(100);
        let mut left = limit;
        while !left.is_zero() && !stop() {
            thread::sleep(left.min(step));
            left = left.saturating_sub(step);
        }
        None
    }
}

/// A random pause of 0 to 50 ms, so that a run that ends does not send every
/// waiting run for `runs.lock` at the same moment.
pub fn jitter() -> Duration {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .subsec_nanos();
    // Mixes in the pid, so runs woken at the same moment still differ.
    let mixed = (nanos ^ std::process::id().wrapping_mul(0x9e37_79b9)).wrapping_mul(0x85eb_ca6b);
    Duration::from_millis(u64::from(mixed >> 16) % 51)
}

#[cfg(target_os = "macos")]
struct Queue {
    queue: std::os::fd::OwnedFd,
    /// The watched folder, which stays open while it is watched.
    _dir: std::os::fd::OwnedFd,
}

#[cfg(target_os = "macos")]
impl Queue {
    fn new(dir: &Path, signals: &[i32]) -> Option<Self> {
        use std::os::{
            fd::{AsRawFd, FromRawFd, OwnedFd},
            unix::ffi::OsStrExt,
        };
        let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
        // SAFETY: the path is a valid C string, and the flags only open it
        // for events.
        let raw = unsafe { libc::open(path.as_ptr(), libc::O_EVTONLY | libc::O_CLOEXEC) };
        if raw < 0 {
            return None;
        }
        // SAFETY: `open` returned a new descriptor that nothing else owns.
        let dir = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: kqueue takes no arguments. A child process does not
        // inherit the queue.
        let raw = unsafe { libc::kqueue() };
        if raw < 0 {
            return None;
        }
        // SAFETY: `kqueue` returned a new descriptor that nothing else owns.
        let queue = unsafe { OwnedFd::from_raw_fd(raw) };
        let event = |ident: usize, filter: i16, fflags: u32| libc::kevent {
            ident,
            filter,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        let mut changes = vec![event(
            dir.as_raw_fd() as usize,
            libc::EVFILT_VNODE,
            libc::NOTE_WRITE | libc::NOTE_DELETE | libc::NOTE_RENAME | libc::NOTE_REVOKE,
        )];
        // The filter sees a signal even when a handler takes it.
        changes.extend(
            signals
                .iter()
                .map(|signal| event(*signal as usize, libc::EVFILT_SIGNAL, 0)),
        );
        // SAFETY: `changes` holds `changes.len()` events, and no events are
        // read back.
        let added = unsafe {
            libc::kevent(
                queue.as_raw_fd(),
                changes.as_ptr(),
                changes.len() as i32,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        (added == 0).then_some(Self { queue, _dir: dir })
    }

    /// Waits for an event. None means the wait failed, and Some(None) that
    /// it timed out or the folder changed.
    fn wait(&self, limit: Duration) -> Option<Option<i32>> {
        use std::os::fd::AsRawFd;
        let timeout = libc::timespec {
            tv_sec: limit.as_secs() as libc::time_t,
            tv_nsec: limit.subsec_nanos() as libc::c_long,
        };
        // SAFETY: the struct is plain data, for which all zeros is valid.
        let mut events: [libc::kevent; 8] = unsafe { std::mem::zeroed() };
        // SAFETY: `events` has room for the 8 events it may write, and no
        // changes are passed.
        let count = unsafe {
            libc::kevent(
                self.queue.as_raw_fd(),
                std::ptr::null(),
                0,
                events.as_mut_ptr(),
                events.len() as i32,
                &timeout,
            )
        };
        if count < 0 {
            // A signal handler can interrupt the wait. It is no failure, and
            // the signal is caught elsewhere.
            return match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::EINTR) => Some(None),
                _ => None,
            };
        }
        let signal = events[..count as usize]
            .iter()
            .find(|event| event.filter == libc::EVFILT_SIGNAL)
            .map(|event| event.ident as i32);
        Some(signal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        time::{Duration, Instant},
    };

    #[test]
    fn a_change_in_the_folder_wakes_it() {
        let dir = tempfile::tempdir().unwrap();
        let waker = Waker::new(dir.path(), &[]);
        let path = dir.path().join("a.json");
        let writer = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            fs::write(path, "{}").unwrap();
        });
        let start = Instant::now();
        assert_eq!(waker.wait(Duration::from_secs(10), || false), None);
        let woke = start.elapsed();
        writer.join().unwrap();
        assert!(woke < Duration::from_secs(5), "{woke:?}");
        // A removal wakes it too.
        let path = dir.path().join("a.json");
        let remover = thread::spawn(move || {
            thread::sleep(Duration::from_millis(200));
            fs::remove_file(path).unwrap();
        });
        let start = Instant::now();
        waker.wait(Duration::from_secs(10), || false);
        remover.join().unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn with_no_change_it_waits_out_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        let waker = Waker::new(dir.path(), &[]);
        let start = Instant::now();
        assert_eq!(waker.wait(Duration::from_millis(300), || false), None);
        assert!(start.elapsed() >= Duration::from_millis(250));
        // Without a watch it sleeps, and stops early when told.
        let gone = Waker::new(&dir.path().join("missing"), &[]);
        let start = Instant::now();
        gone.wait(Duration::from_secs(10), || true);
        assert!(start.elapsed() < Duration::from_secs(1));
        let start = Instant::now();
        gone.wait(Duration::from_millis(300), || false);
        assert!(start.elapsed() >= Duration::from_millis(250));
    }

    #[test]
    fn the_delay_is_at_most_50_ms() {
        let delays: Vec<_> = (0..200)
            .map(|_| {
                thread::sleep(Duration::from_micros(37));
                jitter()
            })
            .collect();
        assert!(delays.iter().all(|d| *d <= Duration::from_millis(50)));
        assert!(delays.iter().any(|d| *d != delays[0]), "{delays:?}");
    }
}
