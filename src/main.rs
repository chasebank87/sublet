//! Disposable storage for AI agents that cleans itself up when idle.

/// Prints a line, returning an error instead of panicking on a closed pipe.
macro_rules! say {
    ($($arg:tt)*) => {
        std::io::Write::write_fmt(&mut std::io::stdout(), format_args!("{}\n", format_args!($($arg)*)))?
    };
}

/// Prints a line to standard error if possible.
macro_rules! warn {
    ($($arg:tt)*) => {{
        let _ = std::io::Write::write_fmt(&mut std::io::stderr(), format_args!("{}\n", format_args!($($arg)*)));
    }};
}

mod access;
mod admit;
mod agent;
mod blocked;
mod brand;
mod clock;
mod duration;
mod fallback;
mod host;
mod merge;
mod notify;
mod pending;
mod procs;
mod run;
mod runner;
mod runs;
mod runview;
mod scan;
mod scans;
mod service;
mod setup;
mod space;
mod stop;
mod store;
mod text;
mod ui;
mod usage;
mod wake;

use anyhow::{Context, Result, anyhow, ensure};
use clap::{Parser, Subcommand};
use scan::Scan;
use std::{
    collections::HashMap,
    env,
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};
use store::{Deleted, Lease, Outcome, Store, Until};

#[derive(Parser)]
#[command(
    version,
    about = "Disposable storage for AI agents that cleans itself up when idle"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Lease a folder and print its path
    Lease {
        /// Delete the folder after this long without use, such as 12h, 2d or 1mo [default: 7d]
        #[arg(long, value_parser = duration::parse)]
        idle: Option<u64>,
        /// What the folder is for [default: default]
        #[arg(long)]
        name: Option<String>,
        /// What ends the lease. A merge lease defaults to 30d idle [default: idle]
        #[arg(long, value_enum)]
        until: Option<Until>,
        /// Delete the folder once it is larger than this and unused for 15m, such as 50gb [default: 50gb on the internal disk]
        #[arg(long, value_parser = space::parse_size)]
        max: Option<u64>,
    },
    /// List leases
    List,
    /// Delete a leased folder now, or with --run, end a run
    #[command(group(clap::ArgGroup::new("which").required(true).args(["id", "name"])))]
    Release {
        /// The ID shown by `sublet list`, or with --run, the ticket shown by
        /// `sublet runs`
        id: Option<String>,
        /// The name of a lease in this project, or with --run, of its runs
        #[arg(long)]
        name: Option<String>,
        /// End a run instead: its command gets SIGTERM, and SIGKILL 10s
        /// later. A waiting run is taken off the waitlist. Folders stay
        #[arg(long)]
        run: bool,
    },
    /// Delete idle folders, and folders whose branch was merged
    Reap {
        /// Show what would be deleted
        #[arg(long)]
        dry_run: bool,
        /// Also show why the other folders stay
        #[arg(long, requires = "dry_run")]
        explain: bool,
    },
    /// Run a command once the Mac has room for it
    Run(runner::Args),
    /// List running and waiting runs
    Runs,
    /// Delete folders unused for this long now, whatever their lifespan
    Terminate {
        /// How long a folder must be unused, such as 12h, 2d or 1w
        #[arg(long, value_parser = duration::parse)]
        idle: u64,
        /// Show what would be deleted
        #[arg(long)]
        dry_run: bool,
    },
    /// Open the dashboard
    Top,
    /// Print the rule for agents
    Instructions {
        /// Print it as a skill file
        #[arg(long)]
        skill: bool,
    },
    /// Choose other disks for leased folders
    #[command(subcommand)]
    Space(SpaceCommand),
    /// Show the cores and memory that runs may use
    Host {
        #[command(subcommand)]
        command: Option<HostCommand>,
    },
    /// Offer to add the rule or skill to agent files
    Setup {
        /// Only change this instruction file
        #[arg(long)]
        file: Option<PathBuf>,
        /// Do not ask
        #[arg(long, requires = "file")]
        yes: bool,
        /// Remove the rule or skill
        #[arg(long)]
        remove: bool,
        /// Update the rules and skills that are installed, without asking
        #[arg(long, conflicts_with_all = ["remove", "yes"])]
        update: bool,
    },
    /// Manage scheduled cleanup
    #[command(subcommand)]
    Service(ServiceCommand),
    /// Send a message when cleanup deletes folders
    #[command(subcommand)]
    Notify(NotifyCommand),
}

