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

mod brand;
mod duration;
mod procs;
mod scan;
mod service;
mod setup;
mod store;
mod text;
mod ui;

use anyhow::{Result, ensure};
use clap::{Parser, Subcommand};
use std::{
    env,
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};
use store::{Outcome, Store};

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
        /// What the folder is for
        #[arg(long, default_value = "default")]
        name: String,
    },
    /// List leases
    List,
    /// Delete a leased folder now
    Release { id: String },
    /// Delete idle folders
    Reap {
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
    },
    /// Manage scheduled cleanup
    #[command(subcommand)]
    Service(ServiceCommand),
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

fn main() -> ExitCode {
    store::raise_file_limit();
    match run(Cli::parse().command) {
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
    match command {
        Commands::Lease { idle, name } => {
            let (_, path) = Store::open()?.lease(&env::current_dir()?, &name, idle)?;
            if !service::is_installed() {
                warn!("sublet: nothing is deleted until you run `sublet service install`");
            }
            // Agents read this line, so print the exact path.
            let mut line = path.into_os_string().into_encoded_bytes();
            line.push(b'\n');
            io::stdout().write_all(&line)?;
            Ok(())
        }
        Commands::List => list(&Store::open()?),
        Commands::Release { id } => {
            let bytes = Store::open()?.release(&id)?;
            say!("Released {id} ({})", text::bytes(bytes));
            Ok(())
        }
        Commands::Reap { dry_run } => reap(&Store::open()?, dry_run),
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
        Commands::Setup { file, yes, remove } => setup::run(file, yes, remove),
        Commands::Service(ServiceCommand::Install) => service::install(Store::open()?.root()),
        Commands::Service(ServiceCommand::Status) => service::status(),
        Commands::Service(ServiceCommand::Uninstall) => service::uninstall(),
    }
}

fn list(store: &Store) -> Result<()> {
    let unicode = text::unicode();
    let (leases, bad) = store.list()?;
    let now = scan::now();
    let mut out = io::stdout().lock();
    if leases.is_empty() {
        writeln!(out, "No leases. Create one with `sublet lease --idle 2d`.")?;
    }
    for lease in leases {
        let project = text::clean(&lease.project.display().to_string(), unicode);
        let name = text::clean(&lease.name, unicode);
        writeln!(out, "{}", lease.id)?;
        writeln!(out, "  project    {project}")?;
        writeln!(out, "  name       {name}")?;
        let path = store.path(&lease).display().to_string();
        writeln!(out, "  path       {}", text::clean(&path, unicode))?;
        writeln!(out, "  lifespan   {}", duration::format(lease.idle))?;
        match store.scan(&lease, now) {
            Ok(scan) => {
                let ago = now.saturating_sub(lease.last_used(&scan, now));
                writeln!(out, "  size       {}", text::bytes(scan.bytes))?;
                writeln!(out, "  last used  {} ago", duration::format(ago))?;
            }
            Err(e) => writeln!(
                out,
                "  error      {}",
                text::clean(&format!("{e:#}"), unicode)
            )?,
        }
    }
    for (name, error) in bad {
        warn!(
            "sublet: {}",
            text::clean(&format!("{name}: {error:#}"), unicode)
        );
    }
    Ok(())
}

fn reap(store: &Store, dry_run: bool) -> Result<()> {
    let unicode = text::unicode();
    let mut problems = false;
    store.reap(dry_run, |outcome| {
        let line = match outcome {
            Outcome::Deleted { path, bytes } => {
                format!(
                    "{} deleted {} ({})",
                    scan::now(),
                    path.display(),
                    text::bytes(bytes)
                )
            }
            Outcome::WouldDelete { path, bytes } => {
                format!("would delete {} ({})", path.display(), text::bytes(bytes))
            }
            Outcome::Kept { what, reason } => {
                problems |= !reason.starts_with("in use by");
                format!("{} kept {what}: {reason}", scan::now())
            }
        };
        let line = text::clean(&line, unicode);
        // Deletion must not stop when nobody reads the output.
        let _ = writeln!(io::stdout(), "{line}");
    })?;
    ensure!(!problems, "some folders could not be checked");
    Ok(())
}
