## Context

Sublet has no daemon. A LaunchAgent runs cleanup every 15 minutes, which is far too slow to start waiting work, so every `sublet run` must decide for itself, under a lock, whether it may start. Shared state lives in files under `~/.sublet`, written atomically, with advisory locks that the kernel releases when their holder dies.

Measured on this Mac (macOS 27, 18 cores in two tiers, 128 GB):

- `hw.logicalcpu` is 18 and `hw.memsize` is 137438953472.
- `host_statistics64` gives page counts, and the page size is 16384. About 88 GB is wired, so free memory cannot come from `hw.memsize` alone.
- `kern.memorystatus_vm_pressure_level` reads 1 for normal, 2 for warn and 4 for critical. It read 2.
- `proc_pid_rusage` with `RUSAGE_INFO_V4` gives `ri_phys_footprint`, the number in Activity Monitor's Memory column, for the user's own processes without root. Its CPU times are in mach ticks, 125/3 ns each, so they must be converted with `mach_timebase_info`.
- macOS cannot cap an unprivileged process's memory. `setrlimit(RLIMIT_AS)` fails with EINVAL, and `taskpolicy -m 64` let a process reach a 323 MB footprint.

All of these are in the `libc` crate that sublet already uses on macOS. `libc` marks `mach_host_self` and `mach_timebase_info` as deprecated in favor of the `mach2` crate, so those two calls need `#[allow(deprecated)]`, not a new crate. `libc` also has `proc_listallpids`, and `proc_pidinfo` with `PROC_PIDTBSDINFO`, which give each process's parent and start time.

Most CPU control has to come from the tools. Cargo, rustc and make read a job count or a jobserver from the environment. Sublet can tell them how many jobs to start but cannot stop them using more.

## Goals / Non-Goals

**Goals:** keep several agents' builds and tests from overloading one Mac; one command in front of a heavy command, with no sizes needed; no permanent daemon; a crashed agent or `sublet` process never holds room for long, and never makes room look free while its build still runs; agents whose tool calls time out keep their turn.

**Non-Goals:** hard memory or CPU caps, which macOS does not offer; scheduling across several Macs; long-lived servers, watchers and editors; a hold that spans several separate commands (see Decided After Review); counting memory inside Docker, Colima or Simulator virtual machines; Linux and Windows.

## Decisions

### 1. Sublet runs the command
`sublet run -- COMMAND` waits for room, starts the command, and releases the lease when it exits. We chose a wrapper because only a parent process can measure the whole process tree, see the exact moment the command ends, and give it the job count in its environment.

The earlier draft that wrapped compilers ran into four hazards. Each one is avoided here:

- Option conflicts. Sublet never adds to or changes the command's arguments. It only sets environment variables, and a variable the caller already set is kept.
- Wrapper-script gaps. `sublet run` is not installed in place of any tool. An agent puts it in front of the command, as with `env` or `time`.
- Lock inheritance. The run's lock file is opened close-on-exec, so the command and its children never hold it. Decision 7 explains how a run still counts when `sublet` dies before its command.
- In-place deletion. `sublet run` never creates, moves or deletes a folder. Folders still come from `sublet lease`.

We rejected a `sublet hold` that prints a core count for `jobs=$(sublet hold) && cargo test`. It keeps the old promise, but the hold has to guess which process it belongs to. A persistent agent shell never exits, and a build started with `&` leaves that shell's process tree. It also needs a background keeper process per hold that closes every inherited file, or the `$(...)` never returns. A wrong guess ends the hold early and lets more in than the Mac can take.

`lease` keeps its contract. It prints only the path, and the two commands join with `&&`:

```sh
dir=$(sublet lease --name cargo --idle 1d) && CARGO_TARGET_DIR="$dir" sublet run --name cargo -- cargo test
```