#[derive(Subcommand)]
enum SpaceCommand {
    /// Use a folder on another disk, such as /Volumes/SSD/sublet
    Add {
        path: PathBuf,
        /// What to call it [default: the disk's name]
        #[arg(long)]
        name: Option<String>,
        /// The most its folders should use, such as 200gb. Over it, new
        /// folders go elsewhere, and cleanup deletes the oldest unused ones
        #[arg(long, value_parser = space::parse_size)]
        limit: Option<u64>,
        /// Its place in the order, where 1 is tried first [default: after the others]
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        priority: Option<u16>,
        /// The most one lease may use before cleanup deletes it, such as 100gb
        #[arg(long, value_parser = space::parse_size)]
        max: Option<u64>,
        /// Free space to keep on its disk, or `none`. Below it, new folders go
        /// elsewhere, and cleanup deletes the oldest unused ones [default: 1gb]
        #[arg(long, value_parser = space::parse_limit)]
        min_free: Option<space::Limit>,
    },
    /// Show the spaces in the order they are tried
    List,
    /// Change a space
    #[command(group(
        clap::ArgGroup::new("what")
            .required(true)
            .multiple(true)
            .args(["limit", "priority", "max", "min_free"])
    ))]
    Set {
        /// The space, or `local` for the sublet folder
        name: String,
        /// The new limit, or `none`. Over it, cleanup deletes the oldest
        /// unused folders
        #[arg(long, value_parser = space::parse_limit)]
        limit: Option<space::Limit>,
        /// Its new place in the order
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
        priority: Option<u16>,
        /// The most one lease may use before cleanup deletes it, or `none`
        #[arg(long, value_parser = space::parse_limit)]
        max: Option<space::Limit>,
        /// Free space to keep on its disk, or `none`
        #[arg(long, value_parser = space::parse_limit)]
        min_free: Option<space::Limit>,
    },
    /// Give a space a new name
    Rename { name: String, new_name: String },
    /// Stop using a space
    Remove {
        name: String,
        /// Forget the folders that are on it and leave them there
        #[arg(long)]
        forget: bool,
    },
}

#[derive(Subcommand)]
enum HostCommand {
    /// Change the cores and memory that runs may use. Memory sizes count a
    /// GB as 1024 MB, as macOS does
    #[command(group(
        clap::ArgGroup::new("what")
            .required(true)
            .multiple(true)
            .args(["cpu", "memory", "max_cpu", "max_memory", "default_cpu", "default_memory"])
    ))]
    Set {
        /// The cores that runs may hold at once, or `none` [default: all but
        /// 2, or all but an eighth if that is more]
        #[arg(long, value_parser = host::parse_cpu_limit)]
        cpu: Option<host::Cores>,
        /// The memory that runs may reserve at once, such as 48gb, or `none`
        /// [default: all but 8gb, or all but a quarter if that is more]
        #[arg(long, value_parser = host::parse_memory_limit)]
        memory: Option<space::Limit>,
        /// The most cores one run may have, or `none` [default: the budget]
        #[arg(long, value_parser = host::parse_cpu_limit)]
        max_cpu: Option<host::Cores>,
        /// The most memory one run may reserve, or `none` [default: the budget]
        #[arg(long, value_parser = host::parse_memory_limit)]
        max_memory: Option<space::Limit>,
        /// The cores of a run that does not say [default: 4]
        #[arg(long, value_parser = host::parse_cpu)]
        default_cpu: Option<u32>,
        /// The memory of a run that does not say [default: 4gb]
        #[arg(long, value_parser = host::parse_memory)]
        default_memory: Option<u64>,
    },
}

