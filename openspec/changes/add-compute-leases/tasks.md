## 1. Runs with a waitlist

This group ships on its own. Sizes come from flags, `--size`, built-in sizes or the host default. No run measures its footprint yet, so the live memory check counts each running run's whole estimate as growth still to come, on top of the memory it already uses. Runs wait somewhat more than decision 4 intends until 2.2 records the live footprint.

- [x] 1.1 Read cores, memory, free memory and the pressure level through `libc`, with tests on fixed numbers for the budget and floor. `mach_host_self` and `mach_timebase_info` need `#[allow(deprecated)]`
- [x] 1.2 Add `host.json`, `sublet host` and `sublet host set`, with default, `none` and refused-0 tests, and maximums above the budget counting as the budget
- [x] 1.3 Add run records, `runs.lock` and per-run lock files, with parse, bad-record and old-version tests
- [x] 1.4 Add the admission checks, with tests for each check, the shrunk grant, pressure levels, starting alone when nothing runs, and runs larger than the budget
- [x] 1.5 Add the waitlist order, small runs going ahead, the 10-minute rule counted across kept places, and one run per project and name, with concurrency tests across processes
- [x] 1.6 Add `run::exec`: inherited output, the caller's process group, passing on SIGTERM and SIGHUP, and exit codes, tested with and without a terminal, with a group SIGKILL, and with a sublet failure after the command started
- [x] 1.7 Add `sublet run` with `--wait` in `s`, `m` and `h`, the last check before giving up, `--no-wait`, the job variables, and nesting, including under an orphaned run
- [x] 1.8 Add kept places and taking them back, tested with SIGTERM, SIGKILL, `--wait` running out and a clock set back
- [x] 1.9 Add orphaned runs and taking back, in admission and in `reap`, by pid and start time, tested by killing `sublet` while its command runs and with a reused pid. Cleanup takes runs back holding only `runs.lock`
- [x] 1.10 Add the kqueue wakeup with the 2-second fallback and the random delay
- [x] 1.11 Add `sublet release --run` and `sublet runs`, and the Runs section in `sublet list`, with the long-run warning
- [x] 1.12 Test that version 0.3.0 still leases, lists and cleans up with `runs/`, `host.json` and `estimates.json` present. `version_0_3_0_works_beside_runs` uses `SUBLET_OLD` or a Homebrew `sublet` 0.3.0, and says on stderr that it was skipped when there is none: `SUBLET_OLD=/opt/homebrew/bin/sublet cargo test version_0_3_0 -- --nocapture`
- [x] 1.13 Test end to end with six `cargo test` runs in six worktrees on a fixed small budget
- [x] 1.14 Add the runs section to `src/rule.md`, change the storage section's cargo and npm examples to use `sublet run`, and test that `sublet setup --update` replaces an unchanged skill from 0.3.0
- [x] 1.15 README, including the new promise and the Limits lines

## 2. Measured sizes

- [ ] 2.1 Sample the process tree with `proc_pid_rusage`, converting CPU times with `mach_timebase_info`, and check the numbers against `/usr/bin/time -l`. Use the last sample to say once on stderr when the command exits while processes it started still run (decision 8)
- [ ] 2.2 Write the live footprint to the record every 10 seconds and on a 1 GB rise, and use it in admission
- [ ] 2.3 Add `estimates.json`, with sample limits, age, argument hashes and cold runs
- [ ] 2.4 Size runs from measurements, other worktrees and built-in sizes, and raise declared memory below the peak. A run that used 80% of its grant counts as what it asked for. Then say again in `src/rule.md` that Sublet learns each name's size, as the design's rule does
- [ ] 2.5 Show the estimate's source in `sublet runs`

## 3. Dashboard and notices

- [ ] 3.1 Add the runs thread and the `w` table to `sublet top`, tested at normal, minimum and small sizes, ASCII and `NO_COLOR`
- [ ] 3.2 Add the header part, the note line, the pressure line and the long-run warning
- [ ] 3.3 Add `r` on a run, with confirmation
- [ ] 3.4 Add the runs line to `sublet service status`
- [ ] 3.5 Add the waiting notification, with the 6-hour limit and names rule
- [ ] 3.6 Add `sublet run --nice N` and the host `nice` setting

## 4. Jobserver

- [ ] 4.1 Test whether cargo, rustc and make 4.4 on macOS honor a FIFO jobserver in `MAKEFLAGS` and `CARGO_MAKEFLAGS`
- [ ] 4.2 If they do, give each run a FIFO with one less token than its grant, removed when the run ends or is taken back, and change the `MAKEFLAGS` line in the run-leases spec to match

## 5. Finish

- [ ] 5.1 Run formatting, Clippy, tests and an OCR review