### 2. Words
A run lease, or run for short, is cores and memory leased to one command while it runs. The backlog is the waitlist. A run is "waiting" while it is on the waitlist, with a place such as "#2", and "running" once it starts. A place is "kept" for 2 minutes after its `sublet` process stops. A run is "orphaned" when its `sublet` process died but its command's processes still run. Cleanup "takes back" a run whose processes are all gone. Orphaned runs count as running wherever room is worked out. Room is what is left of the budget, reusing "has room" from spaces. Settings go under a new noun, `sublet host`, so they stay apart from `sublet space`.

We rejected "queue", which appears nowhere in sublet, "applications", which sounds like a form someone has to approve, and "pending leases", which sounds like storage leases that failed. "Slot" and "compute lease" are scheduler words. "Evict" would add a fourth verb next to release, reap and terminate, so ending a run uses `sublet release --run`.

### 3. The budget
Each value can be changed with `sublet host set`, and `none` turns that check off.

- Cores: `cpu = cores - max(2, ceil(cores / 8))`, using `hw.logicalcpu`, and at least 1. The cores held back leave room for macOS, the agents themselves and the user's apps. A 2-core Mac still runs one run at a time.
- Memory budget: `memory = RAM - max(8 GB, 25% of RAM)`, and at least 1 GB. This caps how much runs may reserve between them. An 8 GB Mac still runs a small run.
- Memory floor: `max(2 GB, 5% of RAM)`. Runs never count on this much of live free memory.
- Per-run maximums: `max-cpu` and `max-memory` default to the whole budget. An agent can ask for less but not more, as with `lease --max`. A maximum set above the budget counts as the budget.

There is no overbooking. Cores could be overbooked safely, but a CPU-bound build already uses every core it is told to.

### 4. Who may start
A waiting run asks for `c` cores and `m` bytes. Each running or orphaned run `i` has granted cores `g_i`, an estimate `est_i` and its last measured footprint `live_i`. Free memory is `avail = (free + inactive) * page size`, read from `host_statistics64`. Its free count already holds the speculative pages, and purgeable pages sit in the active and inactive counts, so neither is added again.

A run may start only when all of these pass:

1. Reserved memory. `sum(max(est_i, live_i)) + m <= memory`. A run that grew past its estimate counts at its real size.
2. Live memory. `avail - sum(max(0, est_i - live_i)) - floor >= m`. This is free memory, less what running runs are still expected to grow into, less the floor. Memory held by the user's apps, wired memory and leftover processes is already missing from `avail`, so it counts without being modelled. This check matters most on a Mac with a large wired set.
3. Pressure. At level 1 (normal), runs start freely. At level 2 (warn), the live check uses twice the floor, so runs keep starting while there is clear room, but with a wider margin. A Mac with a large wired set can sit at warn for hours, and running one at a time there would waste most of it. At level 4 (critical), nothing starts.
4. Cores. Free cores are `cpu - sum(g_i)`. The run gets `g = min(c, free)`, and it may start only when `g >= max(1, ceil(c / 2))`. A build with fewer jobs finishes later, but it starts now, which usually beats waiting for all of them. Free cores below 0, after `sublet host set --cpu` lowers the budget, count as 0.

When no run is running or orphaned, the first run in line skips the live check, unless pressure is critical. Otherwise a run that needs more than `avail - floor`, such as a 40 GB link step on a Mac where other apps hold most of the memory, would wait forever, and after 10 minutes so would every run behind it. It prints `sublet: starting alone. It needs about 40 GB, and 22 GB is free.` This is the only case where sublet starts a run that may swap, and it is one run.

The grant is what the command sees in `SUBLET_CPU` and the job variables.

For identical runs of `c` cores and `m` bytes, the number running at once is at most `min(floor(cpu / (c/2)), floor(memory / m), floor((avail - floor) / m))`, and the pressure level can lower that to one.

We rejected a check on load average. macOS counts only runnable threads in it, so it lags, and it repeats what the cores check already covers.