#[derive(Subcommand)]
enum NotifyCommand {
    /// Send messages to an ntfy topic
    Ntfy {
        /// The server [default: https://ntfy.sh]
        #[arg(long)]
        server: Option<String>,
        /// The topic. Without one, a secret topic is made up
        #[arg(long)]
        topic: Option<String>,
        /// Read an access token from standard input
        #[arg(long)]
        token_stdin: bool,
        /// Also send project and lease names
        #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true")]
        names: Option<bool>,
    },
    /// Stop sending messages and forget the settings
    Off,
    /// Show whether messages are on
    Status,
    /// Send a test message
    Test,
}

#[derive(Subcommand)]
enum ServiceCommand {
    /// Clean up every 15 minutes
    Install,
    /// Show whether scheduled cleanup is on
    Status,
    /// Stop scheduled cleanup
    Uninstall,
}

/// The current folder, which a removed git worktree no longer has.
fn current_dir() -> Result<PathBuf> {
    env::current_dir().context(
        "the current folder no longer exists, so change to another one first. `sublet list` shows \
         every lease, and `sublet release ID` works from anywhere",
    )
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        // A usage error in `sublet run` must not look like the command's own
        // exit code.
        Err(e) if e.use_stderr() && env::args_os().nth(1).is_some_and(|a| a == "run") => {
            let _ = e.print();
            return ExitCode::from(runner::FAILED);
        }
        Err(e) => e.exit(),
    };
    // The command gets the caller's limits, not the raised one.
    let command = match cli.command {
        Commands::Run(args) => return ExitCode::from(runner::main(args)),
        command => command,
    };
    store::raise_file_limit();
    match run(command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe) =>
        {
            ExitCode::SUCCESS
        }
        Err(e) => {
            warn!(
                "sublet: {}",
                text::clean(&format!("{e:#}"), text::unicode())
            );
            ExitCode::FAILURE
        }
    }
}

