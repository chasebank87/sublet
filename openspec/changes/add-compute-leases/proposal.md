## Why

Sublet keeps agents from filling the disk, but nothing keeps them from swamping the CPU and memory. Each agent starts its builds and tests as if it had the Mac to itself. Cargo starts one job per core, so six agents running `cargo test` on an 18-core Mac start up to 108 compile jobs at once, and each link step can take several gigabytes.

On 2026-12-14 this 18-core, 128 GB Mac showed:

- load averages of 7.66, 12.51 and 15.79
- about 88 GB of wired memory
- 53 GB of 55 GB swap in use
- a macOS memory pressure level of warn

Builds slow each other down, the user's own apps stall, and a run that would finish in 4 minutes alone takes much longer when six run together.

Oldest-first cleanup on storage spaces, the other gap found while planning this, is in its own change, `add-space-pressure`, so it can ship first.

## What Changes

- `sublet run [--name NAME] [--cpu N] [--memory SIZE] [--size small|medium|large] [--wait DURATION | --no-wait] [--nice N] -- COMMAND` takes a run lease of cores and memory for one command. It waits on the waitlist until the Mac has room, runs the command, passes its output, signals and exit code through, and releases the lease when the command ends.
- The command gets the granted core count in `SUBLET_CPU`, `CARGO_BUILD_JOBS`, `NEXTEST_TEST_THREADS`, `CMAKE_BUILD_PARALLEL_LEVEL` and `MAKEFLAGS`, unless the caller already set them.
- The waitlist is first come, first served. A small run can go ahead of a run that does not fit yet. Once the first run in line has waited 10 minutes, counted across retries, nothing goes ahead of it. When nothing runs, the first run in line starts even if free memory looks short, so one large run cannot stop the waitlist.
- Room comes from the Mac's cores, total memory, live free memory and the macOS memory pressure level. `sublet host` shows it and `sublet host set` changes it.
- Sublet measures each run's peak memory and CPU, and sizes the next run of the same command from them.
- A run whose `sublet` process is killed while it waits keeps its place for 2 minutes, so an agent whose tool timed out can run the same command again. A run whose `sublet` process is killed while its command keeps going still counts until the command's processes end.
- `sublet release --run` ends a run or takes it off the waitlist. `sublet runs` lists running and waiting runs. `sublet list`, `sublet top` and `sublet service status` show them too.
- The rule tells agents to run builds and tests through `sublet run`.

## Capabilities

### New Capabilities

- `host-capacity`: working out how many cores and how much memory runs can have, and the `sublet host` settings.
- `run-leases`: running a command under a run lease, with its environment, signals, exit codes and crash recovery.
- `waitlist`: order, going ahead, kept places and wait limits.
- `run-estimates`: measuring runs and sizing the next one.
- `run-views`: `sublet runs`, `sublet list`, `sublet top`, `sublet service status` and notifications for runs.
- `run-rule`: rule and README text for runs.

### Modified Capabilities

None. The earlier changes are not archived yet.

This change reverses two earlier decisions:

- `add-storage-leases` listed "running or configuring compilers" as a non-goal, and its Context rejected an earlier draft that wrapped compilers. The README says "Sublet does not run your tools." `sublet run` runs the command it is given. It still never changes the command's arguments or handles its folders. Decision 1 of this change says how each hazard named then is avoided.
- Decision 1 of `add-storage-leases` said `lease` is the only command an agent needs. Agents now also need `sublet run` for heavy commands. `lease` itself does not change.

## Impact

New files under `~/.sublet`: `host.json`, `runs.lock`, `runs/`, `estimates.json` and `estimates.lock`. Folder records and their format do not change. Older versions ignore the new files and do not see runs. `sublet run` uses exit codes 75 and 125 to 127 for its own results, unlike the exit code 1 of the other commands. Restart `sublet top` after upgrading. The rule changes, so installed skills show as out of date until `sublet setup --update`. No new crates.