### 5. Worked example
A 16-core, 64 GB Mac runs six agents, A to F, each starting `cargo test` in its own worktree at about the same time. The user's apps use 20 GB, so `avail` is 40 GB. Earlier runs measured 6 cores and 9 GB for each, taking about 4 minutes.

- Budget: cores = 16 - max(2, 2) = 14. Memory = 64 - max(8, 16) = 48 GB. Floor = max(2, 3.2) = 3.2 GB.
- A starts with 6 cores. Live check: 40 - 0 - 3.2 = 36.8 GB, which is at least 9.
- B starts with 6 cores. A is at 3 GB and still expected to grow by 6, so 37 - 6 - 3.2 = 27.8 GB.
- C needs at least ceil(6/2) = 3 cores and 2 are free, so it waits as #1. D, E and F wait as #2 to #4. C prints `sublet: waiting for 6 cores and 9 GB. #1 on the waitlist.`
- Agent G runs a lint with `--size small`, 1 core and 1 GB. It fits, it is small, and C has waited under 10 minutes, so it goes ahead (decision 6). One core is left.
- After about 4 minutes A ends. 7 cores are free, and C starts with 6.
- The user opens Xcode, and `avail` drops to 14 GB. When B ends, D is first in line. Cores are free, but C is still expected to grow by 5 GB, so 14 - 5 - 3.2 = 5.8 GB is less than 9. D waits and prints `sublet: waiting for memory. It needs about 9 GB, and 5.8 GB is free once running runs grow.`
- Without the Xcode step, two runs at a time finish all six in about 12 minutes. Without sublet, the six builds would start 96 compile jobs on 16 cores and need 54 GB on top of the 20 GB the apps use, more than the Mac has, so it would swap.

On this 18-core, 128 GB Mac the budget is 15 cores and 96 GB, with a 6.4 GB floor. With pressure at warn, as measured, the live check keeps 12.8 GB free instead of 6.4 GB.

### 6. Order, going ahead, and starvation
Each run gets a sequence number, one more than the largest in use, under `runs.lock`. The first run in line is the waiting run with the lowest number.

- The first run starts as soon as it passes decision 4.
- A later run may go ahead of it only when it passes decision 4, it is small (at most 1 core and 1 GB, the `small` size), and the first run has waited under 10 minutes. A small run can delay the first by at most a core and a gigabyte.
- After 10 minutes nothing goes ahead, so no run waits behind an endless stream of others. Its wait is bounded by the runs already ahead of it. The 10 minutes count from when the run first joined, across kept places (decision 9). Otherwise the default `--wait` of 9 minutes would restart the count before it reached 10, and the rule would never apply to agents.
- Runs with the same project and name start one at a time, because they usually share a folder, such as one `CARGO_TARGET_DIR`. A run that waits only for that does not count as first in line.
- A run larger than the whole budget is cut to the budget, with a note on stderr, and runs alone when its turn comes, through the rule in decision 4 that lets the first run in line start when nothing else runs. It never waits forever and never fails for size.

We rejected backfill that predicts when the first run will start from learned durations. Durations are missing for new commands and wrong after a clean build, and the plan gets hard to explain. It can come later.

We rejected the idea that every waiter computes the same plan and so agrees. Waiters read free memory and pressure at different moments. So each run decides only for itself, under `runs.lock`, from the records and host numbers it reads under that lock, and writes only its own record.

### 7. Records, locks and crash recovery
Everything lives in new files, so folder records and `spaces.json` keep their format and older versions keep working:

```
~/.sublet/
  host.json            # settings
  runs.lock            # admission lock, held for milliseconds
  runs/<ticket>.json   # one record per run, replaced atomically
  runs/<ticket>.lock   # held by that run's sublet process
  estimates.json       # learned sizes
  estimates.lock
```