fn run(command: Commands) -> Result<()> {
    // Cleanup and the dashboard walk in the background, so that their reads
    // yield the disk to other programs.
    if matches!(
        command,
        Commands::Reap { .. } | Commands::Terminate { .. } | Commands::Top
    ) {
        scan::walk_in_background();
    }
    match command {
        Commands::Lease {
            idle,
            name,
            until,
            max,
        } => {
            let store = Store::open()?;
            // Only the person using the Mac can change privacy settings.
            for (space, why) in blocked::survey(&store) {
                let why = text::clean(&why, text::unicode());
                warn!("sublet: skipped storage space {space}. Tell the user: {why}.");
            }
            let leased = store.lease_as(
                &current_dir()?,
                name.as_deref(),
                idle,
                until,
                max,
                agent::detect(),
            )?;
            let path = leased.path;
            let what = match leased.taken_back {
                true => "this folder was waiting to be deleted and still has its files",
                false => "this is a new, empty folder",
            };
            match leased.moved {
                Some(why) => warn!("sublet: {what}: {}", text::clean(&why, text::unicode())),
                None if leased.taken_back => warn!("sublet: {what}"),
                None => {}
            }
            if leased.lease.space.is_none() && !leased.skipped.is_empty() {
                let reasons = text::clean(&leased.skipped.join("; "), text::unicode());
                warn!(
                    "sublet: this folder is on the internal disk, because {reasons}. Tell the user."
                );
                fallback::report(&store, &leased.lease, &reasons, scan::now());
            }
            if let Some(why) = leased.untracked {
                let why = text::clean(&why, text::unicode());
                warn!("sublet: a merge cannot end this lease now, only idle time can: {why}");
            }
            if let (Some(asked), Ok(Some(cap))) = (max, store.max_of(&leased.lease))
                && cap < asked
            {
                warn!(
                    "sublet: this folder's max is {}, not {}. `--max` can only lower the max of \
                     its disk.",
                    text::bytes(cap),
                    text::bytes(asked)
                );
            }
            if env::var_os("SUBLET_HOME").is_some_and(|v| !v.is_empty()) {
                warn!("sublet: scheduled cleanup skips SUBLET_HOME; run `sublet reap` yourself");
            } else if !service::is_installed() {
                warn!("sublet: nothing is deleted until you run `sublet service install`");
            }
            if let (Some(size), Some(max)) = (leased.size, leased.max) {
                let (shown, cap) = (text::bytes(size), text::bytes(max));
                // A bare `cargo clean` cleans ./target, not this folder.
                let clean = format!(
                    "Delete old files in it now. For a cargo target folder, run `cargo clean \
                     --target-dir {}`.",
                    text::shell(&path.to_string_lossy())
                );
                let clean = text::clean(&clean, text::unicode());
                if size >= max {
                    warn!(
                        "sublet: this folder uses {shown}, over its max of {cap}. Cleanup deletes \
                         it once it is unused for 15m. {clean}"
                    );
                } else if size.saturating_mul(10) >= max.saturating_mul(8) {
                    warn!(
                        "sublet: this folder uses {shown} of its {cap} max. Cleanup deletes it \
                         once it is over the max and unused for 15m. {clean}"
                    );
                }
            }
            // Agents read this line, so print the exact path.
            let mut line = path.into_os_string().into_encoded_bytes();
            line.push(b'\n');
            io::stdout().write_all(&line)?;
            Ok(())
        }
        Commands::List => list(&Store::open()?),
        Commands::Release {
            id,
            name,
            run: true,
        } => {
            let store = Store::open()?;
            let which = match (id, name) {
                (Some(ticket), _) => stop::Which::Ticket(ticket),
                (None, name) => stop::Which::Name {
                    project: store.project_of(&current_dir()?)?.0,
                    name: name.unwrap_or_else(|| "default".into()),
                },
            };
            let unicode = text::unicode();
            for line in stop::release(store.root(), &which)? {
                say!("{}", text::clean(&line, unicode));
            }
            Ok(())
        }
        Commands::Runs => runview::list(Store::open()?.root()),
        Commands::Release { id, name, .. } => {
            let store = Store::open()?;
            let id = match (id, name) {
                (Some(id), _) => id,
                (None, name) => {
                    store.find(&current_dir()?, name.as_deref().unwrap_or("default"))?
                }
            };
            let result = store.release(&id)?;
            let unicode = text::unicode();
            say!("{}", text::clean(&result.describe(&id), unicode));
            Ok(())
        }
        Commands::Reap {
            dry_run: true,
            explain,
        } => match Store::open_existing()? {
            Some(store) => preview(&store, explain),
            None => {
                say!("No leases.");
                Ok(())
            }
        },
        // Nobody waits for scheduled cleanup, so it may measure longer.
        Commands::Reap { .. } => reap(&Store::open()?.for_reap(service::is_scheduled_run())),
        Commands::Terminate { idle, dry_run } => match Store::open_existing()? {
            Some(store) if dry_run => preview(&store.cap_idle(idle), false),
            Some(store) => reap(&store.cap_idle(idle)),
            None => {
                say!("No leases.");
                Ok(())
            }
        },
        Commands::Top => ui::run(Store::open()?),
        Commands::Instructions { skill } => {
            let text = if skill {
                setup::skill()
            } else {
                setup::RULE.into()
            };
            io::stdout().write_all(text.as_bytes())?;
            Ok(())
        }
        Commands::Setup {
            file,
            yes,
            remove,
            update,
        } => {
            let job = match (remove, update) {
                (true, _) => setup::Job::Remove,
                (false, true) => setup::Job::Update,
                (false, false) => setup::Job::Add,
            };
            setup::run(file, yes, job)
        }
        Commands::Space(command) => space_command(&Store::open()?, command),
        Commands::Host { command } => {
            let store = Store::open()?;
            if let Some(HostCommand::Set {
                cpu,
                memory,
                max_cpu,
                max_memory,
                default_cpu,
                default_memory,
            }) = command
            {
                let change = host::Change {
                    cpu,
                    memory,
                    max_cpu,
                    max_memory,
                    default_cpu,
                    default_memory,
                };
                for line in host::too_big(&change, host::machine()?) {
                    warn!("sublet: {line}");
                }
                host::set(store.root(), change)?;
            }
            host::show(store.root())
        }
        Commands::Service(ServiceCommand::Install) => service::install(Store::open()?.root()),
        Commands::Service(ServiceCommand::Status) => service::status(),
        Commands::Notify(command) => {
            let store = Store::open()?;
            match command {
                NotifyCommand::Ntfy {
                    server,
                    topic,
                    token_stdin,
                    names,
                } => notify::ntfy(&store, server, topic, token_stdin, names),
                NotifyCommand::Off => notify::off(&store),
                NotifyCommand::Status => notify::status(&store),
                NotifyCommand::Test => notify::test(&store),
            }
        }
        Commands::Service(ServiceCommand::Uninstall) => service::uninstall(),
        Commands::Run(_) => unreachable!("handled in main"),
    }
}

