//! Who may start: the admission checks and the order of the waitlist.
//!
//! There is no daemon, so each run decides only for itself, under
//! `runs.lock`, from the records and host numbers it read under that lock,
//! and writes only its own record. Waiters read free memory and pressure at
//! different moments, so they could not agree on a shared plan anyway.

use crate::{
    host::{self, Budget, GB, Pressure},
    runs::{Guard, Holder, Run, Runs, State},
    scan,
};
use anyhow::Result;
use std::path::Path;

/// A run this small may go ahead of the first run in line. It is the `small`
/// size, so it can delay the first run by at most a core and a gigabyte.
pub const SMALL_CPU: u32 = 1;
pub const SMALL_MEMORY: u64 = GB;
/// Once the first run in line has waited this long, nothing goes ahead of it,
/// so no run waits behind an endless stream of small ones.
const FIRST_WAIT: u64 = 10 * 60;

/// The host numbers one pass decides from.
#[derive(Debug, Clone, Copy)]
pub struct Host {
    pub budget: Budget,
    /// Free memory now, from `host::available`.
    pub avail: u64,
    pub pressure: Pressure,
    /// Cores that nothing on the Mac uses now.
    pub spare: u32,
}

impl Host {
    /// Reads the settings and the Mac. Called under `runs.lock`, so that the
    /// numbers are as fresh as the records.
    pub fn read(root: &Path) -> Result<Self> {
        let machine = host::machine()?;
        let budget = host::load(root)?.budget(machine);
        Ok(Self {
            spare: host::spare_cores(machine),
            budget,
            avail: host::available()?,
            pressure: host::pressure()?,
        })
    }

    /// Free memory that runs never count on. At warn it doubles, so runs keep
    /// starting while there is clear room, with a wider margin. A Mac with a
    /// large wired set can sit at warn for hours.
    pub fn floor(&self) -> u64 {
        match self.pressure {
            Pressure::Normal | Pressure::Critical => self.budget.floor,
            Pressure::Warn => self.budget.floor * 2,
        }
    }
}

/// The cores and memory a run asks for, cut to the maximums. A run larger
/// than the whole budget is cut to it, and so starts alone when its turn
/// comes, instead of waiting forever or failing for its size.
pub fn cut(cpu: u32, memory: u64, budget: &Budget) -> (u32, u64) {
    let cpu = cpu.clamp(1, budget.max_cpu.max(1));
    (cpu, memory.min(budget.max_memory))
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Decision {
    /// Start now with these cores. `alone` is set when it skipped the live
    /// memory check because nothing else runs.
    Start {
        cpu: u32,
        alone: Option<Short>,
    },
    Wait(Wait),
}

/// Memory a run needs, and what is free for it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Short {
    pub needs: u64,
    pub free: u64,
}

/// Why a run waits.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Wait {
    /// Memory pressure is critical, so nothing starts.
    Critical,
    /// A run with the same project and name runs, or is ahead of it. They
    /// usually share a folder, such as one `CARGO_TARGET_DIR`.
    Same,
    /// Another run is first in line.
    Turn,
    /// Too few cores are free. It needs at least half of what it asked for.
    Cores { needs: u32, free: u32 },
    /// Running runs have reserved too much of the memory budget.
    Reserved(Short),
    /// Too little memory is free, once running runs grow and the floor is
    /// kept. `warn` is set when pressure doubled the floor.
    Memory { short: Short, warn: bool },
}

impl Decision {
    /// The line for stderr, if any, without the `sublet: ` prefix. It names
    /// the size cut to the maximums, which is what the run waits for.
    pub fn message(&self, run: &Run, budget: &Budget, place: usize) -> Option<String> {
        let cores = |n: u32| match n {
            1 => "1 core".to_string(),
            n => format!("{n} cores"),
        };
        let (cpu, memory) = cut(run.cpu, run.memory, budget);
        let size = format!("{} and {}", cores(cpu), host::memory(memory));
        let at = format!("#{place} on the waitlist.");
        Some(match self {
            Decision::Start { alone: None, .. } => return None,
            Decision::Start {
                alone: Some(short), ..
            } => format!(
                "starting alone. It needs about {}, and {} is free.",
                host::memory(short.needs),
                host::memory(short.free)
            ),
            Decision::Wait(Wait::Critical) => {
                format!("waiting, because memory pressure is critical. {at}")
            }
            Decision::Wait(Wait::Same) => {
                format!("waiting for the run with the same project and name to end. {at}")
            }
            Decision::Wait(Wait::Turn) => format!("waiting for {size}. {at}"),
            Decision::Wait(Wait::Cores { needs, free }) => format!(
                "waiting for {size}. It needs at least {}, and {} free. {at}",
                cores(*needs),
                match free {
                    1 => "1 is".to_string(),
                    n => format!("{n} are"),
                }
            ),
            Decision::Wait(Wait::Reserved(short)) => format!(
                "waiting for memory. It needs about {}, and {} of the budget is left. {at}",
                host::memory(short.needs),
                host::memory(short.free)
            ),
            Decision::Wait(Wait::Memory { short, warn }) => format!(
                "waiting for memory{}. It needs about {}, and {} is free once running runs grow. {at}",
                if *warn {
                    ", because memory pressure is high"
                } else {
                    ""
                },
                host::memory(short.needs),
                host::memory(short.free)
            ),
        })
    }
}

/// Whether a run with the same project and name runs, or waits ahead of it.
fn behind_same(me: &Run, runs: &[Run]) -> bool {
    runs.iter().any(|other| {
        other.ticket != me.ticket
            && other.id == me.id
            && match other.state {
                State::Running => true,
                State::Waiting => other.seq < me.seq,
                State::Kept => false,
            }
    })
}