`runs.lock` is separate from the global `lock`, so a long cleanup never holds up a run, and waiting runs never hold up `lease`. No process holds both at once. Cleanup takes runs back in a step of its own that holds only `runs.lock`, so the two locks can never wait on each other. A ticket is 16 random hex characters. The record has the run's id (`make_id(project, name)`, the same id as a folder lease with that project and name), its state, sequence number, program name, a hash of its arguments, agent, grant, estimate and its source, the `sublet` process's pid and start time, the command's pid and start time, the pids and start times of its processes at the last sample, and its last measured footprint. Full arguments are not stored, because they can hold tokens.

The order of steps keeps a record from outliving its holder unseen. The run takes its `.lock` before it writes its record, and removes its record before it lets go of the lock.

Every admission pass, and every cleanup, checks each record whose `.lock` it can take:

- A waiting run whose `sublet` process is gone is kept for 2 minutes from when it last looked for room, and then deleted. Each pass sets the time of the run's `.lock` file, which wakes no other waiter, so a death that no pass noticed for a while does not keep the place longer.
- A waiting run whose `sublet` process is stopped, such as by Ctrl-Z, holds its lock but makes no passes. Like a kept place, it holds up nobody, and it keeps its number for when it goes on. Cleanup tries `runs.lock` for a few seconds and leaves the runs for its next pass, so a process stopped while it holds the lock never stops cleanup.
- A lock file that cannot be opened, such as one made by another user's `sublet`, counts as held, and a file that cannot be changed is left for the next pass, so one bad file never stops runs from starting.
- Records from a later version are read: unknown fields are kept and a higher version is accepted, so both versions see each other's runs during an upgrade.
- A running run whose `sublet` process is gone becomes orphaned while its command, or any process from its last sample, is still alive with the same start time. Only processes owned by the user count. It keeps counting at `max(estimate, live footprint)`, and admission measures those processes and their children itself. Checking the start time means a reused pid never keeps a run alive. Once none is left, the run is taken back.
- A record that cannot be read is kept and listed, as bad folder records are. If its `.lock` is held, it counts at the default size, so a bad file cannot let in more than the Mac can take.
- After a restart no lock is held and no group remains, so the first pass takes everything back.
- Times in records are wall-clock seconds, because separate processes compare them. A time in the future, after the clock moved back, is set to now. Sleep counts as time, so kept places run out while the Mac sleeps.

Cleanup reports a taken-back run through a new outcome, logged as "Took back a run whose sublet process stopped (cargo, pid 4321)".

We rejected letting the command inherit the lock file so the kernel keeps the lock while any process holds it. Servers started inside a run, such as an sccache or Gradle daemon, would then hold the lease after the command ended, and need a timeout to stop counting.

### 8. Processes and signals
The command stays in the caller's process group, with or without a terminal. Agent tools usually stop a command by killing its whole process group, often with SIGKILL. In the caller's group that kill reaches the build too, so a timed-out tool call does not leave a build running with no one reading its output. A terminal's Ctrl-C reaches both as well, and sublet never has to hand the terminal to another group.

While the command runs, sublet ignores SIGINT and SIGQUIT, which reach the command through the group. It passes SIGTERM and SIGHUP on to the command's pid, because a tool may send those to sublet alone. A command that also got the signal from its group sees it twice, which tools treat as once. A tool that kills only `sublet` with SIGKILL leaves the build running, and decision 7 keeps counting it.

We rejected a process group of the command's own. It made measuring and forwarding simple, but a group kill from the agent's tool then stopped only `sublet` and left every such build orphaned.

When the command exits, the run ends, even if processes it started are still alive. They are usually servers the user wants to keep. Sublet says so once on stderr. Their memory still shows in `avail`.

### 9. Waiting, and keeping a place
`--wait` defaults to 9 minutes, under the 10-minute limit of the longest common agent tool call. `--wait 2h` works for people, and `--no-wait` does not wait at all.

A waiting run wakes when anything in `runs/` changes, through a kqueue watch on the folder, and otherwise every 2 seconds, because free memory changes without any file changing. Each pass holds `runs.lock` for a few milliseconds and never while it sleeps. A waiter waits a random 0 to 50 ms after it wakes, so a run that ends does not send every waiter for the lock at the same moment.