fn space_command(store: &Store, command: SpaceCommand) -> Result<()> {
    let unicode = text::unicode();
    match command {
        SpaceCommand::Add {
            path,
            name,
            limit,
            priority,
            max,
            min_free,
        } => {
            let add = || {
                let position = priority.map(usize::from);
                space::add_with(store, &path, name.clone(), limit, position, max, min_free)
            };
            let space = match add() {
                Err(e) if access::any_denied(&e) => {
                    let folder = path
                        .parent()
                        .filter(|_| path.is_absolute())
                        .unwrap_or(&path);
                    let shown = text::clean(&folder.display().to_string(), unicode);
                    if !access::request(&shown, folder)? {
                        let denied = access::Denied {
                            path: folder.to_path_buf(),
                        };
                        return Err(e.context(denied));
                    }
                    add()?
                }
                result => result?,
            };
            let path = text::clean(&space.path.display().to_string(), unicode);
            say!("Added {} at {path}.", space.name);
            say!("`sublet space list` shows the order in which spaces are tried.");
            say!("A sandboxed agent needs write access to it.");
            Ok(())
        }
        SpaceCommand::List => space::list(store),
        SpaceCommand::Set {
            name,
            limit,
            priority,
            max,
            min_free,
        } => {
            let change = space::Change {
                limit,
                priority: priority.map(usize::from),
                max,
                min_free,
            };
            space::set(store, &name, change)?;
            space::list(store)
        }
        SpaceCommand::Rename { name, new_name } => {
            space::rename(store, &name, &new_name)?;
            say!("Renamed {name} to {new_name}.");
            Ok(())
        }
        SpaceCommand::Remove { name, forget } => {
            match space::remove(store, &name, forget)? {
                0 => say!("Removed {name}."),
                1 => say!("Removed {name}. A folder on it is no longer managed."),
                count => say!("Removed {name}. {count} folders on it are no longer managed."),
            }
            Ok(())
        }
    }
}

/// What a folder has, and when it was measured if that was not now.
type Found = (Scan, Option<u64>);

