## ADDED Requirements

### Requirement: Run a command under a lease
`sublet run [--name NAME] [--cpu N] [--memory SIZE] [--size small|medium|large] [--wait DURATION | --no-wait] [--nice N] -- COMMAND` SHALL wait until the run may start, start the command with stdin, stdout and stderr inherited, and end the run when the command exits. Sublet MUST NOT write to stdout, and MUST NOT change the command's arguments.

#### Scenario: Output untouched
- **WHEN** an agent runs `sublet run -- cargo test` and room is free
- **THEN** stdout holds only cargo's output, and the run is gone from `sublet runs` once cargo exits

#### Scenario: Default name
- **WHEN** `--name` is not given and the command is `cargo test`
- **THEN** the run's name is `cargo`, and inside a leased folder the project and name come from that lease

### Requirement: Exit codes
`sublet run` SHALL exit with the command's code, or 128 plus the signal that ended it. It SHALL exit 75 when `--wait` ran out, `--no-wait` found no room or the run was taken off the waitlist; 125 when sublet failed; 126 when the command cannot run; 127 when it was not found; and 129, 130, 131 or 143 when SIGHUP, SIGINT, SIGQUIT or SIGTERM withdrew a waiting run. When sublet chooses the code, its last stderr line SHALL say why.

#### Scenario: Tests fail
- **WHEN** the command exits 101
- **THEN** `sublet run` exits 101 and prints nothing more

#### Scenario: Not found
- **WHEN** the command is `carg test`
- **THEN** `sublet run` exits 127, takes no lease, and says the program was not found

### Requirement: Sublet failures after the start
Once the command has started, a failure in sublet MUST NOT stop it or change its exit code.

#### Scenario: Record write fails
- **WHEN** sublet cannot update the run's record while cargo runs
- **THEN** stderr says so, cargo keeps running, and `sublet run` exits with cargo's code

### Requirement: The grant reaches the tools
The command SHALL get `SUBLET_RUN`, `SUBLET_CPU` and `SUBLET_MEMORY`, and `CARGO_BUILD_JOBS`, `NEXTEST_TEST_THREADS`, `CMAKE_BUILD_PARALLEL_LEVEL` and `MAKEFLAGS=-jN` set to the granted cores. A variable the caller already set MUST be kept.

#### Scenario: Shrunk grant
- **WHEN** a run asks for 6 cores and 4 are free
- **THEN** it starts with `SUBLET_CPU=4` and `CARGO_BUILD_JOBS=4`

#### Scenario: Caller's choice
- **WHEN** the caller set `CARGO_BUILD_JOBS=2`
- **THEN** the command sees 2

### Requirement: Signals
The command SHALL stay in the caller's process group. While it runs, sublet SHALL ignore SIGINT and SIGQUIT and SHALL pass SIGTERM and SIGHUP on to the command.

#### Scenario: Agent stops the run
- **WHEN** the agent's tool sends SIGTERM to `sublet run` while cargo runs
- **THEN** cargo gets SIGTERM, and `sublet run` exits 143 after cargo ends

#### Scenario: Tool kills the group
- **WHEN** an agent's tool times out and sends SIGKILL to its process group while cargo runs under `sublet run`
- **THEN** cargo dies with `sublet`, and the next admission pass takes the run back

#### Scenario: Person presses Ctrl-C
- **WHEN** a person runs `sublet run -- cargo test` in a terminal and presses Ctrl-C
- **THEN** cargo stops, and the terminal works normally afterwards

### Requirement: Nested runs
When `SUBLET_RUN` names a run whose lock is held, or an orphaned run whose command is an ancestor of this process, an inner `sublet run` SHALL join the outer grant. It MUST NOT wait and MUST NOT add a record.

#### Scenario: A script runs sublet again
- **WHEN** `sublet run -- ./ci.sh` holds 6 cores and `ci.sh` runs `sublet run -- cargo test`
- **THEN** the inner run starts at once with `SUBLET_CPU=6`

#### Scenario: Outer sublet killed
- **WHEN** the `sublet` running `ci.sh` is killed with SIGKILL and `ci.sh` then runs `sublet run -- cargo test`
- **THEN** the inner run starts at once with the outer grant

### Requirement: Crash recovery
Each run SHALL hold its own lock file while its `sublet` process lives, opened close-on-exec. A running run whose `sublet` process is gone SHALL count while its command, or a process from its last sample, is alive with the same start time, and SHALL be taken back once none is. A record that cannot be read MUST be kept, and SHALL count at the default size while its lock is held. Cleanup SHALL take runs back while it holds only `runs.lock`, never with `~/.sublet/lock`.

#### Scenario: Sublet killed, build goes on
- **WHEN** `sublet run` is killed with SIGKILL while cargo keeps compiling
- **THEN** the run shows as orphaned and still counts its cores and memory until cargo ends

#### Scenario: Processes gone
- **WHEN** none of an orphaned run's processes is alive
- **THEN** the next admission pass or cleanup takes it back and `reap.log` says so

#### Scenario: Pid reused
- **WHEN** an orphaned run's command pid now belongs to a new process with a different start time
- **THEN** that process does not keep the run

#### Scenario: Restart
- **WHEN** the Mac restarts with 3 runs recorded
- **THEN** the first `sublet run` afterwards takes all 3 back

### Requirement: Lower priority
`sublet run --nice N` SHALL set the command's priority to N, from 1 to 20, before it starts. Without the flag, the host `nice` setting SHALL apply, and without either the priority SHALL not change.

#### Scenario: Host setting
- **WHEN** the host `nice` is 10 and an agent runs `sublet run -- cargo test`
- **THEN** cargo runs at priority 10

### Requirement: End a run
`sublet release --run [ID | --name NAME]` SHALL send SIGTERM to a running or orphaned run's command and the processes under it, never to their process group, and SIGKILL after 10 seconds. On a waiting or kept run it SHALL remove the run from the waitlist. Folder leases MUST NOT change.

#### Scenario: Waiting run released
- **WHEN** the user releases a run that is #2 on the waitlist
- **THEN** that `sublet run` exits 75 and says it was taken off the waitlist