`--wait` takes a whole number with `s`, `m` or `h`, up to `24h`. It does not use the lifespan format, which starts at 15 minutes. Before it gives up, a run checks for room once more, so a run on a Mac that slept through its wait starts if there is room instead of exiting 75 as the Mac wakes.

A run that stops waiting, because `--wait` ran out, a signal arrived, or its process died, keeps its place for 2 minutes. It counts nothing and is skipped while kept. A new run with the same project, name and argument hash in that time takes the place back. It keeps the place's sequence number and the time the place was first taken, so its wait counts from then. So an agent whose tool call was cut off can run the same command again without going to the back. A kept place that is not taken back is deleted by the next pass after 2 minutes.

Exit codes follow `env` and `timeout`, so an agent can tell sublet's results from its command's:

- the command's own code, or 128 plus the signal that killed it
- 75 when `--wait` ran out, `--no-wait` found no room, or the run was taken off the waitlist
- 125 when sublet itself failed, 126 when the command cannot run, 127 when it was not found
- 129, 130, 131 or 143 when SIGHUP, SIGINT, SIGQUIT or SIGTERM withdrew a waiting run

Once the command has started, sublet never stops it or changes its exit code because of its own failures. If a record write or a measurement fails, sublet says so on stderr and still exits with the command's code.

Whenever sublet chooses the exit code, its last line on stderr says why, such as `sublet: waited 9m and is still #1 on the waitlist. Nothing ran. Run the same command again within 2 minutes to keep your place.` Sublet never writes to stdout, which belongs to the command.

### 10. Nested runs
A command that runs `sublet run` again, such as a script or a make recipe, would otherwise wait for cores its own parent holds. When `SUBLET_RUN` names a run whose `.lock` is held, or an orphaned run whose command is an ancestor of this process, the inner run joins the outer grant. Without the second case, a script whose `sublet` was killed would make its inner runs wait for room the script itself holds. It never waits, adds no record, and passes the same job count on. It still measures its own tree for its own estimate, and the outer run's measurement includes it.

### 11. Telling the tools
The command gets `SUBLET_RUN`, `SUBLET_CPU` and `SUBLET_MEMORY`, plus `CARGO_BUILD_JOBS`, `NEXTEST_TEST_THREADS`, `CMAKE_BUILD_PARALLEL_LEVEL` and `MAKEFLAGS=-jN` set to the grant. A variable the caller already set is kept, because that is the caller's decision and changing it was one of the old wrapper's hazards. xcodebuild reads no variable, so the rule tells agents to pass `-jobs "$SUBLET_CPU"`.

A later step adds a GNU make jobserver. Sublet creates a FIFO holding one less token than the grant, and points `MAKEFLAGS` and `CARGO_MAKEFLAGS` at it, so nested make, cargo and rustc share the grant instead of each starting N jobs. It ships only once tests show cargo, rustc and make 4.4 honor it on macOS. The `make` 3.81 in macOS ignores it and still reads `-jN`.

### 12. Estimates
A run's size comes from the first of these that exists:

1. `--cpu` and `--memory`, or `--size small` (1 core, 1 GB), `medium` (4 cores, 4 GB) or `large` (8 cores, 12 GB).
2. Measured runs with this project and name.
3. Measured runs with the same name and program in other projects, so a new worktree of a known repository starts well.
4. Built-in sizes: cargo, rustc and swift take half the budget's cores and 8 GB, xcodebuild 8 cores and 12 GB, go 4 cores and 4 GB, npm, pnpm, yarn, bun, node, jest and vitest 4 cores and 4 GB, pytest 2 cores and 2 GB.
5. The host default, 4 cores and 4 GB, set with `sublet host set --default-cpu --default-memory`.

Declared cores win, up to `max-cpu`. Declared memory below the measured peak is raised to it, with a note on stderr, because an agent that guesses low would let the Mac swap. Declared memory above it is kept.