fn list(store: &Store) -> Result<()> {
    let unicode = text::unicode();
    let (leases, bad) = store.list()?;
    let now = scan::now();
    // Each disk is waited for only once.
    let away: HashMap<_, _> = store
        .spaces()?
        .into_iter()
        .filter_map(|space| Some((space.check().err()?, space.id)))
        .map(|(error, id)| (Some(id), format!("{error:#}")))
        .collect();
    let away = std::sync::Mutex::new(away);
    let mut out = io::stdout().lock();
    if leases.is_empty() {
        writeln!(out, "No leases. Create one with `sublet lease --idle 1d`.")?;
    }
    let saved = scans::load(store.root());
    let measure = |lease: &Lease| {
        let reason = away.lock().unwrap().get(&lease.space).cloned();
        let scan = match reason {
            Some(reason) => return Err(anyhow!("{reason}")),
            None => store.scan_for_list(lease, &saved, now),
        };
        // A walk that ran out of time had a disk that answered.
        if scan.as_ref().is_err_and(|e| !scan::is_too_slow(e))
            && let Err(e) = store.verify(lease)
        {
            away.lock()
                .unwrap()
                .entry(lease.space.clone())
                .or_insert_with(|| format!("{e:#}"));
        }
        scan
    };
    let print = |out: &mut io::StdoutLock, lease: &Lease, scan: Result<Found>| -> io::Result<()> {
        let project = text::clean(&lease.project.display().to_string(), unicode);
        let name = text::clean(&lease.name, unicode);
        writeln!(out, "{}", lease.id)?;
        let gone = match lease.is_orphan() {
            true => " (missing, deleted 1h after last use)",
            false => "",
        };
        writeln!(out, "  project    {project}{gone}")?;
        writeln!(out, "  name       {name}")?;
        match store.path(lease) {
            Ok(path) => {
                let path = path.display().to_string();
                writeln!(out, "  path       {}", text::clean(&path, unicode))?;
            }
            Err(e) => warn!("sublet: {}", text::clean(&format!("{e:#}"), unicode)),
        }
        if let Ok(Some(space)) = store.space(lease) {
            writeln!(out, "  space      {}", space.name)?;
        }
        writeln!(out, "  lifespan   {}", duration::format(lease.idle))?;
        if let Some(note) = lease.merge_note() {
            writeln!(out, "  or until   {}", text::clean(&note, unicode))?;
        }
        let max = store.max_of(lease).ok().flatten();
        writeln!(
            out,
            "  max        {}",
            max.map_or("none".into(), text::bytes)
        )?;
        let agent = lease.agent.as_deref().unwrap_or("-");
        writeln!(out, "  agent      {agent}")?;
        match scan {
            Ok((scan, walked)) => {
                let ago = now.saturating_sub(lease.last_used(&scan, now));
                let over = match max.is_some_and(|max| scan.bytes > max) {
                    true => ", over its max",
                    false => "",
                };
                let old = walked.map_or(String::new(), |at| {
                    let ago = duration::format(now.saturating_sub(at));
                    format!(", measured {ago} ago")
                });
                writeln!(out, "  size       {}{over}{old}", text::bytes(scan.bytes))?;
                writeln!(out, "  last used  {} ago", duration::format(ago))
            }
            Err(e) => writeln!(
                out,
                "  error      {}",
                text::clean(&format!("{e:#}"), unicode)
            ),
        }
    };
    // Folders are measured together, and printed in order as they finish.
    let mut ready: Vec<Option<Result<Found>>> = leases.iter().map(|_| None).collect();
    let mut printed = 0;
    let mut written = Ok(());
    run::each(&leases, run::MEASURERS, measure, |index, scan| {
        ready[index] = Some(scan);
        while let Some(scan) = ready.get_mut(printed).and_then(Option::take) {
            written = print(&mut out, &leases[printed], scan);
            printed += 1;
            if written.is_err() {
                return false;
            }
        }
        true
    });
    written?;
    for (name, error) in bad {
        warn!(
            "sublet: {}",
            text::clean(&format!("{name}: {error:#}"), unicode)
        );
    }
    // Runs come after the folders, which matter more here.
    match runview::read(store.root()) {
        Ok((runs, bad)) => {
            if !runs.is_empty() {
                writeln!(out, "\nRuns")?;
                runview::print(&mut out, &runs, now, unicode)?;
            }
            for (name, error) in bad {
                warn!(
                    "sublet: {}",
                    text::clean(&format!("{name}: {error:#}"), unicode)
                );
            }
        }
        Err(e) => warn!(
            "sublet: could not list runs: {}",
            text::clean(&format!("{e:#}"), unicode)
        ),
    }
    Ok(())
}

/// Prints a line. Cleanup must not stop when nobody reads the output.
fn log(line: &str) {
    let _ = writeln!(io::stdout(), "{}", text::clean(line, text::unicode()));
}

fn describe(deleted: &Deleted) -> String {
    format!(
        "{} ({}, {}, {})",
        deleted.path.display(),
        deleted.lease.label(),
        text::bytes(deleted.bytes),
        deleted.reason.label()
    )
}

fn preview(store: &Store, explain: bool) -> Result<()> {
    let mut problems = false;
    store.reap(true, &mut merge::GitHub::new(), |outcome| {
        let line = match outcome {
            Outcome::WouldDelete(deleted) => format!("would delete {}", describe(&deleted)),
            Outcome::WouldForget { path, .. } => {
                format!("would forget {}, which is already gone", path.display())
            }
            Outcome::Merged { lease, .. } => match lease.merge_note() {
                Some(note) => format!("would mark {} as merged: {note}", lease.id),
                None => return,
            },
            Outcome::Kept { what, reason } => {
                problems = true;
                format!("would keep {what}: {reason}")
            }
            Outcome::Busy { what, reason } => format!("would keep {what}: {reason}"),
            Outcome::Fresh { what, reason } if explain => format!("would keep {what}: {reason}"),
            Outcome::TookBack { run, .. } => format!("would take back {}", run.describe()),
            Outcome::Unchecked(reason) => format!("could not check for merges: {reason}"),
            Outcome::Unavailable(reason) => reason,
            Outcome::LowSpace(reason) => reason,
            Outcome::Fresh { .. }
            | Outcome::Deleted(_)
            | Outcome::Emptied { .. }
            | Outcome::Forgotten { .. }
            | Outcome::Trashed { .. } => return,
        };
        log(&line);
    })?;
    ensure!(!problems, "some folders could not be checked");
    Ok(())
}

