//! `sublet run`: waits on the waitlist until the Mac has room, runs the
//! command, and ends the run when the command exits.
//!
//! Sublet never writes to stdout, which belongs to the command, and never
//! changes the command's arguments. It only adds variables that tell the
//! command's tools how many jobs to start.

use crate::{
    admit::{self, Decision, Host},
    agent,
    host::{self, Budget, GB},
    procs::{Proc, Sample},
    run::{self, Failed, Watch},
    runs::{self, Ask, Run, Runs, Source, State},
    scan,
    store::Store,
    text,
    wake::{self, Waker},
};
use anyhow::{Context, Result, ensure};
use std::{
    env,
    ffi::{OsStr, OsString},
    io,
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

/// The longest a run waits by default, under the 10-minute limit of the
/// longest common agent tool call.
const DEFAULT_WAIT: u64 = 9 * 60;
const MAX_WAIT: u64 = 24 * 60 * 60;
/// Free memory changes without any file changing, so a waiting run looks
/// again at least this often.
const LOOK: Duration = Duration::from_secs(2);
/// How often a waiting run says where it is.
const REPORT: Duration = Duration::from_secs(30);
/// How often a run measures its command's processes.
const SAMPLE: Duration = Duration::from_secs(10);
/// Each new record wakes every waiting run, so a change that only moves the
/// numbers is saved at most this often.
const SAVE_SAMPLE: Duration = Duration::from_secs(60);
/// How long a run that is done waits for `runs.lock` to end itself or keep
/// its place. When the lock stays busy, it leaves that to the next pass,
/// which takes back its run, or keeps its place, once this process exits.
const END_LIMIT: Duration = Duration::from_secs(5);

/// Exit codes that sublet chooses. They follow `env` and `timeout`, so an
/// agent can tell them from its command's. A signal that withdraws a waiting
/// run gives 128 plus the signal, as it would for the command.
const NOTHING_RAN: u8 = 75;
pub const FAILED: u8 = 125;
const CANNOT_RUN: u8 = 126;
const NOT_FOUND: u8 = 127;

/// The variables that tell tools how many jobs to start. A variable the
/// caller already set is kept, because that is the caller's choice.
const JOB_VARIABLES: [&str; 5] = [
    "CARGO_BUILD_JOBS",
    "NEXTEST_TEST_THREADS",
    // `cargo test` runs one test per core unless this says otherwise.
    "RUST_TEST_THREADS",
    "CMAKE_BUILD_PARALLEL_LEVEL",
    "MAKEFLAGS",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Size {
    /// 1 core and 1gb
    Small,
    /// 4 cores and 4gb
    Medium,
    /// 8 cores and 12gb
    Large,
}

impl Size {
    fn cores_and_memory(self) -> (u32, u64) {
        match self {
            Size::Small => (admit::SMALL_CPU, admit::SMALL_MEMORY),
            Size::Medium => (4, 4 * GB),
            Size::Large => (8, 12 * GB),
        }
    }
}

#[derive(clap::Args)]
pub struct Args {
    /// What the run is for. Use the same name as the folder lease [default:
    /// the lease's name inside a leased folder, or the program's name]
    #[arg(long)]
    name: Option<String>,
    /// The cores it needs [default: from --size, the program, or the host
    /// default]
    #[arg(long, value_parser = host::parse_cpu)]
    cpu: Option<u32>,
    /// The memory it needs, such as 8gb. A GB counts as 1024 MB, as macOS
    /// does [default: from --size, the program, or the host default]
    #[arg(long, value_parser = host::parse_memory)]
    memory: Option<u64>,
    /// A size for a run you know: small, medium or large
    #[arg(long, value_enum)]
    size: Option<Size>,
    /// The longest it waits for room, such as 30s, 9m or 2h, up to 24h
    /// [default: 9m]
    #[arg(long, value_parser = parse_wait, conflicts_with = "no_wait")]
    wait: Option<u64>,
    /// Start now, or not at all
    #[arg(long)]
    no_wait: bool,
    /// The command and its arguments, after `--`
    #[arg(last = true, required = true)]
    command: Vec<OsString>,
}

/// Parses a wait, a whole number with `s`, `m` or `h`, up to `24h`. It does
/// not use the lifespan format, which starts at 15 minutes.
pub fn parse_wait(text: &str) -> Result<u64, String> {
    let error = || format!("invalid wait {text:?}: use a whole number with s, m or h, up to 24h");
    let split = text.find(|c: char| !c.is_ascii_digit()).ok_or_else(error)?;
    let (number, unit) = text.split_at(split);
    let unit = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        _ => return Err(error()),
    };
    number
        .parse::<u64>()
        .ok()
        .and_then(|number| number.checked_mul(unit))
        .filter(|seconds| *seconds <= MAX_WAIT)
        .ok_or_else(error)
}

/// Formats a wait, such as `9m` or `90s`.
fn format_wait(seconds: u64) -> String {
    match seconds {
        s if s >= 3600 && s % 3600 == 0 => format!("{}h", s / 3600),
        s if s >= 60 && s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

/// Runs `sublet run` and returns its exit code.
pub fn main(args: Args) -> u8 {
    let result = Store::open().and_then(|store| {
        let cwd = env::current_dir().context("read the current folder")?;
        let root = store.root().to_path_buf();
        Ok(run_with(&store, &cwd, args, || Host::read(&root)))
    });
    result.unwrap_or_else(failed)
}

/// Says why sublet failed, as its last line on stderr.
fn failed(error: anyhow::Error) -> u8 {
    say(&format!("{error:#}"));
    FAILED
}

/// Writes one line to stderr. Stdout belongs to the command.
fn say(line: &str) {
    warn!("sublet: {}", text::clean(line, text::unicode()));
}

/// Runs the command in `args` from `cwd`, with host numbers from `read`.
pub fn run_with(store: &Store, cwd: &Path, args: Args, read: impl Fn() -> Result<Host>) -> u8 {
    let Some(program) = args.command.first().cloned() else {
        return failed(anyhow::anyhow!("no command was given"));
    };
    // A command that cannot start takes no place on the waitlist.
    if let Err((code, why)) = check_program(&program) {
        say(&why);
        return code;
    }
    let runs = match Runs::open(store.root()) {
        Ok(runs) => runs,
        Err(e) => return failed(e),
    };
    // A command that runs `sublet run` again would otherwise wait for cores
    // that its own parent holds.
    if let Some(outer) = outer_run(&runs) {
        return match Watch::new() {
            Ok(watch) => nested(&outer, &args.command, &watch),
            Err(e) => failed(e),
        };
    }
    match Waiting::join(store, &runs, cwd, &args, &read) {
        Ok(Ok(waiting)) => waiting.run(&runs, &args, &read),
        Ok(Err(code)) => code,
        Err(e) => failed(e),
    }
}

/// Whether the program can start: 127 when it is not found, 126 when it is
/// found but cannot run.
fn check_program(program: &OsStr) -> Result<(), (u8, String)> {
    let shown = text::clean(&program.to_string_lossy(), text::unicode());
    let not_found = || (NOT_FOUND, format!("{shown}: the program was not found."));
    let cannot_run = || (CANNOT_RUN, format!("{shown}: the program cannot run."));
    if program.is_empty() {
        return Err(not_found());
    }
    let candidates: Vec<PathBuf> = if program.as_encoded_bytes().contains(&b'/') {
        vec![PathBuf::from(program)]
    } else {
        // As the system looks it up when PATH is not set.
        let path = env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into());
        env::split_paths(&path)
            .map(|dir| dir.join(program))
            .collect()
    };
    if candidates.iter().any(|path| run::is_program(path)) {
        return Ok(());
    }
    match candidates.iter().any(|path| path.exists()) {
        true => Err(cannot_run()),
        false => Err(not_found()),
    }
}

/// The run that `SUBLET_RUN` names, when this process runs under it: its
/// lock is held, or it is orphaned and its command is a parent of this
/// process.
fn outer_run(runs: &Runs) -> Option<Run> {
    let ticket = env::var("SUBLET_RUN").ok().filter(|t| !t.is_empty())?;
    let lock = runs.lock().ok()?;
    let (all, _) = runs.list().ok()?;
    let outer = all
        .into_iter()
        .find(|run| run.ticket == ticket && run.state == State::Running)?;
    let held = runs.is_held(&lock, &outer.ticket);
    let parent = outer.command.is_some_and(|command| command.is_ancestor());
    (held || parent).then_some(outer)
}

/// Runs a command inside an outer run's grant. It never waits and adds no
/// record.
fn nested(outer: &Run, command: &[OsString], watch: &Watch) -> u8 {
    let mut command = command_for(command, outer);
    finish(run::exec(&mut command, watch, |_| {}))
}

/// The command, with the grant in its environment.
fn command_for(command: &[OsString], run: &Run) -> Command {
    // What an earlier run set, if this process came from one.
    let earlier = env::var("SUBLET_CPU").ok();
    let cores = run.granted.unwrap_or(run.cpu).to_string();
    let mut built = Command::new(&command[0]);
    built
        .args(&command[1..])
        .env("SUBLET_RUN", &run.ticket)
        .env("SUBLET_CPU", &cores)
        .env("SUBLET_MEMORY", format!("{}", run.memory.div_ceil(1 << 20)));
    for name in JOB_VARIABLES {
        let value = |cores: &str| match name {
            "MAKEFLAGS" => format!("-j{cores}"),
            _ => cores.to_string(),
        };
        let free = env::var_os(name).is_none_or(|set| {
            earlier
                .as_ref()
                .is_some_and(|earlier| set == *value(earlier))
        });
        if free {
            built.env(name, value(&cores));
        }
    }
    built
}

/// The exit code for what `exec` returned, saying why when sublet chose it.
fn finish(result: Result<std::process::ExitStatus, Failed>) -> u8 {
    match result {
        Ok(status) => run::code(status),
        Err(Failed::Withdrawn(signal)) => {
            say(&format!("stopped by {}. Nothing ran.", signal_name(signal)));
            128 + signal as u8
        }
        Err(Failed::Start(e)) => {
            let code = match e.kind() {
                io::ErrorKind::NotFound => NOT_FOUND,
                _ => CANNOT_RUN,
            };
            say(&format!("the command could not start: {e}"));
            code
        }
        Err(Failed::Wait(e)) => {
            failed(anyhow::Error::from(e).context("read how the command ended"))
        }
    }
}

fn signal_name(signal: i32) -> String {
    signal_hook::low_level::signal_name(signal)
        .map_or_else(|| format!("signal {signal}"), String::from)
}

/// The cores and memory a run asks for, and where they came from. Flags win
/// over `--size`, which wins over the program's built-in size, which wins
/// over the host default.
fn size(args: &Args, program: &str, budget: &Budget) -> (u32, u64, Source) {
    let (base, source) = base_size(args, program, budget);
    let source = match args.cpu.is_some() || args.memory.is_some() {
        true => Source::Flags,
        false => source,
    };
    (
        args.cpu.unwrap_or(base.0),
        args.memory.unwrap_or(base.1),
        source,
    )
}

/// The size that a value not given by flag comes from.
fn base_size(args: &Args, program: &str, budget: &Budget) -> ((u32, u64), Source) {
    match (args.size, built_in(program, budget)) {
        (Some(size), _) => (size.cores_and_memory(), Source::Size),
        (None, Some(size)) => (size, Source::BuiltIn),
        (None, None) => ((budget.default_cpu, budget.default_memory), Source::Default),
    }
}

/// Sizes for programs whose needs are well known.
fn built_in(program: &str, budget: &Budget) -> Option<(u32, u64)> {
    let half = budget.cpu.unwrap_or(budget.max_cpu).div_ceil(2).max(1);
    Some(match program {
        "cargo" | "rustc" | "swift" => (half, 8 * GB),
        "xcodebuild" => (8, 12 * GB),
        "go" | "npm" | "pnpm" | "yarn" | "bun" | "node" | "jest" | "vitest" => (4, 4 * GB),
        "pytest" => (2, 2 * GB),
        _ => return None,
    })
}

/// The program's file name, such as `cargo` for `/usr/bin/cargo`.
fn program_name(program: &OsStr) -> String {
    let name = Path::new(program)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty() && name.len() <= 255 && !name.contains('\0'));
    name.unwrap_or_else(|| "command".into())
}

/// The run's name: `--name`, the lease's name inside a leased folder, or the
/// program's name.
fn run_name(given: Option<&str>, lease: Option<&str>, program: &str) -> Result<String> {
    let name = match (given, lease) {
        (Some(name), _) | (None, Some(name)) => name.to_string(),
        (None, None) => program.chars().take(64).collect(),
    };
    ensure!(
        (1..=64).contains(&name.chars().count()) && !name.chars().any(char::is_control),
        "a name must have 1 to 64 characters and no control characters"
    );
    Ok(name)
}

/// Lines that say what was cut to the maximums, and why the run asked for
/// that much, since a built-in size or the host default is not something the
/// agent asked for.
fn cut_notes(args: &Args, program: &str, budget: &Budget) -> Vec<String> {
    let (cpu, memory, _) = size(args, program, budget);
    let (max_cpu, max_memory) = admit::cut(cpu, memory, budget);
    let (_, base) = base_size(args, program, budget);
    let from = |flag: bool, size: String| match (flag, base.clone()) {
        (true, _) => format!("asked for {size}"),
        (false, Source::Size) => format!("its --size is {size}"),
        (false, Source::BuiltIn) => format!("the built-in size for {program} is {size}"),
        (false, _) => format!("the host default is {size}"),
    };
    let mut notes = Vec::new();
    if max_cpu < cpu {
        let size = from(args.cpu.is_some(), format!("{cpu} cores"));
        notes.push(format!("{size}, and it gets at most {max_cpu}."));
    }
    if max_memory < memory {
        let size = from(args.memory.is_some(), host::memory(memory));
        let max = host::memory(max_memory);
        notes.push(format!("{size}, and it gets at most {max}."));
    }
    notes
}

/// A run on the waitlist.
struct Waiting {
    run: Run,
    holder: runs::Holder,
    watch: Watch,
    /// Its place at the last pass, for when `runs.lock` stays busy.
    place: Option<usize>,
}

/// What keeping a place did.
enum Keep {
    /// Kept at this place, if it is known.
    At(Option<usize>),
    /// `sublet release --run` took it off the waitlist.
    TakenOff,
}

impl Waiting {
    /// Joins the waitlist, taking back a kept place of the same command. A
    /// signal that comes while it waits for `runs.lock` gives the exit code
    /// to return instead.
    fn join(
        store: &Store,
        runs: &Runs,
        cwd: &Path,
        args: &Args,
        read: &impl Fn() -> Result<Host>,
    ) -> Result<Result<Self, u8>> {
        let program = program_name(&args.command[0]);
        let budget = read()?.budget;
        let (cpu, memory, source) = size(args, &program, &budget);
        for note in cut_notes(args, &program, &budget) {
            say(&note);
        }
        // Its memory is kept cut, which is what it waits for and reserves.
        // Its cores are kept as asked, next to the cores it gets.
        let memory = admit::cut(cpu, memory, &budget).1;
        let (project, lease) = store.project_of(cwd)?;
        let name = run_name(args.name.as_deref(), lease.as_deref(), &program)?;
        let ask = Ask {
            project,
            name,
            program,
            args: runs::hash_args(&args.command),
            agent: agent::detect(),
            cpu,
            memory,
            source,
        };
        // Signals are caught before the run joins, so none ends it unseen.
        let watch = Watch::new()?;
        let withdrawn = || watch.withdrawn().is_some();
        let Some(lock) = runs.lock_unless(runs::LOCK_LIMIT, withdrawn)? else {
            return match watch.withdrawn() {
                Some(signal) => Ok(Err(withdrawn_from(signal, None, false))),
                None => Err(runs::busy()),
            };
        };
        let now = scan::now();
        let taken = runs.tidy(&lock, now, false)?;
        runs.log_taken(&taken, now);
        let mut run = Run::new(ask, 0, now)?;
        let kept = runs.take_place(&lock, &run.id, &run.args)?;
        match kept {
            Some((seq, joined)) => {
                run.seq = seq;
                run.joined = joined;
            }
            None => run.seq = runs::next_seq(&runs.list()?.0),
        }
        let holder = runs.join(&lock, &mut run)?;
        Ok(Ok(Self {
            run,
            holder,
            watch,
            place: None,
        }))
    }

    /// Waits for room, runs the command, and ends the run.
    fn run(mut self, runs: &Runs, args: &Args, read: &impl Fn() -> Result<Host>) -> u8 {
        let wait = match args.no_wait {
            true => 0,
            false => args.wait.unwrap_or(DEFAULT_WAIT),
        };
        let waited = self.wait_for_room(runs, wait, args.no_wait, read);
        let Self {
            mut run,
            holder,
            watch,
            ..
        } = self;
        let gone = match waited {
            Ok(Waited::Room) => None,
            Ok(Waited::Kept(code)) => return code,
            Ok(Waited::Gone(why)) => Some(Ok(why)),
            Err(e) => Some(Err(e)),
        };
        if let Some(why) = gone {
            // A run that cannot wait on ends, rather than hold a place. Why
            // it ends is said last, with the exit code it explains.
            end(runs, holder);
            return match why {
                Ok(Gone::TakenOff) => taken_off(),
                Ok(Gone::NoRoom) => {
                    say("there is no room now, and --no-wait does not wait. Nothing ran.");
                    NOTHING_RAN
                }
                Err(e) => failed(e),
            };
        }
        let mut command = command_for(&args.command, &run);
        // The samples stop before the run ends, so that none writes a record
        // back that `end` removed.
        let result = thread::scope(|scope| {
            let (stop, stopped) = mpsc::channel();
            let result = run::exec(&mut command, &watch, |pid| {
                run.command = Proc::of(pid as i32);
                // The command runs on whatever happens to the record.
                if let Err(e) = save_started(&holder, &run).or_else(|_| save_started(&holder, &run))
                {
                    say(&format!(
                        "could not record the command's pid, so if sublet stops before the \
                         command ends, its run stops counting: {e:#}"
                    ));
                }
                let (holder, run) = (&holder, run.clone());
                // Without a thread, the run only goes unmeasured.
                let _ = thread::Builder::new().spawn_scoped(scope, move || {
                    keep_sampling(holder, run, &stopped, SAMPLE, SAVE_SAMPLE);
                });
            });
            drop::<mpsc::Sender<()>>(stop);
            result
        });
        if let Err(Failed::Withdrawn(signal)) = result {
            let kept = runs
                .try_lock(END_LIMIT)
                .and_then(|lock| lock.ok_or_else(runs::busy))
                .and_then(|lock| holder.keep(&lock, &mut run, scan::now()));
            return match kept {
                Ok(true) => withdrawn(signal, None),
                Ok(false) => {
                    // `sublet release --run` took it off as it was withdrawn.
                    end(runs, holder);
                    taken_off()
                }
                Err(e) => {
                    say(&format!("could not keep its place: {e:#}"));
                    withdrawn(signal, None)
                }
            };
        }
        // The run ends before the code is explained, so that line is last.
        end(runs, holder);
        finish(result)
    }

    /// Passes until the run may start, or it stops waiting.
    fn wait_for_room(
        &mut self,
        runs: &Runs,
        wait: u64,
        no_wait: bool,
        read: &impl Fn() -> Result<Host>,
    ) -> Result<Waited> {
        let waker = Waker::new(runs.dir(), self.watch.caught());
        // `Instant` stops while the Mac sleeps, so a wait counts only the
        // time the Mac was awake.
        let deadline = Instant::now() + Duration::from_secs(wait);
        // A run whose time is up still waits a little for `runs.lock`, so
        // that another run's pass does not cost it the last look, or a
        // `--no-wait` run its only one.
        let last = deadline + END_LIMIT;
        let mut said: Option<Instant> = None;
        loop {
            if let Some(signal) = self.watch.withdrawn() {
                return Ok(match self.keep(runs)? {
                    Keep::At(place) => Waited::Kept(withdrawn(signal, place)),
                    Keep::TakenOff => Waited::Gone(Gone::TakenOff),
                });
            }
            // A process stopped while it holds `runs.lock` makes no pass, so
            // the run stops waiting for the lock when a signal comes or just
            // after its time is up, rather than wait on it unstoppably.
            let stop = || self.watch.withdrawn().is_some() || Instant::now() >= last;
            let Some(lock) = runs.lock_unless(runs::LOCK_LIMIT, stop)? else {
                if Instant::now() >= deadline && self.watch.withdrawn().is_none() {
                    return self.give_up(runs, wait, no_wait);
                }
                continue;
            };
            let Some(passed) = admit::pass(runs, lock, &self.holder, &mut self.run, read)? else {
                return Ok(Waited::Gone(Gone::TakenOff));
            };
            self.place = Some(passed.place);
            let message = passed.message(&self.run);
            if let Decision::Start { .. } = passed.decision {
                if let Some(message) = message {
                    say(&message);
                }
                return Ok(Waited::Room);
            }
            if let Some(message) = &message
                && !no_wait
                && said.is_none_or(|said| said.elapsed() >= REPORT)
            {
                say(message);
                said = Some(Instant::now());
            }
            // The pass just made was the last look before giving up, so a run
            // whose time ran out while it slept starts if there is room.
            if Instant::now() >= deadline {
                return self.give_up(runs, wait, no_wait);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let woke = waker.wait(left.min(look()), || self.watch.withdrawn().is_some());
            if let Some(signal) = woke {
                self.watch.withdraw(signal);
                continue;
            }
            thread::sleep(wake::jitter());
        }
    }

    /// Stops waiting once its time is up. A run with `--no-wait` keeps no
    /// place.
    fn give_up(&mut self, runs: &Runs, wait: u64, no_wait: bool) -> Result<Waited> {
        if no_wait {
            return Ok(Waited::Gone(Gone::NoRoom));
        }
        let place = match self.keep(runs)? {
            Keep::At(Some(place)) => format!("#{place} "),
            Keep::At(None) => String::new(),
            Keep::TakenOff => return Ok(Waited::Gone(Gone::TakenOff)),
        };
        say(&format!(
            "waited {} and is still {place}on the waitlist. Nothing ran. Run the same command \
             again within 2 minutes to keep your place.",
            format_wait(wait)
        ));
        Ok(Waited::Kept(NOTHING_RAN))
    }

    /// Keeps the run's place. When `runs.lock` stays busy, it writes
    /// nothing: once this process exits, the next pass keeps the place from
    /// when it last looked, at the place it had then.
    fn keep(&mut self, runs: &Runs) -> Result<Keep> {
        let Some(lock) = runs.try_lock(END_LIMIT)? else {
            return Ok(Keep::At(self.place));
        };
        let (all, _) = runs.list()?;
        let place = admit::place(&self.run, &all);
        match self.holder.keep(&lock, &mut self.run, scan::now())? {
            true => Ok(Keep::At(Some(place))),
            false => Ok(Keep::TakenOff),
        }
    }
}

/// Ends a run, removing its record and lock. When `runs.lock` stays busy,
/// the next pass takes the run back once this process exits.
fn end(runs: &Runs, holder: runs::Holder) {
    let ended = runs
        .try_lock(END_LIMIT)
        .and_then(|lock| lock.ok_or_else(runs::busy))
        .and_then(|lock| holder.end(&lock));
    if let Err(e) = ended {
        say(&format!(
            "could not end the run, so cleanup takes it back later: {e:#}"
        ));
    }
}

/// The line for a run that `sublet release --run` took off the waitlist, and
/// its exit code.
fn taken_off() -> u8 {
    say("this run was taken off the waitlist. Nothing ran.");
    NOTHING_RAN
}

/// How long a waiting run sleeps when nothing wakes it. Tests can make it
/// longer, to show that a change in `runs/` wakes it.
fn look() -> Duration {
    #[cfg(test)]
    if let Some(ms) = env::var("SUBLET_TEST_LOOK_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
    {
        return Duration::from_millis(ms);
    }
    LOOK
}

/// Records the command's pid. Tests can make it fail, to show that the
/// command runs on.
fn save_started(holder: &runs::Holder, run: &Run) -> Result<()> {
    #[cfg(test)]
    if env::var_os("SUBLET_TEST_SAVE_FAILS").is_some() {
        anyhow::bail!("a test made it fail");
    }
    holder.save(run)
}

/// Measures a run's processes until `stopped` closes, and saves what other
/// runs need to know: which processes it has, the memory they use, and
/// whether they do anything.
fn keep_sampling(
    holder: &runs::Holder,
    mut run: Run,
    stopped: &mpsc::Receiver<()>,
    every: Duration,
    save_every: Duration,
) {
    let Some(command) = run.command else {
        return;
    };
    // A server that the command leaves behind moves to a group of its own. It
    // must not keep the run of a killed `sublet`, nor be ended with it.
    let mut group = command.group();
    let mut roots = vec![command];
    let mut last = Sample::of(&roots);
    let mut on_disk = run.clone();
    let mut saved: Option<Instant> = None;
    while let Err(mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(every) {
        // `timeout` moves to a group of its own after it started.
        group = command.group().or(group);
        let now = Sample::of(&roots);
        run.idle_since = match now.is_idle_since(&last) {
            true => run.idle_since.or(Some(scan::now())),
            false => None,
        };
        run.live = Some(now.memory);
        let ours = |proc: &&Proc| **proc != command && group.is_some() && proc.group() == group;
        run.sampled = now.procs.iter().filter(ours).copied().collect();
        // A process whose parent ended is no longer under the command, so
        // those seen before stay.
        roots = vec![command];
        roots.extend(&run.sampled);
        // Compared with what others can read, so that a change which came too
        // soon after a save, or whose save failed, is written later.
        let woke = on_disk.idle_since.is_some() && run.idle_since.is_none();
        let due = saved.is_none_or(|saved| saved.elapsed() >= save_every);
        if on_disk != run && (woke || due) && holder.save(&run).is_ok() {
            on_disk.clone_from(&run);
            saved = Some(Instant::now());
        }
        last = now;
    }
}

/// How waiting ended.
enum Waited {
    /// The run may start.
    Room,
    /// It stopped waiting and kept its place, with this exit code.
    Kept(u8),
    /// It stopped waiting and keeps no place. Why is said once the run has
    /// ended.
    Gone(Gone),
}

/// Why a run stopped waiting without a place.
enum Gone {
    /// `sublet release --run` took it off the waitlist.
    TakenOff,
    /// `--no-wait` found no room.
    NoRoom,
}

/// The line for a run that a signal withdrew, and its exit code.
fn withdrawn(signal: i32, place: Option<usize>) -> u8 {
    withdrawn_from(signal, place, true)
}

/// The same, saying how to keep the place only when one was kept.
fn withdrawn_from(signal: i32, place: Option<usize>, kept: bool) -> u8 {
    let at = place.map_or_else(String::new, |place| format!(" at #{place} on the waitlist"));
    let keep = match kept {
        true => " Run the same command again within 2 minutes to keep your place.",
        false => "",
    };
    say(&format!(
        "stopped waiting{at}, because of {}. Nothing ran.{keep}",
        signal_name(signal)
    ));
    128 + signal as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        host::{Machine, Pressure, Settings},
        runs::Holder,
    };
    use clap::Parser;
    use std::{
        fs,
        io::{BufRead, BufReader, Read as _, Write as _},
        os::unix::process::CommandExt,
        process::{Child, Stdio},
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };

    /// Variables that a test's own caller may have set, such as a
    /// `sublet run` around `cargo test`.
    const OUTSIDE: [&str; 8] = [
        "SUBLET_RUN",
        "SUBLET_CPU",
        "SUBLET_MEMORY",
        "CARGO_BUILD_JOBS",
        "NEXTEST_TEST_THREADS",
        "RUST_TEST_THREADS",
        "CMAKE_BUILD_PARALLEL_LEVEL",
        "MAKEFLAGS",
    ];

    /// A 16-core, 64 GB Mac with a budget of `cpu` cores and plenty free.
    fn fixed(cpu: u32) -> Host {
        let settings = Settings {
            cpu: Some(Some(cpu)),
            ..Default::default()
        };
        let machine = Machine {
            cores: 16,
            memory: 64 * GB,
        };
        Host {
            budget: settings.budget(machine),
            avail: 40 * GB,
            pressure: Pressure::Normal,
            spare: 16,
        }
    }

    /// A store and a project, each in a temporary folder.
    struct Place {
        _dir: tempfile::TempDir,
        store: Store,
        project: PathBuf,
    }

    impl Place {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let base = dir.path().canonicalize().unwrap();
            let project = base.join("one");
            fs::create_dir_all(&project).unwrap();
            fs::write(project.join(".git"), "gitdir: x").unwrap();
            let store = Store::at(&base.join("home")).unwrap();
            Self {
                _dir: dir,
                store,
                project,
            }
        }

        fn runs(&self) -> Runs {
            Runs::open(self.store.root()).unwrap()
        }

        fn runs_dir(&self) -> PathBuf {
            self.store.root().join(runs::DIR)
        }

        /// `sublet run ARGS` in another process, on a budget of 8 cores.
        fn command(&self, args: &[&str]) -> Command {
            let mut command = Command::new(env::current_exe().unwrap());
            command
                .args(["--exact", "--ignored", "runner::tests::child_run"])
                .current_dir(&self.project)
                .env("SUBLET_TEST_ROOT", self.store.root())
                .env("SUBLET_TEST_ARGS", args.join("\u{1f}"))
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            for name in OUTSIDE {
                command.env_remove(name);
            }
            command
        }

        fn start(&self, args: &[&str]) -> Child {
            self.command(args).spawn().unwrap()
        }

        /// Runs it to the end, returning its code, stdout and stderr.
        fn run(&self, args: &[&str]) -> (i32, String, String) {
            ended(self.start(args))
        }

        /// Holds `cpu` cores as a running run of another project, until the
        /// holder is dropped or ended.
        fn hold(&self, cpu: u32) -> Holder {
            self.hold_run(cpu).1
        }

        /// Like `hold`, with the run's record.
        fn hold_run(&self, cpu: u32) -> (Run, Holder) {
            let runs = self.runs();
            let lock = runs.lock().unwrap();
            let ask = Ask {
                project: "/p/other".into(),
                name: "cargo".into(),
                program: "cargo".into(),
                args: runs::hash_args(&["cargo"]),
                agent: None,
                cpu,
                memory: GB,
                source: Source::Flags,
            };
            let seq = runs::next_seq(&runs.list().unwrap().0);
            let mut run = Run::new(ask, seq, scan::now()).unwrap();
            let holder = runs.join(&lock, &mut run).unwrap();
            run.state = State::Running;
            run.granted = Some(cpu);
            run.started = Some(scan::now());
            holder.save(&run).unwrap();
            (run, holder)
        }

        /// The runs of the test project.
        fn mine(&self) -> Vec<Run> {
            let (all, _) = self.runs().list().unwrap();
            all.into_iter()
                .filter(|run| run.project == self.project)
                .collect()
        }

        /// Waits until the project has a run in this state.
        fn wait_for(&self, state: State) -> Run {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                if let Some(run) = self.mine().into_iter().find(|r| r.state == state) {
                    return run;
                }
                assert!(Instant::now() < deadline, "no run became {state:?}");
                thread::sleep(Duration::from_millis(10));
            }
        }

        /// Waits until the project's run has recorded its command.
        fn wait_for_command(&self) -> Run {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                if let Some(run) = self.mine().into_iter().find(|r| r.command.is_some()) {
                    return run;
                }
                assert!(Instant::now() < deadline, "no command was recorded");
                thread::sleep(Duration::from_millis(10));
            }
        }

        fn tidy(&self, now: u64) -> Vec<runs::Taken> {
            let runs = self.runs();
            let lock = runs.lock().unwrap();
            runs.tidy(&lock, now, false).unwrap()
        }
    }

    fn ended(child: Child) -> (i32, String, String) {
        let output = child.wait_with_output().unwrap();
        let code = output.status.code().unwrap_or(-1);
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        (code, text(&output.stdout), text(&output.stderr))
    }

    /// Like `ended`, but fails instead of waiting for longer than 20 seconds.
    fn ended_within(mut child: Child) -> (i32, String, String) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while child.try_wait().unwrap().is_none() {
            if Instant::now() >= deadline {
                child.kill().unwrap();
                panic!("sublet run did not end: {:?}", ended(child));
            }
            thread::sleep(Duration::from_millis(20));
        }
        ended(child)
    }

    /// The last line sublet wrote to stderr.
    fn last_line(stderr: &str) -> &str {
        stderr
            .lines()
            .rfind(|line| line.starts_with("sublet: "))
            .unwrap_or_default()
    }

    fn signal(child: &Child, signal: rustix::process::Signal) {
        let pid = rustix::process::Pid::from_child(child);
        rustix::process::kill_process(pid, signal).unwrap();
    }

    /// Reads stdout until a line, so the command is known to be running.
    fn read_until(stdout: &mut impl BufRead, wanted: &str) {
        let mut line = String::new();
        loop {
            line.clear();
            let read = stdout.read_line(&mut line).unwrap();
            assert!(read > 0, "the output ended before {wanted:?}");
            if line.trim_end() == wanted {
                return;
            }
        }
    }

    fn waits_for(pid_file: &Path) -> i32 {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            if let Some(pid) = fs::read_to_string(pid_file)
                .ok()
                .and_then(|text| text.trim().parse().ok())
            {
                return pid;
            }
            assert!(
                Instant::now() < deadline,
                "{} never came",
                pid_file.display()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// `sublet run` in its own process, as set up by `Place::command`. It
    /// exits with the code `sublet run` would.
    #[test]
    #[ignore = "run by the tests that start `sublet run` in another process"]
    fn child_run() {
        // Run alone, this would use the real store.
        let Some(root) = env::var_os("SUBLET_TEST_ROOT") else {
            return;
        };
        let args = env::var("SUBLET_TEST_ARGS").unwrap();
        let args = ["sublet", "run"]
            .into_iter()
            .chain(args.split('\u{1f}').filter(|a| !a.is_empty()));
        let crate::Commands::Run(args) = crate::Cli::try_parse_from(args).unwrap().command else {
            panic!("not a run");
        };
        let store = Store::at(Path::new(&root)).unwrap();
        // The core budget can come from a file, so a test can make room
        // without changing anything in `runs/`.
        let read = || match env::var_os("SUBLET_TEST_HOST_FAILS") {
            Some(_) => anyhow::bail!("the Mac could not be read"),
            None => match env::var_os("SUBLET_TEST_HOST_FILE") {
                Some(file) => Ok(fixed(fs::read_to_string(file)?.trim().parse()?)),
                None => Ok(fixed(8)),
            },
        };
        let code = run_with(&store, &env::current_dir().unwrap(), args, read);
        std::process::exit(code.into());
    }

    #[test]
    fn waits_are_whole_seconds_minutes_or_hours() {
        assert_eq!(parse_wait("30s"), Ok(30));
        assert_eq!(parse_wait("9m"), Ok(540));
        assert_eq!(parse_wait("24h"), Ok(MAX_WAIT));
        assert_eq!(parse_wait("0s"), Ok(0));
        for bad in [
            "25h",
            "1d",
            "9",
            "m",
            "1.5m",
            "-1s",
            "9M",
            "",
            "18446744073709551615h",
        ] {
            assert!(parse_wait(bad).is_err(), "{bad}");
        }
        assert_eq!(format_wait(DEFAULT_WAIT), "9m");
        assert_eq!(format_wait(90), "90s");
        assert_eq!(format_wait(7200), "2h");
    }

    #[test]
    fn sizes_come_from_flags_presets_programs_or_the_default() {
        let budget = fixed(14).budget;
        let args = |extra: &[&str]| {
            let all = ["sublet", "run"].iter().chain(extra).chain(&["--", "x"]);
            match crate::Cli::try_parse_from(all).unwrap().command {
                crate::Commands::Run(args) => args,
                _ => unreachable!(),
            }
        };
        assert_eq!(
            size(&args(&[]), "cargo", &budget),
            (7, 8 * GB, Source::BuiltIn)
        );
        assert_eq!(
            size(&args(&[]), "pytest", &budget),
            (2, 2 * GB, Source::BuiltIn)
        );
        assert_eq!(
            size(&args(&[]), "make", &budget),
            (4, 4 * GB, Source::Default)
        );
        let small = args(&["--size", "small"]);
        assert_eq!(size(&small, "cargo", &budget), (1, GB, Source::Size));
        let large = args(&["--size", "large", "--memory", "20gb"]);
        assert_eq!(size(&large, "cargo", &budget), (8, 20 * GB, Source::Flags));
        assert_eq!(
            size(&args(&["--cpu", "3"]), "x", &budget),
            (3, 4 * GB, Source::Flags)
        );
        // A size cut to the maximums says where it came from, since a
        // built-in size is not something the agent asked for.
        let six = fixed(6).budget;
        let notes = |extra: &[&str], program| cut_notes(&args(extra), program, &six);
        let built_in = ["the built-in size for xcodebuild is 8 cores, and it gets at most 6."];
        assert_eq!(notes(&[], "xcodebuild"), built_in);
        assert_eq!(notes(&["--memory", "1gb"], "xcodebuild"), built_in);
        assert_eq!(
            notes(&["--size", "large"], "x"),
            ["its --size is 8 cores, and it gets at most 6."]
        );
        assert_eq!(
            notes(&["--cpu", "20", "--memory", "200gb"], "x"),
            [
                "asked for 20 cores, and it gets at most 6.",
                "asked for 200 GB, and it gets at most 48 GB."
            ]
        );
        assert!(notes(&["--cpu", "6"], "xcodebuild").is_empty());
        // `--wait` and `--no-wait` do not mix, and the command comes after `--`.
        let parse = |all: &[&str]| crate::Cli::try_parse_from(all).is_ok();
        assert!(!parse(&[
            "sublet",
            "run",
            "--wait",
            "1s",
            "--no-wait",
            "--",
            "x"
        ]));
        assert!(!parse(&["sublet", "run", "x"]));
        assert!(!parse(&["sublet", "run", "--"]));
        assert!(parse(&["sublet", "run", "--", "x", "--name", "-j"]));
    }

    #[test]
    fn names_come_from_the_flag_the_lease_or_the_program() {
        assert_eq!(run_name(None, None, "cargo").unwrap(), "cargo");
        assert_eq!(run_name(None, Some("web"), "npm").unwrap(), "web");
        assert_eq!(run_name(Some("lint"), Some("web"), "npm").unwrap(), "lint");
        assert!(run_name(Some(""), None, "x").is_err());
        assert!(run_name(Some("a\nb"), None, "x").is_err());
        assert_eq!(program_name(OsStr::new("/usr/bin/cargo")), "cargo");
        assert_eq!(program_name(OsStr::new("./ci.sh")), "ci.sh");
        assert_eq!(program_name(OsStr::new("/")), "command");
    }

    #[test]
    fn output_and_exit_codes_pass_through() {
        let place = Place::new();
        let (code, stdout, stderr) =
            place.run(&["--", "/bin/sh", "-c", "echo out; echo err >&2; exit 101"]);
        assert_eq!(code, 101, "{stderr}");
        assert!(
            stdout.contains("out\n") && !stdout.contains("sublet"),
            "{stdout}"
        );
        assert!(
            stderr.contains("err\n") && !stderr.contains("sublet:"),
            "{stderr}"
        );
        assert!(place.mine().is_empty());
        // A program that is not found or cannot run takes no place.
        let (code, _, stderr) = place.run(&["--", "carg-is-not-a-program"]);
        assert_eq!(code, 127, "{stderr}");
        assert!(last_line(&stderr).contains("was not found"), "{stderr}");
        let (code, _, stderr) = place.run(&["--", "/etc/hosts"]);
        assert_eq!(code, 126, "{stderr}");
        assert!(last_line(&stderr).contains("cannot run"), "{stderr}");
        assert!(place.mine().is_empty());
        // A command killed by a signal gives 128 plus the signal.
        let (code, _, _) = place.run(&["--", "/bin/sh", "-c", "kill -9 $$"]);
        assert_eq!(code, 137);
    }

    #[test]
    fn the_grant_reaches_the_tools() {
        let place = Place::new();
        let show = "echo $SUBLET_CPU $CARGO_BUILD_JOBS $NEXTEST_TEST_THREADS \
                    $CMAKE_BUILD_PARALLEL_LEVEL $MAKEFLAGS $SUBLET_MEMORY ${#SUBLET_RUN} \
                    $RUST_TEST_THREADS";
        let (code, stdout, stderr) =
            place.run(&["--cpu", "6", "--memory", "2gb", "--", "/bin/sh", "-c", show]);
        assert_eq!(code, 0, "{stderr}");
        assert_eq!(stdout.lines().last().unwrap(), "6 6 6 6 -j6 2048 16 6");
        // The caller's choice is kept.
        let mut command = place.command(&["--cpu", "6", "--", "/bin/sh", "-c", show]);
        let command = command
            .env("CARGO_BUILD_JOBS", "2")
            .env("RUST_TEST_THREADS", "3");
        let (code, stdout, _) = ended(command.spawn().unwrap());
        assert_eq!(code, 0);
        let last = stdout.lines().last().unwrap().to_string();
        assert!(
            last.starts_with("6 2 6 6 -j6 ") && last.ends_with(" 3"),
            "{last}"
        );
        // A run that asks for 6 cores with 4 free gets 4.
        let _held = place.hold(4);
        let (code, stdout, _) = place.run(&["--cpu", "6", "--", "/bin/sh", "-c", show]);
        assert_eq!(code, 0);
        assert!(stdout.lines().last().unwrap().starts_with("4 4 4 4 -j4 "));
        // More than the budget is cut, with a note.
        drop(_held);
        let (code, _, stderr) = place.run(&["--cpu", "20", "--", "/usr/bin/true"]);
        assert_eq!(code, 0);
        assert!(
            stderr.contains("sublet: asked for 20 cores, and it gets at most 8."),
            "{stderr}"
        );
    }

    #[test]
    fn signals_reach_the_command() {
        let place = Place::new();
        // Each one sent to sublet alone is passed on. An agent's tool often
        // signals only the process that it started. Its own group is never
        // the one that a terminal signals.
        for (name, sent) in [
            ("INT", rustix::process::Signal::INT),
            ("QUIT", rustix::process::Signal::QUIT),
            ("TERM", rustix::process::Signal::TERM),
        ] {
            // Perl, because /bin/sh now and then loses a SIGINT that comes
            // while it starts or waits for another program.
            let trap = format!(
                "$| = 1; $SIG{{{name}}} = sub {{ print STDERR qq(got {name}\\n); exit 3 }}; \
                 print qq(ready\\n); sleep 1 while 1"
            );
            let mut child = place
                .command(&["--", "/usr/bin/perl", "-e", &trap])
                .process_group(0)
                .spawn()
                .unwrap();
            let mut stdout = BufReader::new(child.stdout.take().unwrap());
            read_until(&mut stdout, "ready");
            signal(&child, sent);
            let (code, _, stderr) = ended(child);
            assert_eq!(code, 3, "{stderr}");
            assert!(stderr.contains(&format!("got {name}")), "{stderr}");
        }
        // A command that SIGTERM ends gives 143, and SIGHUP is passed on too.
        for (sent, code) in [
            (rustix::process::Signal::TERM, 143),
            (rustix::process::Signal::HUP, 129),
        ] {
            let mut child = place.start(&["--", "/bin/sh", "-c", "echo ready; exec sleep 30"]);
            let mut stdout = BufReader::new(child.stdout.take().unwrap());
            read_until(&mut stdout, "ready");
            signal(&child, sent);
            let start = Instant::now();
            assert_eq!(ended(child).0, code);
            assert!(start.elapsed() < Duration::from_secs(20));
        }
        assert!(place.mine().is_empty());
    }

    /// Samples are saved while the command runs, without the processes that
    /// moved to a group of their own. A change that comes too soon after a
    /// save is written later, so a run that hangs is seen as idle.
    #[test]
    fn samples_show_what_a_run_uses() {
        let dir = tempfile::tempdir().unwrap();
        let runs = Runs::open(dir.path()).unwrap();
        let ask = Ask {
            project: "/p/a".into(),
            name: "x".into(),
            program: "sh".into(),
            args: runs::hash_args(&["x"]),
            agent: None,
            cpu: 2,
            memory: GB,
            source: Source::Flags,
        };
        let mut run = Run::new(ask, 1, scan::now()).unwrap();
        let holder = runs.join(&runs.lock().unwrap(), &mut run).unwrap();
        // Busy for about 2 seconds, then it hangs.
        let script = "set -m; /bin/sleep 60 & set +m; /bin/sleep 60 & \
                      end=$((SECONDS + 2)); while [ $SECONDS -lt $end ]; do :; done; wait";
        let mut child = Command::new("/bin/bash")
            .args(["-c", script])
            .spawn()
            .unwrap();
        run.state = State::Running;
        run.granted = Some(2);
        run.started = Some(scan::now());
        run.command = Proc::of(child.id() as i32);
        holder.save(&run).unwrap();
        let (stop, stopped) = mpsc::channel::<()>();
        let (first, last) = thread::scope(|scope| {
            let (holder, run) = (&holder, run.clone());
            scope.spawn(move || {
                let (every, save) = (Duration::from_millis(200), Duration::from_secs(4));
                keep_sampling(holder, run, &stopped, every, save);
            });
            let wait_for = |found: fn(&Run) -> bool| {
                let deadline = Instant::now() + Duration::from_secs(30);
                loop {
                    let saved = runs.list().unwrap().0.remove(0);
                    if found(&saved) || Instant::now() >= deadline {
                        return saved;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            };
            let first = wait_for(|run| run.live.is_some());
            let last = wait_for(|run| run.idle_since.is_some());
            drop(stop);
            (first, last)
        });
        let tree = crate::procs::tree(&[run.command.unwrap()]);
        for proc in &tree {
            let pid = rustix::process::Pid::from_raw(proc.pid).unwrap();
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
        child.wait().unwrap();
        assert!(first.live.is_some_and(|live| live > 0) && first.idle_since.is_none());
        assert!(last.idle_since.is_some(), "{last:?}");
        assert_eq!((tree.len(), last.sampled.len()), (3, 1), "{last:?}");
        holder.end(&runs.lock().unwrap()).unwrap();
        assert!(runs.list().unwrap().0.is_empty());
    }

    /// The command gets a signal to the whole group once, and one to sublet
    /// alone too.
    #[test]
    fn a_signal_reaches_the_command_once() {
        use rustix::process::{Pid, Signal, kill_process, kill_process_group};
        let place = Place::new();
        let trap = "$| = 1; $n = 0; $SIG{INT} = sub { $n++ }; \
                    $SIG{TERM} = sub { print qq(got $n\\n); exit 0 }; \
                    print qq(ready\\n); sleep 1 while 1";
        let mut child = place
            .command(&["--", "/usr/bin/perl", "-e", trap])
            .process_group(0)
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        read_until(&mut stdout, "ready");
        let pid = Pid::from_child(&child);
        let pause = || thread::sleep(Duration::from_millis(700));
        kill_process_group(pid, Signal::INT).unwrap();
        pause();
        kill_process(pid, Signal::INT).unwrap();
        pause();
        kill_process_group(pid, Signal::INT).unwrap();
        pause();
        kill_process(pid, Signal::TERM).unwrap();
        read_until(&mut stdout, "got 3");
        assert_eq!(ended(child).0, 0);
    }

    /// Such as `timeout`, which a signal to sublet's group does not reach.
    #[test]
    fn a_group_signal_is_passed_to_a_command_in_its_own_group() {
        use rustix::process::{Pid, Signal, kill_process_group};
        let place = Place::new();
        let script = "setpgrp(0, 0); $| = 1; $SIG{TERM} = sub { print qq(got it\\n); exit 0 }; \
                      print qq(ready\\n); sleep 1 while 1";
        let mut child = place
            .command(&["--", "/usr/bin/perl", "-e", script])
            .process_group(0)
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        read_until(&mut stdout, "ready");
        kill_process_group(Pid::from_child(&child), Signal::TERM).unwrap();
        read_until(&mut stdout, "got it");
        assert_eq!(ended(child).0, 0);
    }

    #[test]
    fn a_group_kill_stops_the_command_and_the_run_is_taken_back() {
        let place = Place::new();
        let pid_file = place.project.join("pid");
        let script = format!("echo $$ > '{}'; exec sleep 30", pid_file.display());
        // The agent's tool runs `sublet` in a group of its own.
        let child = place
            .command(&["--", "/bin/sh", "-c", &script])
            .process_group(0)
            .spawn()
            .unwrap();
        let pid = waits_for(&pid_file);
        place.wait_for_command();
        let group = rustix::process::Pid::from_child(&child);
        rustix::process::kill_process_group(group, rustix::process::Signal::KILL).unwrap();
        assert_eq!(ended(child).0, -1);
        let deadline = Instant::now() + Duration::from_secs(30);
        while Proc::of(pid).is_some() {
            assert!(Instant::now() < deadline, "the command still runs");
            thread::sleep(Duration::from_millis(20));
        }
        let taken = place.tidy(scan::now());
        assert_eq!(taken.len(), 1, "{taken:?}");
        assert_eq!((taken[0].program.as_str(), taken[0].pid), ("sh", pid));
        assert!(place.mine().is_empty());
    }

    #[test]
    fn a_killed_sublet_leaves_an_orphaned_run_that_counts() {
        let place = Place::new();
        let pid_file = place.project.join("pid");
        let script = format!("echo $$ > '{}'; exec sleep 30", pid_file.display());
        // The command keeps the output open after sublet dies.
        let mut child = place
            .command(&["--cpu", "6", "--", "/bin/sh", "-c", &script])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = waits_for(&pid_file);
        place.wait_for_command();
        signal(&child, rustix::process::Signal::KILL);
        child.wait().unwrap();
        // The build goes on, so the run still counts its cores.
        assert!(place.tidy(scan::now()).is_empty());
        let orphan = place.wait_for(State::Running);
        assert!(orphan.is_orphaned(scan::now()));
        let (code, _, stderr) = place.run(&["--no-wait", "--cpu", "6", "--", "/usr/bin/true"]);
        assert_eq!(code, 75, "{stderr}");
        // Once it ends, the next pass takes it back and starts the next run.
        rustix::process::kill_process(
            rustix::process::Pid::from_raw(pid).unwrap(),
            rustix::process::Signal::KILL,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while Proc::of(pid).is_some() {
            assert!(Instant::now() < deadline, "the command still runs");
            thread::sleep(Duration::from_millis(20));
        }
        let (code, _, stderr) = place.run(&["--no-wait", "--cpu", "6", "--", "/usr/bin/true"]);
        assert_eq!(code, 0, "{stderr}");
        let log = fs::read_to_string(place.store.root().join("reap.log")).unwrap();
        assert!(
            log.contains(&format!(
                "took back a run whose sublet process stopped (sh, pid {pid})"
            )),
            "{log}"
        );
        assert!(place.mine().is_empty());
    }

    #[test]
    fn a_failure_after_the_start_keeps_the_exit_code() {
        let place = Place::new();
        let runs_dir = place.runs_dir();
        fs::create_dir_all(&runs_dir).unwrap();
        // The command takes away sublet's right to end its record.
        let script = "chmod 500 \"$1\"; exit 101";
        let dir = runs_dir.to_str().unwrap();
        let (code, _, stderr) = place.run(&["--", "/bin/sh", "-c", script, "sh", dir]);
        fs::set_permissions(
            &runs_dir,
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        assert_eq!(code, 101, "{stderr}");
        assert!(
            last_line(&stderr).contains("could not end the run"),
            "{stderr}"
        );
        // Cleanup takes it back later. The command may have taken the right
        // away before its pid was saved, which keeps the run for a few
        // seconds, so it looks a minute later.
        assert_eq!(place.tidy(scan::now() + 60).len(), 1);
        // The command's pid cannot be recorded, and it runs on.
        let mut command = place.command(&["--", "/bin/sh", "-c", "sleep 0.2; echo ran; exit 101"]);
        let (code, stdout, stderr) =
            ended(command.env("SUBLET_TEST_SAVE_FAILS", "1").spawn().unwrap());
        assert_eq!(code, 101, "{stderr}");
        // After what the test harness prints.
        assert!(stdout.ends_with("\nran\n"), "{stdout}");
        assert!(
            stderr.contains(
                "sublet: could not record the command's pid, so if sublet stops before the \
                 command ends, its run stops counting: a test made it fail"
            ),
            "{stderr}"
        );
        assert!(place.mine().is_empty());
    }

    #[test]
    fn a_failure_before_the_start_exits_125() {
        let place = Place::new();
        let mut command = place.command(&["--", "/bin/echo", "hi"]);
        let (code, stdout, stderr) =
            ended(command.env("SUBLET_TEST_HOST_FAILS", "1").spawn().unwrap());
        assert_eq!(code, 125, "{stderr}");
        assert!(!stdout.contains("hi"), "{stdout}");
        assert_eq!(last_line(&stderr), "sublet: the Mac could not be read");
        assert!(place.mine().is_empty());
    }

    #[test]
    fn an_ignored_sigchld_keeps_the_exit_code() {
        let place = Place::new();
        let mut command = place.command(&["--", "/bin/sh", "-c", "sleep 0.1; exit 7"]);
        // SAFETY: `signal` is async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                libc::signal(libc::SIGCHLD, libc::SIG_IGN);
                Ok(())
            });
        }
        let (code, _, stderr) = ended(command.spawn().unwrap());
        assert_eq!(code, 7, "{stderr}");
    }

    #[test]
    fn a_terminal_works_as_usual() {
        let place = Place::new();
        // `sublet run ARGS` on a terminal, through `shell` when given, which
        // runs it as `"$0" "$@"`.
        let script = |args: &[&str], shell: Option<&str>| {
            let inner = place.command(args);
            let mut command = Command::new("/usr/bin/script");
            command.args(["-q", "/dev/null"]);
            if let Some(shell) = shell {
                command.args(["/bin/sh", "-c", shell]);
            }
            command.arg(inner.get_program());
            command.args(inner.get_args());
            command.current_dir(&place.project);
            for (name, value) in inner.get_envs() {
                match value {
                    Some(value) => command.env(name, value),
                    None => command.env_remove(name),
                };
            }
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            command
        };
        let test = "test -t 0 && test -t 1 && test -t 2 && echo on a terminal";
        let mut child = script(&["--", "/bin/sh", "-c", test], None)
            .spawn()
            .unwrap();
        let mut output = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut output)
            .unwrap();
        child.wait().unwrap();
        assert!(output.contains("on a terminal"), "{output}");
        // Ctrl-C reaches the command, and sublet ends the run. The terminal's
        // settings are the same afterwards.
        let shell = "stty -g > before; \"$0\" \"$@\"; echo $? > code; stty -g > after";
        let args = ["--", "/bin/sh", "-c", "echo ready; exec sleep 30"];
        let mut child = script(&args, Some(shell)).spawn().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        while !line.contains("ready") {
            line.clear();
            assert!(stdout.read_line(&mut line).unwrap() > 0, "no output");
        }
        let start = Instant::now();
        child.stdin.as_mut().unwrap().write_all(b"\x03").unwrap();
        let mut rest = String::new();
        stdout.read_to_string(&mut rest).unwrap();
        child.wait().unwrap();
        assert!(start.elapsed() < Duration::from_secs(20));
        assert!(place.mine().is_empty(), "{rest}");
        let read = |name: &str| fs::read_to_string(place.project.join(name)).unwrap();
        assert_eq!(read("code"), "130\n", "{rest}");
        assert_eq!(read("before"), read("after"));
    }

    #[test]
    fn waiting_runs_keep_their_place() {
        let place = Place::new();
        let held = place.hold(8);
        let ask = ["--wait", "1s", "--cpu", "4", "--", "/bin/echo", "hi"];
        // `--wait` runs out.
        let start = Instant::now();
        let (code, stdout, stderr) = place.run(&ask);
        assert_eq!(code, 75, "{stderr}");
        assert!(start.elapsed() < Duration::from_secs(20));
        assert!(stdout.lines().all(|line| line != "hi"));
        assert!(
            stderr.contains("sublet: waiting for 4 cores and 4 GB."),
            "{stderr}"
        );
        assert_eq!(
            last_line(&stderr),
            "sublet: waited 1s and is still #1 on the waitlist. Nothing ran. Run the same \
             command again within 2 minutes to keep your place."
        );
        let kept = place.wait_for(State::Kept);
        // The same command takes the place back, keeping its number and the
        // time it first joined.
        let child = place.start(&["--wait", "30s", "--cpu", "4", "--", "/bin/echo", "hi"]);
        let waiting = place.wait_for(State::Waiting);
        assert_eq!((waiting.seq, waiting.joined), (kept.seq, kept.joined));
        assert_eq!(place.mine().len(), 1);
        // SIGTERM withdraws it, and it keeps its place again.
        thread::sleep(Duration::from_millis(300));
        signal(&child, rustix::process::Signal::TERM);
        let start = Instant::now();
        let (code, _, stderr) = ended(child);
        assert_eq!(code, 143, "{stderr}");
        // Well before its 30 seconds ran out, even on a slow disk.
        assert!(start.elapsed() < Duration::from_secs(20));
        assert!(
            last_line(&stderr).contains("because of SIGTERM"),
            "{stderr}"
        );
        let kept = place.wait_for(State::Kept);
        assert_eq!(kept.seq, waiting.seq);
        // SIGKILL leaves a waiting record, which the next pass keeps.
        let child = place.start(&["--wait", "30s", "--cpu", "4", "--", "/bin/echo", "hi"]);
        let waiting = place.wait_for(State::Waiting);
        signal(&child, rustix::process::Signal::KILL);
        ended(child);
        place.tidy(scan::now());
        assert_eq!(place.wait_for(State::Kept).seq, waiting.seq);
        // Another command joins at the back.
        let (code, _, _) = place.run(&["--wait", "0s", "--cpu", "4", "--", "/bin/echo", "other"]);
        assert_eq!(code, 75);
        let seqs: Vec<_> = place.mine().iter().map(|run| run.seq).collect();
        assert_eq!(seqs, [waiting.seq, waiting.seq + 1], "{seqs:?}");
        // `--no-wait` keeps no place.
        let start = Instant::now();
        let (code, _, stderr) = place.run(&["--no-wait", "--cpu", "4", "--", "/bin/echo", "no"]);
        assert_eq!(code, 75);
        assert!(start.elapsed() < Duration::from_secs(60));
        assert!(last_line(&stderr).contains("--no-wait"), "{stderr}");
        assert_eq!(place.mine().len(), 2);
        // Once there is room, the kept place's command starts.
        held.end(&place.runs().lock().unwrap()).unwrap();
        let (code, stdout, stderr) = place.run(&ask);
        assert_eq!(code, 0, "{stderr}");
        assert_eq!(stdout.lines().last(), Some("hi"));
        assert_eq!(place.mine().len(), 1);
    }

    #[test]
    fn signals_withdraw_a_waiting_run() {
        use rustix::process::Signal;
        let place = Place::new();
        let _held = place.hold(8);
        let ask = ["--wait", "30s", "--cpu", "4", "--", "/usr/bin/true"];
        // The place is said once when waiting starts, and not on every look.
        let (code, _, stderr) = place.run(&["--wait", "3s", "--cpu", "4", "--", "/usr/bin/true"]);
        assert_eq!(code, 75, "{stderr}");
        assert_eq!(stderr.matches("sublet: waiting for").count(), 1, "{stderr}");
        for (sent, code, name) in [
            (Signal::INT, 130, "SIGINT"),
            (Signal::HUP, 129, "SIGHUP"),
            (Signal::QUIT, 131, "SIGQUIT"),
        ] {
            let child = place.start(&ask);
            place.wait_for(State::Waiting);
            signal(&child, sent);
            let (got, _, stderr) = ended(child);
            assert_eq!(got, code, "{stderr}");
            let because = format!("because of {name}");
            assert!(last_line(&stderr).contains(&because), "{stderr}");
            place.wait_for(State::Kept);
        }
        // A signal the caller ignored, such as SIGHUP under nohup, stays
        // ignored.
        let mut command = place.command(&ask);
        // SAFETY: `signal` is async-signal-safe.
        unsafe {
            command.pre_exec(|| {
                libc::signal(libc::SIGHUP, libc::SIG_IGN);
                Ok(())
            });
        }
        let child = command.spawn().unwrap();
        place.wait_for(State::Waiting);
        signal(&child, Signal::HUP);
        thread::sleep(Duration::from_millis(500));
        assert_eq!(place.mine()[0].state, State::Waiting);
        signal(&child, Signal::TERM);
        assert_eq!(ended(child).0, 143);
    }

    #[test]
    fn a_stopped_waiting_run_holds_up_nobody() {
        use rustix::process::Signal;
        let place = Place::new();
        let _held = place.hold(6);
        // It needs 3 of the 2 free cores, so it waits as #1.
        let first = place.start(&["--wait", "60s", "--cpu", "6", "--", "/usr/bin/true"]);
        let waiting = place.wait_for(State::Waiting);
        let ask = ["--no-wait", "--cpu", "2", "--", "/usr/bin/true"];
        assert_eq!(place.run(&ask).0, 75);
        // Ctrl-Z, or SIGSTOP. Not while it holds `runs.lock`, which would
        // stop every run.
        let runs = place.runs();
        loop {
            signal(&first, Signal::STOP);
            if runs.try_lock(Duration::from_millis(200)).unwrap().is_some() {
                break;
            }
            signal(&first, Signal::CONT);
            thread::sleep(Duration::from_millis(50));
        }
        let (code, _, stderr) = ended_within(place.start(&ask));
        assert_eq!(code, 0, "{stderr}");
        let (shown, _) = crate::runview::read(place.store.root()).unwrap();
        let status = shown
            .iter()
            .find(|s| s.run.ticket == waiting.ticket)
            .unwrap()
            .status;
        assert_eq!(status, crate::runview::Status::Stopped);
        // Once it goes on, it is first in line again, with its number.
        signal(&first, Signal::CONT);
        assert_eq!(place.wait_for(State::Waiting).seq, waiting.seq);
        assert_eq!(place.run(&ask).0, 75);
        signal(&first, Signal::TERM);
        assert_eq!(ended_within(first).0, 143);
    }

    #[test]
    fn runs_start_and_end_while_cleanup_holds_the_store_lock() {
        let place = Place::new();
        // As a long cleanup would.
        let _cleanup = place.store.lock().unwrap();
        let (code, _, stderr) = ended_within(place.start(&["--no-wait", "--", "/usr/bin/true"]));
        assert_eq!(code, 0, "{stderr}");
        // A waiting run is taken off the waitlist too.
        let held = place.hold(8);
        let child = place.start(&["--wait", "30s", "--cpu", "4", "--", "/usr/bin/true"]);
        let waiting = place.wait_for(State::Waiting);
        let which = crate::stop::Which::Ticket(waiting.ticket);
        crate::stop::release(place.store.root(), &which).unwrap();
        assert_eq!(ended_within(child).0, 75);
        drop(held);
    }

    #[test]
    fn a_run_in_a_leased_folder_takes_the_lease_project_and_name() {
        let place = Place::new();
        let (_, path) = place
            .store
            .lease(&place.project, Some("web"), Some(172_800), None)
            .unwrap();
        let _held = place.hold(8);
        let mut command = place.command(&["--wait", "0s", "--cpu", "4", "--", "/usr/bin/true"]);
        let (code, _, stderr) = ended(command.current_dir(&path).spawn().unwrap());
        assert_eq!(code, 75, "{stderr}");
        let mine = place.mine();
        assert_eq!(mine.len(), 1, "{mine:?}");
        assert_eq!((mine[0].name.as_str(), mine[0].state), ("web", State::Kept));
    }

    /// Six agents start `cargo test` in six worktrees at once, on a budget
    /// of 8 cores. Each cargo asks for half of it, so two run at a time.
    #[test]
    fn six_cargo_tests_share_a_small_budget() {
        let place = Place::new();
        let base = place.project.parent().unwrap().to_path_buf();
        // The cargo that builds these tests, so its name is `cargo`.
        let cargo = env::var_os("CARGO").unwrap_or_else(|| env!("CARGO").into());
        let cargo = cargo.to_str().unwrap();
        let test = "#[test]\nfn holds_its_share() {\n    \
                    let cpu = std::env::var(\"SUBLET_CPU\").unwrap();\n    \
                    assert_eq!(std::env::var(\"CARGO_BUILD_JOBS\").unwrap(), cpu);\n    \
                    std::thread::sleep(std::time::Duration::from_millis(500));\n}\n";
        let children: Vec<_> = (0..6)
            .map(|i| {
                let worktree = base.join(format!("wt{i}"));
                fs::create_dir_all(worktree.join("src")).unwrap();
                fs::write(worktree.join(".git"), "gitdir: x").unwrap();
                let manifest = format!(
                    "[package]\nname = \"wt{i}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"
                );
                fs::write(worktree.join("Cargo.toml"), manifest).unwrap();
                fs::write(worktree.join("src/lib.rs"), test).unwrap();
                let mut command = place.command(&[
                    "--name",
                    "cargo",
                    "--wait",
                    "10m",
                    "--",
                    cargo,
                    "test",
                    "--offline",
                    "--quiet",
                ]);
                // Its own CARGO_HOME, so it never waits for the locks of the
                // developer's other builds. The crates need nothing from it.
                command
                    .current_dir(&worktree)
                    .env("CARGO_TARGET_DIR", base.join(format!("target{i}")))
                    .env("CARGO_HOME", base.join("cargo-home"));
                let child = command.spawn().unwrap();
                thread::spawn(move || ended(child))
            })
            .collect();
        let (mut most, mut seen) = (0, std::collections::HashSet::new());
        while children.iter().any(|child| !child.is_finished()) {
            // Under the lock, so one sample never mixes a run that ended
            // with the one that took its cores.
            let runs = place.runs();
            let lock = runs.lock().unwrap();
            let (all, _) = runs.list().unwrap();
            drop(lock);
            let running: Vec<_> = all.iter().filter(|r| r.state == State::Running).collect();
            let cores: u32 = running.iter().map(|r| r.granted.unwrap()).sum();
            assert!(cores <= 8, "{running:?}");
            most = most.max(running.len());
            seen.extend(all.iter().map(|run| run.ticket.clone()));
            thread::sleep(Duration::from_millis(20));
        }
        let mut waited = 0;
        for child in children {
            let (code, stdout, stderr) = child.join().unwrap();
            assert_eq!(code, 0, "{stdout}{stderr}");
            waited += usize::from(stderr.contains("sublet: waiting for 4 cores and 8 GB."));
        }
        assert_eq!(seen.len(), 6);
        assert_eq!(most, 2);
        assert!(waited >= 1);
        let (all, _) = place.runs().list().unwrap();
        assert!(all.is_empty(), "{all:?}");
    }

    /// Sublet 0.3.0 still leases, lists and cleans up beside runs. It uses
    /// `SUBLET_OLD`, the path of that version's binary, or a Homebrew one of
    /// that version, and says on stderr that it was skipped when there is
    /// none, as on CI.
    #[test]
    fn version_0_3_0_works_beside_runs() {
        let is_old = |path: &Path| {
            Command::new(path)
                .arg("--version")
                .output()
                .is_ok_and(|out| out.stdout == b"sublet 0.3.0\n")
        };
        let old = env::var_os("SUBLET_OLD").map(PathBuf::from).or_else(|| {
            ["/opt/homebrew/bin/sublet", "/usr/local/bin/sublet"]
                .map(PathBuf::from)
                .into_iter()
                .find(|path| is_old(path))
        });
        let Some(old) = old else {
            eprintln!("skipped: set SUBLET_OLD to the path of a sublet 0.3.0 binary");
            return;
        };
        let place = Place::new();
        let root = place.store.root();
        let sublet = |args: &[&str]| {
            let output = Command::new(&old)
                .args(args)
                .current_dir(&place.project)
                .env("SUBLET_HOME", root)
                .stdin(Stdio::null())
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout).into_owned();
            let error = String::from_utf8_lossy(&output.stderr).into_owned();
            assert!(output.status.success(), "{args:?}: {text}{error}");
            text
        };
        assert_eq!(sublet(&["--version"]).trim(), "sublet 0.3.0");
        // A running run, a kept place, settings and estimates.
        let held = place.hold(8);
        let (code, _, _) = place.run(&["--wait", "0s", "--cpu", "4", "--", "/usr/bin/true"]);
        assert_eq!(code, 75);
        fs::write(root.join("host.json"), "{\"cpu\": 8}").unwrap();
        fs::write(root.join("estimates.json"), "{}").unwrap();
        let before = files(root);
        assert!(before.len() >= 6, "{before:?}");
        let path = sublet(&["lease", "--name", "cargo", "--idle", "1d"]);
        let path = PathBuf::from(path.trim());
        assert!(path.is_dir());
        fs::write(path.join("file"), "x").unwrap();
        let listed = sublet(&["list"]);
        assert!(listed.contains("  name       cargo"), "{listed}");
        sublet(&["reap", "--dry-run"]);
        sublet(&["reap"]);
        sublet(&["terminate", "--idle", "15m", "--dry-run"]);
        sublet(&["release", "--name", "cargo"]);
        assert!(!path.exists());
        sublet(&["reap"]);
        // It changed none of the new files.
        assert_eq!(files(root), before);
        // And this version still sees the runs.
        let (all, _) = place.runs().list().unwrap();
        assert_eq!(all.len(), 2, "{all:?}");
        drop(held);
    }

    /// The files for runs, settings and estimates, with their contents.
    fn files(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut found: Vec<_> = fs::read_dir(root.join(runs::DIR))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .chain(["host.json", "estimates.json", "runs.lock"].map(|name| root.join(name)))
            .map(|path| {
                let text = fs::read(&path).unwrap();
                (path, text)
            })
            .collect();
        found.sort();
        found
    }

    #[test]
    fn released_runs_end() {
        let place = Place::new();
        let release = |ticket: &str| {
            let which = crate::stop::Which::Ticket(ticket.into());
            crate::stop::release(place.store.root(), &which).unwrap()
        };
        // A waiting run is taken off the waitlist and keeps no place.
        let held = place.hold(8);
        let child = place.start(&["--wait", "30s", "--cpu", "4", "--", "/usr/bin/true"]);
        let waiting = place.wait_for(State::Waiting);
        let lines = release(&waiting.ticket);
        assert_eq!(
            lines,
            [format!(
                "Took run {} (true) off the waitlist.",
                waiting.ticket
            )]
        );
        let start = Instant::now();
        let (code, _, stderr) = ended(child);
        assert_eq!(code, 75, "{stderr}");
        assert!(start.elapsed() < Duration::from_secs(20));
        assert_eq!(
            last_line(&stderr),
            "sublet: this run was taken off the waitlist. Nothing ran."
        );
        assert!(place.mine().is_empty());
        drop(held);
        // A running run's command gets SIGTERM, and sublet exits as it does.
        let mut child = place.start(&["--", "/bin/sh", "-c", "echo ready; exec sleep 30"]);
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        read_until(&mut stdout, "ready");
        let running = place.wait_for_command();
        let lines = release(&running.ticket);
        let pid = running.command.unwrap().pid;
        assert_eq!(
            lines,
            [format!("Ended run {} (sh, pid {pid}).", running.ticket)]
        );
        assert_eq!(ended(child).0, 143);
        assert!(place.mine().is_empty());
    }

    #[test]
    fn a_waiting_run_starts_soon_after_room_frees_up() {
        let place = Place::new();
        let held = place.hold(8);
        // Without a change in `runs/`, it would look again only after a
        // minute, so starting within seconds shows that the change woke it.
        // The time itself is left loose, because other tests load the Mac.
        let mut command = place.command(&["--wait", "60s", "--cpu", "4", "--", "/usr/bin/true"]);
        let child = command.env("SUBLET_TEST_LOOK_MS", "60000").spawn().unwrap();
        place.wait_for(State::Waiting);
        // Long enough for it to be asleep.
        thread::sleep(Duration::from_millis(500));
        let start = Instant::now();
        held.end(&place.runs().lock().unwrap()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while place.mine().iter().any(|run| run.state == State::Waiting) {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        let woke = start.elapsed();
        assert_eq!(ended(child).0, 0);
        assert!(woke < Duration::from_secs(20), "{woke:?}");
    }

    /// Starts a run that waits for cores on a budget read from a file, and
    /// returns it once it said it waits, with the file.
    fn waiting_on_a_host_file(place: &Place, args: &[&str], look_ms: &str) -> (Child, PathBuf) {
        let file = place.store.root().join("cores");
        fs::write(&file, "8").unwrap();
        let mut child = place
            .command(args)
            .env("SUBLET_TEST_HOST_FILE", &file)
            .env("SUBLET_TEST_LOOK_MS", look_ms)
            .spawn()
            .unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let mut line = String::new();
        while !line.contains("sublet: waiting") {
            line.clear();
            assert!(stderr.read_line(&mut line).unwrap() > 0, "it never waited");
        }
        // The rest of stderr is drained, so sublet never blocks on it.
        thread::spawn(move || io::copy(&mut stderr, &mut io::sink()));
        (child, file)
    }

    #[test]
    fn a_waiting_run_looks_again_when_nothing_in_runs_changes() {
        // Free memory and pressure change without any file changing, so a
        // waiting run looks again every 2 seconds.
        let place = Place::new();
        let _held = place.hold(6);
        let args = ["--wait", "60s", "--cpu", "6", "--", "/usr/bin/true"];
        let (child, file) = waiting_on_a_host_file(&place, &args, "2000");
        thread::sleep(Duration::from_millis(500));
        let start = Instant::now();
        fs::write(&file, "16").unwrap();
        let (code, _, _) = ended_within(child);
        assert_eq!(code, 0);
        // Well under the minute it would sleep without looking again. The
        // time is left loose, because other tests load the Mac.
        let woke = start.elapsed();
        assert!(woke < Duration::from_secs(20), "{woke:?}");
    }

    #[test]
    fn a_run_looks_once_more_before_it_gives_up() {
        // It sleeps through the rest of its wait, and room comes while it
        // sleeps, so only the look at the end of its wait finds it.
        let place = Place::new();
        let _held = place.hold(6);
        let args = ["--wait", "3s", "--cpu", "6", "--", "/usr/bin/true"];
        let (child, file) = waiting_on_a_host_file(&place, &args, "60000");
        thread::sleep(Duration::from_millis(500));
        fs::write(&file, "16").unwrap();
        let (code, _, _) = ended_within(child);
        assert_eq!(code, 0);
    }

    #[test]
    fn a_busy_lock_does_not_cost_a_run_its_last_look() {
        // Other runs' passes hold `runs.lock` nearly all the time, so the
        // look a `--no-wait` run makes once it has joined finds it busy.
        let place = Place::new();
        let done = Arc::new(AtomicBool::new(false));
        let busy = {
            let runs = place.runs();
            let done = Arc::clone(&done);
            thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    let lock = runs.lock().unwrap();
                    thread::sleep(Duration::from_millis(100));
                    drop(lock);
                    thread::sleep(Duration::from_millis(20));
                }
            })
        };
        let (code, _, stderr) = ended_within(place.start(&["--no-wait", "--", "/usr/bin/true"]));
        done.store(true, Ordering::Relaxed);
        busy.join().unwrap();
        assert_eq!(code, 0, "{stderr}");
    }

    #[test]
    fn the_first_run_after_a_restart_takes_back_every_dead_run() {
        // The Mac restarted with 3 runs recorded, holding 12 cores of 8. No
        // process has their start times.
        let place = Place::new();
        for _ in 0..3 {
            let (mut run, holder) = place.hold_run(4);
            run.command = Some(Proc { pid: 1, start: 1 });
            holder.save(&run).unwrap();
        }
        let (code, _, stderr) = place.run(&["--no-wait", "--cpu", "6", "--", "/usr/bin/true"]);
        assert_eq!(code, 0, "{stderr}");
        let (all, _) = place.runs().list().unwrap();
        assert!(all.is_empty(), "{all:?}");
        let log = fs::read_to_string(place.store.root().join("reap.log")).unwrap();
        assert_eq!(log.matches("took back").count(), 3, "{log}");
    }

    #[test]
    fn nested_runs_join_the_outer_grant() {
        let place = Place::new();
        let exe = env::current_exe().unwrap();
        let out = place.project.join("inner");
        let inner = [
            "--no-wait",
            "--cpu",
            "6",
            "--",
            "/bin/sh",
            "-c",
            "echo $SUBLET_CPU $(ls \"$SUBLET_TEST_ROOT\"/runs | grep -c json) > \"$1\"",
            "sh",
            out.to_str().unwrap(),
        ]
        .join("\u{1f}");
        // The inner run would need 3 of the 2 cores left, so without nesting
        // it would exit 75.
        let script = "SUBLET_TEST_ARGS=\"$SUBLET_TEST_INNER\" exec \"$0\" --exact --ignored \
                      runner::tests::child_run";
        let exe = exe.to_str().unwrap();
        let outer = |script: &str| {
            let mut command = place.command(&["--cpu", "6", "--", "/bin/sh", "-c", script, exe]);
            command.env("SUBLET_TEST_INNER", &inner);
            command
        };
        let (code, stdout, stderr) = ended(outer(script).spawn().unwrap());
        assert_eq!(code, 0, "{stdout}{stderr}");
        // The inner run adds no record beside the outer one.
        assert_eq!(fs::read_to_string(&out).unwrap(), "6 1\n");
        assert!(place.mine().is_empty());
        // Under an orphaned run: its sublet was killed, and its command then
        // runs sublet again.
        fs::remove_file(&out).unwrap();
        let (pid_file, go, done) = (
            place.project.join("pid"),
            place.project.join("go"),
            place.project.join("done"),
        );
        let script = format!(
            "echo $$ > '{pid}'; while [ ! -e '{go}' ]; do sleep 0.05; done; \
             SUBLET_TEST_ARGS=\"$SUBLET_TEST_INNER\" \"$0\" --exact --ignored runner::tests::child_run \
             >/dev/null 2>&1; echo $? > '{done}'",
            pid = pid_file.display(),
            go = go.display(),
            done = done.display(),
        );
        let mut child = outer(&script)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        waits_for(&pid_file);
        place.wait_for_command();
        signal(&child, rustix::process::Signal::KILL);
        child.wait().unwrap();
        fs::write(&go, "").unwrap();
        assert_eq!(waits_for(&done), 0);
        assert_eq!(fs::read_to_string(&out).unwrap(), "6 1\n");
    }

    #[test]
    fn other_runs_named_by_sublet_run_are_not_joined() {
        let place = Place::new();
        let _held = place.hold(6);
        // 6 cores would need 3 of the 2 left, so a run that does not join
        // exits 75.
        let ask = ["--no-wait", "--cpu", "6", "--", "/usr/bin/true"];
        let with = |ticket: &str| {
            let mut command = place.command(&ask);
            ended(command.env("SUBLET_RUN", ticket).spawn().unwrap())
        };
        // A run that does not exist, or a ticket that is not one.
        assert_eq!(with("0123456789abcdef").0, 75);
        assert_eq!(with("../x").0, 75);
        // An orphaned run whose command is not a parent of this one.
        let mut sibling = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let (mut orphan, holder) = place.hold_run(1);
        orphan.command = Proc::of(sibling.id() as i32);
        holder.save(&orphan).unwrap();
        drop(holder);
        let runs = place.runs();
        let deadline = Instant::now() + Duration::from_secs(30);
        while runs.is_held(&runs.lock().unwrap(), &orphan.ticket) {
            assert!(Instant::now() < deadline, "the orphan stayed held");
            thread::sleep(Duration::from_millis(20));
        }
        assert!(orphan.is_orphaned(scan::now()));
        assert_eq!(with(&orphan.ticket).0, 75);
        // A run that has not started yet.
        let waiting = place.start(&["--wait", "30s", "--cpu", "6", "--", "/usr/bin/true"]);
        let ticket = place.wait_for(State::Waiting).ticket;
        assert_eq!(with(&ticket).0, 75);
        signal(&waiting, rustix::process::Signal::TERM);
        ended(waiting);
        sibling.kill().unwrap();
        sibling.wait().unwrap();
    }
}