/// The first run in line: the waiting run with the lowest number. A run that
/// waits only for its project and name does not count, or it would hold up
/// every other run behind one that cannot start anyway.
pub fn first(runs: &[Run]) -> Option<&Run> {
    runs.iter()
        .filter(|run| run.state == State::Waiting && !behind_same(run, runs))
        .min_by_key(|run| run.seq)
}

/// A waiting run's place, from 1. Kept places count nothing.
pub fn place(me: &Run, runs: &[Run]) -> usize {
    let ahead = runs.iter().filter(|other| {
        other.ticket != me.ticket && other.state == State::Waiting && other.seq < me.seq
    });
    ahead.count() + 1
}

/// What one running run holds.
struct Held {
    cpu: u32,
    /// The part of `cpu` that it does not use, because it is idle.
    unused: u32,
    estimate: u64,
    live: u64,
}

/// Decides whether the waiting run `me` may start now. `runs` is every run
/// read under `runs.lock`, and `bad` the number of records that cannot be
/// read whose lock is held. Those count at the default size, so a bad file
/// cannot let in more than the Mac can take.
pub fn decide(me: &Run, runs: &[Run], bad: usize, host: &Host, now: u64) -> Decision {
    let budget = &host.budget;
    // Settings may have changed since it joined.
    let (cpu, memory) = cut(me.cpu, me.memory, budget);
    if host.pressure == Pressure::Critical {
        return Decision::Wait(Wait::Critical);
    }
    if behind_same(me, runs) {
        return Decision::Wait(Wait::Same);
    }
    let first = first(runs).filter(|first| first.ticket != me.ticket);
    if let Some(first) = first {
        // A time in the future, after the clock moved back, counts as now.
        let waited = now - first.joined.min(now);
        let small = cpu <= SMALL_CPU && memory <= SMALL_MEMORY;
        if !small || waited >= FIRST_WAIT {
            return Decision::Wait(Wait::Turn);
        }
    }
    let running = runs
        .iter()
        .filter(|run| run.ticket != me.ticket && run.state == State::Running)
        .map(|run| Held {
            cpu: run.granted.unwrap_or(run.cpu),
            unused: run.granted.unwrap_or(run.cpu) - run.cores(now),
            estimate: run.memory,
            live: run.live.unwrap_or(0),
        });
    let unreadable = (0..bad).map(|_| Held {
        cpu: budget.default_cpu,
        unused: 0,
        estimate: budget.default_memory,
        live: 0,
    });
    // Records come from other processes, so sums saturate instead of
    // overflowing on a damaged one.
    let held: Vec<_> = running.chain(unreadable).collect();
    // Cores. Free cores below 0, after the budget was lowered, count as 0. A
    // build with fewer jobs finishes later, but it starts now, which usually
    // beats waiting for all of them.
    let granted = match budget.cpu {
        None => cpu,
        Some(total) => {
            let used = held.iter().fold(0u32, |sum, h| sum.saturating_add(h.cpu));
            // A run can look idle while a container or a server works for it,
            // so its cores are free only as far as the Mac has idle ones.
            let unused = held
                .iter()
                .fold(0u32, |sum, h| sum.saturating_add(h.unused));
            let free = total.saturating_sub(used - unused.min(host.spare).min(used));
            let needs = cpu.div_ceil(2).max(1);
            if free < needs {
                return Decision::Wait(Wait::Cores { needs, free });
            }
            cpu.min(free)
        }
    };
    // Reserved memory. A run that grew past its estimate counts at its real
    // size.
    if let Some(total) = budget.memory {
        let reserved = held.iter().map(|h| h.estimate.max(h.live));
        let reserved = reserved.fold(0u64, u64::saturating_add);
        if reserved.saturating_add(memory) > total {
            let free = total.saturating_sub(reserved);
            return Decision::Wait(Wait::Reserved(Short {
                needs: memory,
                free,
            }));
        }
    }
    // Live memory: free memory, less what running runs are still expected to
    // grow into, less the floor. Memory that other apps hold is already
    // missing from free memory, so it counts without being modelled.
    let growth = held.iter().map(|h| h.estimate.saturating_sub(h.live));
    let growth = growth.fold(0u64, u64::saturating_add);
    let free = host
        .avail
        .saturating_sub(growth)
        .saturating_sub(host.floor());
    let short = Short {
        needs: memory,
        free,
    };
    if free >= memory {
        return Decision::Start {
            cpu: granted,
            alone: None,
        };
    }
    // With nothing else running, the first run in line starts anyway.
    // Otherwise a run that needs more than is free would wait forever, and
    // after 10 minutes so would every run behind it.
    if held.is_empty() && first.is_none() {
        return Decision::Start {
            cpu: granted,
            alone: Some(short),
        };
    }
    Decision::Wait(Wait::Memory {
        short,
        warn: host.pressure == Pressure::Warn,
    })
}

/// Leaves out waiting runs whose `sublet` process is stopped, such as by
/// Ctrl-Z. One holds its lock but makes no passes, so as first in line it
/// would hold up every run behind it. Like a kept place, it holds up nobody,
/// and it keeps its number for when it goes on.
fn skip_stopped(all: &mut Vec<Run>, me: &Run) {
    all.retain(|run| {
        run.ticket == me.ticket || run.state != State::Waiting || !run.sublet.is_stopped()
    });
}

/// Only the run's own `sublet` process measures it, so once that process is
/// gone or stopped, what it wrote last may be old.
fn forget_old_idle(all: &mut [Run]) {
    for run in all.iter_mut().filter(|run| run.idle_since.is_some()) {
        if !run.sublet.is_alive() || run.sublet.is_stopped() {
            run.idle_since = None;
        }
    }
}