/// How long scheduled cleanup spends walking new folders for the dashboard.
const WARM_BUDGET: Duration = Duration::from_secs(120);

fn reap(store: &Store) -> Result<()> {
    let scheduled = service::is_scheduled_run();
    if scheduled {
        service::rotate_log(store.root());
    }
    let mut problems = false;
    let mut unchecked = None;
    let mut unavailable = Vec::new();
    let mut kept = Vec::new();
    let mut gone = Vec::new();
    let mut low_space = Vec::new();
    // Spaces already away at the last run, which are not logged again.
    let away_before = if scheduled {
        service::last_unavailable(store.root())
    } else {
        Vec::new()
    };
    let result = store.reap(false, &mut merge::GitHub::new(), |outcome| {
        let line = match outcome {
            Outcome::Deleted(deleted) => {
                let line = format!("deleted {}", describe(&deleted));
                gone.push(deleted);
                line
            }
            Outcome::Forgotten { path, lease } => format!(
                "forgot {} ({}), which was already gone",
                path.display(),
                lease.label()
            ),
            Outcome::Trashed { deleted, reason } => {
                problems = true;
                let path = deleted.path.display().to_string();
                gone.push(deleted);
                format!("moved {path} to the trash, but {reason}")
            }
            Outcome::Merged { lease, .. } => match lease.merge_note() {
                Some(note) => format!("{}: {note}", lease.id),
                None => return,
            },
            Outcome::Kept { what, reason } => {
                problems = true;
                let item = format!("{what}: {reason}");
                let line = format!("kept {item}");
                kept.push(item);
                line
            }
            Outcome::Busy { what, reason } => format!("kept {what}: {reason}"),
            Outcome::TookBack { run, .. } => format!("took back {}", run.describe()),
            Outcome::Unchecked(reason) => {
                let line = format!("could not check for merges: {reason}");
                unchecked = Some(reason);
                line
            }
            // A disk that is often away should not fill the log, so a
            // scheduled run logs it only when it was not away before.
            Outcome::Unavailable(reason) => {
                unavailable.push(reason.clone());
                if scheduled && away_before.contains(&reason) {
                    return;
                }
                format!("skipped folders: {reason}")
            }
            Outcome::Emptied { path } => format!("emptied {} from the trash", path.display()),
            Outcome::LowSpace(reason) => {
                let line = format!("low on space: {reason}");
                low_space.push(reason);
                line
            }
            Outcome::Fresh { .. } | Outcome::WouldDelete(_) | Outcome::WouldForget { .. } => return,
        };
        log(&format!("{} {line}", clock::format(scan::now())));
    });
    notify::deleted(store, &gone);
    // A scheduled run can last longer than the 15 minutes until the next one,
    // which then leaves the work and the record of the last run to it.
    if scheduled
        && result
            .as_ref()
            .is_err_and(|e| e.to_string() == store::REAP_BUSY)
    {
        log(&format!(
            "{} skipped: the last run has not finished",
            clock::format(scan::now())
        ));
        return Ok(());
    }
    if scheduled {
        // Failed merge checks do not fail the run, but they are a problem
        // for `sublet service status` to show.
        let run = service::Run {
            ok: result.is_ok() && !problems && unchecked.is_none(),
            deleted: gone.len(),
            unchecked,
            unavailable,
            kept,
            low_space,
        };
        service::record_run(store.root(), run);
        // New folders get a size for the dashboard to show when it opens.
        // Only a head start is lost if this fails.
        let _ = scans::warm(store, WARM_BUDGET, Duration::from_secs(2));
    }
    result?;
    ensure!(!problems, "some folders could not be checked");
    Ok(())
}