While a run runs, a thread in `sublet` samples the tree every 2 seconds: the command and every process whose parent chain leads to it. It sums `ri_phys_footprint` and keeps the peak, and turns the CPU-time difference into cores. It writes the live footprint into the record every 10 seconds, and at once when it rises by over 1 GB, so admission sees a link step soon.

At the end, the run adds a sample to `estimates.json`: time, seconds, peak, average and 90th-percentile cores, exit code, argument hash and whether it was a cold run (over 3 times the median time). Each key keeps its last 8 samples, and samples older than 30 days drop out. Samples with the same argument hash count first, so `cargo test` and `cargo build --release` under one name stay apart.

- Memory = the 90th-percentile peak times 1.15, rounded up to 256 MB, and at least 512 MB.
- Cores = the 90th percentile of the runs' cores, rounded up, up to `max-cpu`. A run's cores are its 90th-percentile use, except that a run that used at least 80% of its grant counts as the cores it asked for. A tool that follows the job count uses what it is given, so its use shows only the grant. Counting the grant would shrink the next ask each time a grant was cut.
- Runs under 5 seconds, which are mostly cache hits, and runs that sublet ended are not recorded. Cold runs count for memory only.

We rejected asking for one more core after a run used 80% of its grant. Cargo uses every job it is given, so every cargo run would climb to `max-cpu`.

`estimates.json` uses the same locked read-modify-write as `usage.json`, and a damaged file counts as empty. Only a finishing run writes it, outside `runs.lock`. A lost write only makes the next estimate weaker.

### 13. Settings
`host.json` holds `cpu`, `memory`, `max_cpu`, `max_memory`, `default_cpu`, `default_memory` and `nice`. A missing field means the default, `null` means none, and 0 is refused, as with the `local` settings in `spaces.json`. It is a new file because `spaces.json` refuses unknown keys, so a new key there would break every older `sublet`. For the same reason `host.json` keeps keys it does not know instead of refusing them, so `nice` from a later version does not break an earlier one.

`nice` is off by default. A run with `--nice N` or a host `nice` setting gets that priority in the child before it starts. On by default, it would slow agents' builds even when the Mac is idle.

### 14. Seeing runs
`sublet runs` prints one block per run, running first, then the waitlist in order: ticket, project, name, program, agent, cores, memory (granted, live and peak), state with place, time held or waited, and the estimate's source. `sublet list` prints the same blocks in a Runs section after the folders.

In `sublet top`, `w` switches the table between folders and runs, so the 60 by 15 minimum still holds. The runs table has PROJECT / NAME, AGENT (from a width of 76), CPU, MEM (live of granted), TIME and STATUS. Statuses are running (green), waiting #2 (yellow), kept, orphaned and over (red, past its memory estimate). The header gains `cpu 12/14 · mem 18/48 GB · 3 waiting`, the first part cut when the width runs short. The note line for a run reads like `asked 6 cores, 9 GB · measured over 5 runs · peak 9.4 GB · waited 3m · pid 4321`. A line about memory pressure comes first when it is warn or critical. `r` on a run asks before it ends it. A fourth background thread reads the run records and host numbers every 2 seconds and never takes `~/.sublet/lock`.

A run held for over 2 hours shows its time in yellow in `top` and `runs`, because it may be a server that should not be in a run.

`sublet service status` adds a line such as `Runs: 2 running, 3 waiting, the longest for 12m. Took back 1 run in the last day.` Notifications send one message when the first run in line has waited 30 minutes, at most once every 6 hours, with names only when names are on.

### 15. The rule
`src/rule.md` gains a section after the storage one:

```markdown
## Builds and tests: run them through Sublet

Many agents share this Mac. Put `sublet run` in front of builds, test suites and
other heavy commands, so they wait their turn instead of slowing the Mac down
together. It starts your command when there is room, and passes its output and
exit code through.

    dir=$(sublet lease --name cargo --idle 1d) && CARGO_TARGET_DIR="$dir" sublet run --name cargo -- cargo test

- Give `sublet run` the same `--name` as the folder lease, or the tool's name
  when the lease is only for temporary files, such as `--name npm`. Sublet learns
  how much CPU and memory each name needs, so you do not need to say. For a
  first run you know is heavy, add `--size large`.
- Do not use it for dev servers, watchers or quick commands like `git status`.
  They would hold their share for as long as they run.
- It can wait up to 9 minutes. Give the command a longer time limit, or run it in
  the background. Exit code 75 means nothing ran. Run the same command again
  within 2 minutes to keep your place on the waitlist.
- Exit code 125 means Sublet itself failed. Stop and tell the user what it
  printed. Any other code comes from your command.
- Do not set `-j` or other job counts yourself. Sublet sets them for cargo, make,
  nextest and CMake. For xcodebuild, pass `-jobs "$SUBLET_CPU"`.
```

Each line gives a reason or an exit code, because agents act on what the rule says and nothing else. A `tmp` lease holds temporary files for many tools, so a run under it takes the tool's name instead. Otherwise `npm test` and `pytest` would share one estimate.

## Risks / Trade-offs

- **Sublet now runs commands.** This breaks a promise in the README. Decision 1 answers the hazards that ended the earlier wrapper, and the README states the new promise: sublet never changes a command's arguments or its folders.
- **Agents may not use it.** Work outside `sublet run` is not counted, except its memory through `avail`. The rule is the only way to get agents to use it.
- **Tool time limits.** An agent's tool can still stop a waiting run. Kept places, exit code 75 and the rule text cover this, but an agent that does not run the command again loses its turn.
- **Memory is a budget, not a cap.** One run that grows past its estimate can still make the Mac swap. Admission, the live check and the next estimate limit the damage. A first run of an unknown command uses a built-in or default size.
- **The CPU limit depends on the tools.** Tools that ignore the job variables, such as xcodebuild without `-jobs`, many test runners and Docker builds, use every core.
- **Hidden processes.** Processes that call setsid or double-fork leave the tree, so their memory is missing from the estimate. Memory inside Docker, Colima or a Simulator does not show per process.
- **Pressure from other apps.** At warn, runs need twice the floor free. At critical, nothing starts until it clears, and waiting runs exit with 75 after 9 minutes.
- **Orphaned runs.** A build whose `sublet` was killed counts until it ends, which is correct but can surprise an agent that thinks it stopped it. `runs` and `top` show it as orphaned, and `sublet release --run` ends it.
- **Exit codes.** 75 and 125 to 127 can also come from the command. The `sublet:` line on stderr says which.
- **Waiting costs.** Each waiting run reads the records about every 2 seconds. That is cheap for tens of runs, not for hundreds.
- **Older versions.** They do not see runs, so an older `sublet top` shows none.

## Migration Plan

Nothing moves. Runs exist only after the first `sublet run`. Older versions check the names in `~/.sublet` only before its marker exists, and look for unrecorded folders only in `leases/`, so `runs/`, `host.json` and `estimates.json` do not disturb them.

## Decided After Review
The user accepted these on 2026-12-14:

- Sublet runs commands. The README's "Sublet does not run your tools" becomes "Sublet never changes a command's arguments or its folders." No council vote.
- Warn pressure doubles the floor in the live check (decision 4), instead of one run at a time.
- The command stays in the caller's process group (decision 8).
- The rule shows one pattern: its storage examples for cargo and npm also use `sublet run`.
- The budget defaults stand. On this Mac they are 15 cores, 96 GB and a 6.4 GB floor.
- Starting alone (decision 4) stays, with its line on stderr.
- Oldest-first cleanup on spaces moves to its own change, `add-space-pressure`, on by default for spaces with a limit.

Left for later changes, only if use shows a need: `sublet hold` for work made of many commands; pausing runs over their estimate with SIGSTOP; a share per project or agent; a flag to let two runs with the same project and name run at once; priority for a person's runs from a terminal.

## Open Questions

None.