/// What one pass decided, the run's place when it decided, and the budget
/// it decided from.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pass {
    pub decision: Decision,
    pub place: usize,
    pub budget: Budget,
}

impl Pass {
    /// The line for stderr, if any.
    pub fn message(&self, run: &Run) -> Option<String> {
        self.decision.message(run, &self.budget, self.place)
    }
}

/// One admission pass for a waiting run, under `lock`, which it holds for as
/// long as it takes to tidy and read the records, read the host, decide, and
/// mark the run as running when it may start. It never takes the store's
/// lock. None means the run was taken off the waitlist.
pub fn pass(
    runs: &Runs,
    lock: Guard,
    holder: &Holder,
    run: &mut Run,
    read: impl FnOnce() -> Result<Host>,
) -> Result<Option<Pass>> {
    holder.touch();
    let now = scan::now();
    let taken = runs.tidy(&lock, now, false)?;
    runs.log_taken(&taken, now);
    let (mut all, bad) = runs.list()?;
    if !all.iter().any(|other| other.ticket == run.ticket) {
        return Ok(None);
    }
    skip_stopped(&mut all, run);
    forget_old_idle(&mut all);
    let bad = runs.count_held(&lock, &bad);
    let host = read()?;
    let decision = decide(run, &all, bad, &host, now);
    let place = place(run, &all);
    if let Decision::Start { cpu, .. } = decision {
        let mut started = run.clone();
        started.state = State::Running;
        started.granted = Some(cpu);
        started.started = Some(now);
        // It asked for its cores, which later sizes learn from, but it is
        // granted no more memory than one run may reserve.
        started.memory = cut(run.cpu, run.memory, &host.budget).1;
        holder.save(&started)?;
        *run = started;
    }
    drop(lock);
    Ok(Some(Pass {
        decision,
        place,
        budget: host.budget,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        host::{Machine, Settings},
        procs::Proc,
        runs::{self, Ask, Source, hash_args, next_seq},
    };
    use std::{
        env, fs,
        io::Write,
        path::PathBuf,
        process::{Command, Stdio},
        slice, thread,
        time::{Duration, Instant},
    };

    const MAC_16: Machine = Machine {
        cores: 16,
        memory: 64 * GB,
    };
    const MAC_18: Machine = Machine {
        cores: 18,
        memory: 128 * GB,
    };
    const NOW: u64 = 1_000_000;

    /// An idle run leaves all but one of its cores to others, and memory that
    /// a run uses already is not counted a second time.
    #[test]
    fn an_idle_run_holds_one_core() {
        let host = host(MAC_16, 60 * GB, Pressure::Normal);
        let me = run("b", "cargo", 2, 8, GB);
        let mut hung = run("a", "cargo", 1, 14, 8 * GB);
        hung.state = State::Running;
        hung.granted = Some(14);
        hung.started = Some(NOW - 1000);
        let decide = |hung: &Run| decide(&me, &[hung.clone(), me.clone()], 0, &host, NOW);
        assert!(matches!(decide(&hung), Decision::Wait(Wait::Cores { .. })));
        hung.idle_since = Some(NOW - runs::IDLE + 1);
        assert!(matches!(decide(&hung), Decision::Wait(Wait::Cores { .. })));
        hung.idle_since = Some(NOW - runs::IDLE);
        assert!(matches!(decide(&hung), Decision::Start { cpu: 8, .. }));
        // The Mac is busy, perhaps with a container that works for it.
        let busy = Host { spare: 3, ..host };
        let all = [hung.clone(), me.clone()];
        let decision = super::decide(&me, &all, 0, &busy, NOW);
        assert!(matches!(decision, Decision::Wait(Wait::Cores { .. })));
        // A clock that moved back.
        hung.idle_since = Some(NOW + 1000);
        assert!(matches!(decide(&hung), Decision::Wait(Wait::Cores { .. })));
        // The `sublet` that measured it is gone.
        hung.idle_since = Some(1);
        hung.sublet = Proc { pid: 1, start: 1 };
        let mut all = [hung];
        forget_old_idle(&mut all);
        assert_eq!(all[0].idle_since, None);
    }

    fn host(machine: Machine, avail: u64, pressure: Pressure) -> Host {
        Host {
            budget: Settings::default().budget(machine),
            avail,
            pressure,
            spare: machine.cores,
        }
    }

    /// A run of `project` and `name`, waiting as number `seq`.
    fn run(project: &str, name: &str, seq: u64, cpu: u32, memory: u64) -> Run {
        let ask = Ask {
            project: PathBuf::from("/p").join(project),
            name: name.into(),
            program: "cargo".into(),
            args: hash_args(&["cargo", "test"]),
            agent: None,
            cpu,
            memory,
            source: Source::Flags,
        };
        let mut run = Run::new(ask, seq, NOW).unwrap();
        run.ticket = format!("{seq:016x}");
        run
    }

    fn running(mut run: Run, granted: u32, live: Option<u64>) -> Run {
        run.state = State::Running;
        run.granted = Some(granted);
        run.started = Some(NOW);
        run.live = live;
        run
    }

    fn start(cpu: u32) -> Decision {
        Decision::Start { cpu, alone: None }
    }

    #[test]
    fn a_run_starts_when_everything_fits() {
        let host = host(MAC_16, 40 * GB, Pressure::Normal);
        let a = run("a", "cargo", 1, 6, 9 * GB);
        assert_eq!(decide(&a, slice::from_ref(&a), 0, &host, NOW), start(6));
        // The worked example: B starts beside A, which is at 3 GB.
        let a = running(a, 6, Some(3 * GB));
        let b = run("b", "cargo", 2, 6, 9 * GB);
        let runs = [a.clone(), b.clone()];
        assert_eq!(decide(&b, &runs, 0, &host, NOW), start(6));
        assert_eq!(
            decide(&b, &runs, 0, &host, NOW).message(&b, &host.budget, 1),
            None
        );
    }

    #[test]
    fn cores_shrink_to_what_is_free() {
        let host = host(MAC_16, 40 * GB, Pressure::Normal);
        // 14 cores: 10 held leaves 4 for a run that asks for 6.
        let a = running(run("a", "cargo", 1, 10, GB), 10, None);
        let b = run("b", "cargo", 2, 6, GB);
        assert_eq!(decide(&b, &[a.clone(), b.clone()], 0, &host, NOW), start(4));
        // 12 held leaves 2, under half of 6.
        let a = running(run("a", "cargo", 1, 12, GB), 12, None);
        let decision = decide(&b, &[a.clone(), b.clone()], 0, &host, NOW);
        assert_eq!(decision, Decision::Wait(Wait::Cores { needs: 3, free: 2 }));
        let message = decision.message(&b, &host.budget, 1).unwrap();
        assert_eq!(
            message,
            "waiting for 6 cores and 1 GB. It needs at least 3 cores, and 2 are free. #1 on the waitlist."
        );
        // A lowered budget leaves less than nothing, which counts as none.
        let mut low = host;
        low.budget.cpu = Some(8);
        low.budget.max_cpu = 8;
        let one = run("b", "cargo", 2, 1, GB);
        let decision = decide(&one, &[a, one.clone()], 0, &low, NOW);
        assert_eq!(decision, Decision::Wait(Wait::Cores { needs: 1, free: 0 }));
        // With no core budget, a run gets what it asks for.
        low.budget.cpu = None;
        let big = running(run("a", "cargo", 1, 14, GB), 14, None);
        assert_eq!(decide(&b, &[big, b.clone()], 0, &low, NOW), start(6));
    }

    #[test]
    fn reserved_memory_has_a_budget() {
        let host = host(MAC_16, 60 * GB, Pressure::Normal);
        let a = running(run("a", "cargo", 1, 2, 30 * GB), 2, Some(10 * GB));
        let b = run("b", "cargo", 2, 2, 20 * GB);
        let decision = decide(&b, &[a.clone(), b.clone()], 0, &host, NOW);
        let short = Short {
            needs: 20 * GB,
            free: 18 * GB,
        };
        assert_eq!(decision, Decision::Wait(Wait::Reserved(short)));
        // A run that grew past its estimate counts at its real size.
        let small = run("b", "cargo", 2, 2, 8 * GB);
        let grown = running(run("a", "cargo", 1, 2, 30 * GB), 2, Some(41 * GB));
        let decision = decide(&small, &[grown, small.clone()], 0, &host, NOW);
        assert!(matches!(decision, Decision::Wait(Wait::Reserved(_))));
        // With no memory budget, only live memory counts.
        let mut off = host;
        off.budget.memory = None;
        assert_eq!(decide(&b, &[a, b.clone()], 0, &off, NOW), start(2));
    }

    #[test]
    fn live_memory_leaves_room_for_growth_and_the_floor() {
        // 14 GB free, a running run still expected to grow by 5 GB, and a
        // 3.2 GB floor leave 5.8 GB, less than 9.
        let host = host(MAC_16, 14 * GB, Pressure::Normal);
        let a = running(run("a", "cargo", 1, 6, 9 * GB), 6, Some(4 * GB));
        let d = run("d", "cargo", 2, 6, 9 * GB);
        let decision = decide(&d, &[a.clone(), d.clone()], 0, &host, NOW);
        let Decision::Wait(Wait::Memory { short, warn }) = decision else {
            panic!("{decision:?}");
        };
        assert!(!warn);
        assert_eq!(host::memory(short.free), "5.8 GB");
        assert_eq!(
            decision.message(&d, &host.budget, 1).unwrap(),
            "waiting for memory. It needs about 9 GB, and 5.8 GB is free once running runs grow. #1 on the waitlist."
        );
        // With room for it, it starts.
        let roomy = Host {
            avail: 18 * GB,
            ..host
        };
        assert_eq!(decide(&d, &[a, d.clone()], 0, &roomy, NOW), start(6));
    }

    #[test]
    fn pressure_raises_the_floor_or_stops_runs() {
        // Warn: 20 GB free less twice the 6.4 GB floor is under 9 GB.
        let warn = host(MAC_18, 20 * GB, Pressure::Warn);
        let a = running(run("a", "cargo", 1, 2, GB), 2, Some(GB));
        let b = run("b", "cargo", 2, 6, 9 * GB);
        let runs = [a.clone(), b.clone()];
        let decision = decide(&b, &runs, 0, &warn, NOW);
        assert!(
            matches!(decision, Decision::Wait(Wait::Memory { warn: true, .. })),
            "{decision:?}"
        );
        let message = decision.message(&b, &warn.budget, 1).unwrap();
        assert!(message.contains("memory pressure is high"), "{message}");
        assert!(message.contains("7.2 GB is free"), "{message}");
        // At normal pressure the single floor leaves 13.6 GB.
        let normal = Host {
            pressure: Pressure::Normal,
            ..warn
        };
        assert_eq!(decide(&b, &runs, 0, &normal, NOW), start(6));
        // Critical stops every run, even one that would start alone.
        let critical = Host {
            pressure: Pressure::Critical,
            ..warn
        };
        let decision = decide(&b, &runs, 0, &critical, NOW);
        assert_eq!(decision, Decision::Wait(Wait::Critical));
        let alone = run("b", "cargo", 1, 1, GB);
        let decision = decide(&alone, slice::from_ref(&alone), 0, &critical, NOW);
        assert_eq!(decision, Decision::Wait(Wait::Critical));
        let message = decision.message(&alone, &critical.budget, 1).unwrap();
        assert!(message.contains("critical"));
    }

    #[test]
    fn the_first_run_starts_alone_when_nothing_runs() {
        // 22 GB free above the floor, and it needs 40.
        let host = host(MAC_16, 22 * GB + host::floor(MAC_16), Pressure::Normal);
        let a = run("a", "cargo", 1, 6, 40 * GB);
        let b = run("b", "cargo", 2, 1, GB);
        let runs = [a.clone(), b];
        let decision = decide(&a, &runs, 0, &host, NOW);
        let short = Short {
            needs: 40 * GB,
            free: 22 * GB,
        };
        assert_eq!(
            decision,
            Decision::Start {
                cpu: 6,
                alone: Some(short)
            }
        );
        assert_eq!(
            decision.message(&a, &host.budget, 1).unwrap(),
            "starting alone. It needs about 40 GB, and 22 GB is free."
        );
        // At warn too.
        let warn = Host {
            pressure: Pressure::Warn,
            ..host
        };
        assert!(matches!(
            decide(&a, &runs, 0, &warn, NOW),
            Decision::Start { alone: Some(_), .. }
        ));
        // Not with another run running, or one whose record cannot be read.
        let other = running(run("c", "lint", 3, 1, GB), 1, Some(GB));
        let decision = decide(&a, &[a.clone(), other], 0, &host, NOW);
        assert!(matches!(decision, Decision::Wait(Wait::Memory { .. })));
        let decision = decide(&a, &runs, 1, &host, NOW);
        assert!(matches!(decision, Decision::Wait(Wait::Memory { .. })));
        // A later run does not start alone.
        let late = run("c", "cargo", 3, 1, 40 * GB);
        let decision = decide(&late, slice::from_ref(&late), 0, &host, NOW);
        assert!(matches!(decision, Decision::Start { alone: Some(_), .. }));
        let decision = decide(&late, &[a, late.clone()], 0, &host, NOW);
        assert_eq!(decision, Decision::Wait(Wait::Turn));
    }

    #[test]
    fn unreadable_records_count_at_the_default_size() {
        let host = host(MAC_16, 40 * GB, Pressure::Normal);
        let b = run("b", "cargo", 1, 6, GB);
        // 3 of them hold 12 of 14 cores at 4 cores each.
        let decision = decide(&b, slice::from_ref(&b), 3, &host, NOW);
        assert_eq!(decision, Decision::Wait(Wait::Cores { needs: 3, free: 2 }));
        assert_eq!(decide(&b, slice::from_ref(&b), 2, &host, NOW), start(6));
        // Their memory counts at the default size too: 11 of them reserve
        // 44 of 48 GB, with no core budget to stop them first.
        let mut no_cores = host;
        no_cores.budget.cpu = None;
        let big = run("b", "cargo", 1, 6, 9 * GB);
        let decision = decide(&big, slice::from_ref(&big), 11, &no_cores, NOW);
        let short = Short {
            needs: 9 * GB,
            free: 4 * GB,
        };
        assert_eq!(decision, Decision::Wait(Wait::Reserved(short)));
        // And they may still grow into all of it: 10 GB free, less 4 GB of
        // growth and the 3.2 GB floor, leaves under 4 GB.
        let tight = Host {
            avail: 10 * GB,
            ..host
        };
        let medium = run("b", "cargo", 1, 4, 4 * GB);
        let decision = decide(&medium, slice::from_ref(&medium), 1, &tight, NOW);
        assert!(
            matches!(decision, Decision::Wait(Wait::Memory { .. })),
            "{decision:?}"
        );
    }

    #[test]
    fn unmeasured_runs_count_their_whole_estimate_as_growth() {
        // Nothing is measured yet, so A may still grow into all of its 9 GB:
        // 14 GB free, less 9 GB and the 3.2 GB floor, leaves 1.8 GB.
        let host = host(MAC_16, 14 * GB, Pressure::Normal);
        let a = running(run("a", "cargo", 1, 6, 9 * GB), 6, None);
        let d = run("d", "cargo", 2, 6, 9 * GB);
        let decision = decide(&d, &[a.clone(), d.clone()], 0, &host, NOW);
        let Decision::Wait(Wait::Memory { short, .. }) = decision else {
            panic!("{decision:?}");
        };
        assert_eq!(host::memory(short.free), "1.8 GB");
        assert!(
            decision
                .message(&d, &host.budget, 1)
                .unwrap()
                .contains("1.8 GB is free once running runs grow"),
            "{decision:?}"
        );
        // With 22 GB free, 9.8 GB is left, and it starts.
        let roomy = Host {
            avail: 22 * GB,
            ..host
        };
        assert_eq!(decide(&d, &[a, d.clone()], 0, &roomy, NOW), start(6));
    }

    #[test]
    fn runs_larger_than_the_budget_are_cut_and_start_alone() {
        let host = host(MAC_16, 30 * GB, Pressure::Normal);
        assert_eq!(cut(20, 200 * GB, &host.budget), (14, 48 * GB));
        assert_eq!(cut(6, 9 * GB, &host.budget), (6, 9 * GB));
        // Uncut, it waits for its turn and then starts alone. What it waits
        // for is said cut, as it would start.
        let a = running(run("a", "lint", 1, 1, GB), 1, Some(GB));
        let big = run("b", "cargo", 2, 20, 200 * GB);
        let decision = decide(&big, &[a, big.clone()], 0, &host, NOW);
        assert!(matches!(decision, Decision::Wait(Wait::Reserved(_))));
        assert_eq!(
            Decision::Wait(Wait::Turn)
                .message(&big, &host.budget, 1)
                .unwrap(),
            "waiting for 14 cores and 48 GB. #1 on the waitlist."
        );
        let decision = decide(&big, slice::from_ref(&big), 0, &host, NOW);
        assert_eq!(
            decision,
            Decision::Start {
                cpu: 14,
                alone: Some(Short {
                    needs: 48 * GB,
                    free: 30 * GB - host::floor(MAC_16),
                })
            }
        );
    }

    #[test]
    fn runs_start_in_the_order_they_joined() {
        let host = host(MAC_16, 40 * GB, Pressure::Normal);
        let a = running(run("a", "cargo", 1, 6, 9 * GB), 6, None);
        let b = running(run("b", "cargo", 2, 6, 9 * GB), 6, None);
        let c = run("c", "cargo", 3, 6, 9 * GB);
        let d = run("d", "cargo", 4, 2, 2 * GB);
        let runs = [a, b, c.clone(), d.clone()];
        assert_eq!(first(&runs).unwrap().ticket, c.ticket);
        assert_eq!((place(&c, &runs), place(&d, &runs)), (1, 2));
        // C waits for cores, and D, which would fit, waits for C.
        let decision = decide(&c, &runs, 0, &host, NOW);
        assert!(matches!(decision, Decision::Wait(Wait::Cores { .. })));
        let decision = decide(&d, &runs, 0, &host, NOW);
        assert_eq!(decision, Decision::Wait(Wait::Turn));
        assert_eq!(
            decision.message(&d, &host.budget, 2).unwrap(),
            "waiting for 2 cores and 2 GB. #2 on the waitlist."
        );
        // Once B ends, C goes first.
        let runs = [runs[0].clone(), c.clone(), d.clone()];
        assert_eq!(decide(&c, &runs, 0, &host, NOW), start(6));
        // Kept places count nothing and hold up nobody.
        let mut kept = c.clone();
        kept.state = State::Kept;
        kept.kept = Some(NOW);
        let runs = [runs[0].clone(), kept, d.clone()];
        assert_eq!(first(&runs).unwrap().ticket, d.ticket);
        assert_eq!(place(&d, &runs), 1);
        assert_eq!(decide(&d, &runs, 0, &host, NOW), start(2));
    }

    #[test]
    fn small_runs_go_ahead_for_10_minutes() {
        let host = host(MAC_16, 40 * GB, Pressure::Normal);
        // 13 of 14 cores held, and C waits for 6.
        let a = running(run("a", "cargo", 1, 13, 9 * GB), 13, None);
        let c = run("c", "cargo", 2, 6, 9 * GB);
        let small = run("g", "lint", 3, SMALL_CPU, SMALL_MEMORY);
        let runs = [a.clone(), c.clone(), small.clone()];
        assert_eq!(decide(&small, &runs, 0, &host, NOW), start(1));
        // Only a small run, and only one that fits.
        let two = run("g", "lint", 3, 2, GB);
        let runs = [a.clone(), c.clone(), two.clone()];
        assert_eq!(
            decide(&two, &runs, 0, &host, NOW),
            Decision::Wait(Wait::Turn)
        );
        let full = running(run("a", "cargo", 1, 14, 9 * GB), 14, None);
        let runs = [full, c.clone(), small.clone()];
        let decision = decide(&small, &runs, 0, &host, NOW);
        assert!(matches!(decision, Decision::Wait(Wait::Cores { .. })));
        // A small run that goes ahead never starts alone.
        let tight = Host { avail: GB, ..host };
        let runs = [c.clone(), small.clone()];
        let decision = decide(&small, &runs, 0, &tight, NOW);
        assert!(matches!(decision, Decision::Wait(Wait::Memory { .. })));
        // After C has waited 10 minutes, nothing goes ahead of it.
        let runs = [a.clone(), c.clone(), small.clone()];
        let later = NOW + FIRST_WAIT - 1;
        assert_eq!(decide(&small, &runs, 0, &host, later), start(1));
        let later = NOW + FIRST_WAIT;
        let decision = decide(&small, &runs, 0, &host, later);
        assert_eq!(decision, Decision::Wait(Wait::Turn));
        // A join time in the future, after the clock moved back, counts as now.
        let mut ahead = c.clone();
        ahead.joined = NOW + 3600;
        let runs = [a, ahead, small.clone()];
        assert_eq!(decide(&small, &runs, 0, &host, NOW), start(1));
    }

    #[test]
    fn the_10_minutes_count_from_the_first_join() {
        let host = host(MAC_16, 40 * GB, Pressure::Normal);
        let a = running(run("a", "cargo", 1, 13, 9 * GB), 13, None);
        // C waited 9 minutes and exited 75. 30 seconds later, the same
        // command took its place back, keeping its number and join time.
        let mut c = run("c", "cargo", 2, 6, 9 * GB);
        c.joined = NOW - 9 * 60 - 30;
        let small = run("g", "lint", 3, SMALL_CPU, SMALL_MEMORY);
        let runs = [a, c, small.clone()];
        assert_eq!(decide(&small, &runs, 0, &host, NOW), start(1));
        // A minute after that, nothing goes ahead of it.
        let decision = decide(&small, &runs, 0, &host, NOW + 60);
        assert_eq!(decision, Decision::Wait(Wait::Turn));
    }

    #[test]
    fn one_run_per_project_and_name() {
        let host = host(MAC_16, 40 * GB, Pressure::Normal);
        let a = run("one", "cargo", 1, 2, GB);
        let b = run("one", "cargo", 2, 2, GB);
        let c = run("two", "cargo", 3, 2, GB);
        let runs = [a.clone(), b.clone(), c.clone()];
        assert_eq!(decide(&b, &runs, 0, &host, NOW), Decision::Wait(Wait::Same));
        assert_eq!(decide(&a, &runs, 0, &host, NOW), start(2));
        // Once A runs, B still waits, but does not count as first in line,
        // so it holds up nobody.
        let runs = [running(a.clone(), 2, None), b.clone(), c.clone()];
        let decision = decide(&b, &runs, 0, &host, NOW);
        assert_eq!(decision, Decision::Wait(Wait::Same));
        let message = decision.message(&b, &host.budget, 1).unwrap();
        assert!(message.contains("same project and name"), "{message}");
        assert_eq!(first(&runs).unwrap().ticket, c.ticket);
        assert_eq!(decide(&c, &runs, 0, &host, NOW), start(2));
        // Once A ends, B goes.
        let runs = [b.clone(), c];
        assert_eq!(decide(&b, &runs, 0, &host, NOW), start(2));
        // Another name in the same project is not held up.
        let lint = run("one", "lint", 4, 2, GB);
        let runs = [running(a, 2, None), lint.clone()];
        assert_eq!(decide(&lint, &runs, 0, &host, NOW), start(2));
    }

    #[test]
    fn a_pass_marks_the_run_running() {
        let dir = tempfile::tempdir().unwrap();
        let runs = Runs::open(dir.path()).unwrap();
        // No memory budget, so that one run may reserve the whole Mac.
        let fixed = || {
            let mut host = host(MAC_16, 200 * GB, Pressure::Normal);
            host.budget.memory = None;
            host.budget.max_memory = 64 * GB;
            Ok(host)
        };
        let join = |project: &str, cpu: u32, memory: u64| {
            let lock = runs.lock().unwrap();
            let seq = next_seq(&runs.list().unwrap().0);
            let mut run = run(project, "cargo", seq, cpu, memory);
            run.joined = scan::now();
            let holder = runs.join(&lock, &mut run).unwrap();
            (run, holder)
        };
        let (mut a, _a) = join("a", 10, 100 * GB);
        let passed = pass(&runs, runs.lock().unwrap(), &_a, &mut a, fixed)
            .unwrap()
            .unwrap();
        assert_eq!(
            passed,
            Pass {
                decision: start(10),
                place: 1,
                budget: fixed().unwrap().budget,
            }
        );
        assert_eq!(a.state, State::Running);
        // It keeps the cores it asked for, and reserves no more than one
        // run may.
        assert_eq!((a.cpu, a.granted, a.memory), (10, Some(10), 64 * GB));
        assert!(a.started.is_some());
        assert_eq!(runs.list().unwrap().0, [a.clone()]);
        let (mut b, b_holder) = join("b", 6, GB);
        assert_eq!(
            pass(&runs, runs.lock().unwrap(), &b_holder, &mut b, fixed)
                .unwrap()
                .unwrap()
                .decision,
            start(4)
        );
        // An unreadable record whose lock is held counts at the default size.
        let (c, c_holder) = join("c", 1, GB);
        let (mut d, d_holder) = join("d", 1, GB);
        fs::write(runs_file(dir.path(), &c.ticket), "{").unwrap();
        b_holder.end(&runs.lock().unwrap()).unwrap();
        let passed = pass(&runs, runs.lock().unwrap(), &d_holder, &mut d, fixed)
            .unwrap()
            .unwrap();
        let cores = Decision::Wait(Wait::Cores { needs: 1, free: 0 });
        assert_eq!(
            passed,
            Pass {
                decision: cores,
                place: 1,
                budget: fixed().unwrap().budget,
            }
        );
        assert_eq!(d.state, State::Waiting);
        // Not once its lock is let go.
        drop(c_holder);
        assert_eq!(
            pass(&runs, runs.lock().unwrap(), &d_holder, &mut d, fixed)
                .unwrap()
                .unwrap()
                .decision,
            start(1)
        );
        // A failure to read the host is an error, and changes nothing.
        let (mut e, e_holder) = join("e", 1, GB);
        let failed = pass(&runs, runs.lock().unwrap(), &e_holder, &mut e, || {
            anyhow::bail!("no")
        });
        assert!(failed.is_err());
        assert_eq!(e.state, State::Waiting);
        let listed = runs.list().unwrap().0;
        assert_eq!(listed.iter().find(|r| r.ticket == e.ticket), Some(&e));
        // A run taken off the waitlist learns so.
        fs::remove_file(runs_file(dir.path(), &e.ticket)).unwrap();
        assert_eq!(
            pass(&runs, runs.lock().unwrap(), &e_holder, &mut e, fixed).unwrap(),
            None
        );
        // This Mac can be read under the lock.
        let host = Host::read(dir.path()).unwrap();
        assert!(host.avail > 0 && host.budget.max_cpu > 0, "{host:?}");
    }

    fn runs_file(root: &Path, ticket: &str) -> PathBuf {
        root.join("runs").join(format!("{ticket}.json"))
    }

    /// Runs `child_runs` in other processes, one per entry of `runs`, each
    /// with the project and name, cores and memory given. Returns the lines
    /// they logged.
    fn in_processes(dir: &Path, runs: &[(&str, &str, u32)]) -> Vec<String> {
        let go = dir.join("go");
        let children: Vec<_> = runs
            .iter()
            .map(|(project, name, cpu)| {
                Command::new(env::current_exe().unwrap())
                    .args(["--exact", "--ignored", "admit::tests::child_runs"])
                    .env("SUBLET_TEST_RUNS", dir)
                    .env("SUBLET_TEST_RUN", format!("{project} {name} {cpu}"))
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        // They start together, once every one has joined.
        let joined = || fs::read_dir(dir.join("runs")).map_or(0, |d| d.count());
        let deadline = Instant::now() + Duration::from_secs(60);
        while joined() < runs.len() * 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        fs::write(&go, "").unwrap();
        for child in children {
            let output = child.wait_with_output().unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            let passed = output.status.success() && text.contains("1 passed");
            assert!(passed, "{text}{}", String::from_utf8_lossy(&output.stderr));
        }
        let log = fs::read_to_string(dir.join("log")).unwrap_or_default();
        log.lines().map(String::from).collect()
    }

    /// One run in its own process: it joins, waits for the others to join,
    /// and passes until it starts. Then, under `runs.lock`, it logs its
    /// number, the cores that running runs hold, how many runs with its
    /// project and name run, its place when it started, and the cores it got.
    /// It holds its cores for half a second before it ends.
    #[test]
    #[ignore = "run by runs_in_other_processes_keep_to_the_budget"]
    fn child_runs() {
        let dir = PathBuf::from(env::var_os("SUBLET_TEST_RUNS").unwrap());
        let spec = env::var("SUBLET_TEST_RUN").unwrap();
        let mut spec = spec.split(' ');
        let (project, name) = (spec.next().unwrap(), spec.next().unwrap());
        let cpu: u32 = spec.next().unwrap().parse().unwrap();
        let runs = Runs::open(&dir).unwrap();
        let (mut me, holder) = {
            let lock = runs.lock().unwrap();
            let seq = next_seq(&runs.list().unwrap().0);
            let mut me = run(project, name, seq, cpu, GB);
            me.joined = scan::now();
            let holder = runs.join(&lock, &mut me).unwrap();
            (me, holder)
        };
        let deadline = Instant::now() + Duration::from_secs(60);
        while !dir.join("go").exists() {
            assert!(Instant::now() < deadline, "never told to go");
            thread::sleep(Duration::from_millis(5));
        }
        // 8 cores, and plenty of memory.
        let fixed = || {
            let settings = Settings {
                cpu: Some(Some(8)),
                ..Default::default()
            };
            Ok(Host {
                budget: settings.budget(MAC_16),
                avail: 40 * GB,
                pressure: Pressure::Normal,
                spare: 16,
            })
        };
        let place = loop {
            assert!(Instant::now() < deadline, "never started");
            let passed = pass(&runs, runs.lock().unwrap(), &holder, &mut me, fixed);
            let passed = passed.unwrap().unwrap();
            if let Decision::Start { .. } = passed.decision {
                break passed.place;
            }
            thread::sleep(Duration::from_millis(5));
        };
        {
            let _lock = runs.lock().unwrap();
            let (all, _) = runs.list().unwrap();
            let held: u32 = all.iter().filter_map(|run| run.granted).sum();
            let same = all
                .iter()
                .filter(|run| run.id == me.id && run.state == State::Running)
                .count();
            let mut log = fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("log"))
                .unwrap();
            let granted = me.granted.unwrap();
            writeln!(log, "{} {held} {same} {place} {granted}", me.seq).unwrap();
        }
        // Others pass every 5 ms, so this is long enough for one to start
        // beside it even on a busy Mac.
        thread::sleep(Duration::from_millis(500));
        holder.end(&runs.lock().unwrap()).unwrap();
    }

    /// Splits each logged line into its numbers.
    fn numbers(log: &[String]) -> Vec<Vec<u64>> {
        let line = |line: &String| line.split(' ').map(|n| n.parse().unwrap()).collect();
        log.iter().map(line).collect()
    }

    #[test]
    fn runs_in_other_processes_keep_to_the_budget() {
        // Each asks for 6 of 8 cores, so two fit alone but not together.
        // Every run started first in line, so they started in the order they
        // joined.
        let dir = tempfile::tempdir().unwrap();
        let runs = [("a", "cargo", 6), ("b", "cargo", 6), ("c", "cargo", 6)];
        let log = numbers(&in_processes(dir.path(), &runs));
        assert_eq!(log.len(), 3, "{log:?}");
        assert!(log.iter().all(|n| n[1..] == [6, 1, 1, 6]), "{log:?}");
        assert!(log.windows(2).all(|w| w[0][0] < w[1][0]), "{log:?}");
        // Three cores each: two at once, and a third with the 2 left.
        let dir = tempfile::tempdir().unwrap();
        let projects = ["a", "b", "c", "d", "e", "f"];
        let runs: Vec<_> = projects.iter().map(|p| (*p, "cargo", 3)).collect();
        let log = numbers(&in_processes(dir.path(), &runs));
        assert_eq!(log.len(), 6, "{log:?}");
        assert!(log.iter().all(|n| n[1] <= 8 && n[3] == 1), "{log:?}");
        assert!(log.iter().any(|n| n[4] == 2), "{log:?}");
    }

    #[test]
    fn runs_in_other_processes_with_one_name_take_turns() {
        // Room for all of them, but runs with the same project and name start
        // one at a time, while another name goes alongside.
        let dir = tempfile::tempdir().unwrap();
        let runs = [
            ("one", "cargo", 1),
            ("one", "cargo", 1),
            ("one", "cargo", 1),
            ("one", "lint", 1),
        ];
        let log = numbers(&in_processes(dir.path(), &runs));
        assert_eq!(log.len(), 4, "{log:?}");
        assert!(log.iter().all(|n| n[2] == 1), "{log:?}");
        // The other name ran beside one of them, so they did not all wait.
        assert!(log.iter().any(|n| n[1] == 2), "{log:?}");
    }
}
