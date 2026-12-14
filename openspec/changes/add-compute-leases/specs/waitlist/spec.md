## ADDED Requirements

### Requirement: Who may start
Orphaned runs count as running here. A run asking for `c` cores SHALL start only when its memory fits the budget beside the running runs' `max(estimate, live footprint)`; free memory, less what running runs are expected to grow into, less the floor, is at least its memory; the pressure level allows it; and at least `max(1, ceil(c / 2))` cores are free. It SHALL get `min(c, free)` cores.

#### Scenario: Not enough free memory
- **WHEN** a run needs 9 GB, 14 GB is free, running runs are expected to grow by 5 GB and the floor is 3.2 GB
- **THEN** it waits and stderr says it needs about 9 GB and 5.8 GB is free once running runs grow

### Requirement: Deciding under its own lock
Each decision MUST be made under `runs.lock` from records and host numbers read under that lock, and MUST NOT take `~/.sublet/lock`.

#### Scenario: Two runs at once
- **WHEN** two runs that each fit alone, but not together, ask at the same moment
- **THEN** one starts and the other waits

#### Scenario: Cleanup running
- **WHEN** cleanup holds `~/.sublet/lock` for a minute
- **THEN** runs still start and end

### Requirement: Starting alone
When no run is running, the first run in line SHALL skip the free memory check unless pressure is critical, and say on stderr that it is starting alone.

#### Scenario: Too big for free memory
- **WHEN** nothing runs, the first run in line needs 40 GB, the budget is 48 GB, and 22 GB is free above the floor
- **THEN** it starts and stderr says it is starting alone

### Requirement: First come, first served
Waiting runs SHALL start in the order they joined the waitlist. A later run MAY go ahead only when it fits, asks for at most 1 core and 1 GB, and the first run in line has waited under 10 minutes. That wait SHALL count from when the run first joined, including the time before a kept place was taken back. Runs with the same project and name SHALL start one at a time.

#### Scenario: Small run goes ahead
- **WHEN** the first run waits for 6 cores, 1 core is free, and a run with `--size small` joins
- **THEN** the small run starts

#### Scenario: Long wait
- **WHEN** the first run has waited 10 minutes
- **THEN** no later run starts before it

#### Scenario: Waiting across retries
- **WHEN** a run waited 9 minutes and exited 75, and the agent ran the same command 30 seconds later
- **THEN** a minute after that, no later run goes ahead of it

#### Scenario: Same worktree
- **WHEN** two runs named `cargo` in the same worktree ask at once and room is free for both
- **THEN** the second starts after the first ends

#### Scenario: Larger than the Mac
- **WHEN** a run asks for 200 GB and the budget is 48 GB
- **THEN** it is cut to 48 GB, says so, and starts when it is first in line and nothing else runs

### Requirement: Wait limits
`--wait` SHALL default to 9 minutes and take a whole number with `s`, `m` or `h`, up to `24h`. `--no-wait` SHALL not wait. Before it gives up, a run SHALL check for room once more. While waiting, sublet SHALL print its place on stderr when it starts waiting and at most every 30 seconds after.

#### Scenario: Time runs out
- **WHEN** a run is still #1 after 9 minutes
- **THEN** it exits 75 and says nothing ran and that running the same command within 2 minutes keeps its place

#### Scenario: Short wait
- **WHEN** an agent runs `sublet run --wait 30s -- cargo test`
- **THEN** sublet waits up to 30 seconds

#### Scenario: The Mac slept
- **WHEN** a run is waiting, the Mac sleeps for an hour, and there is room when it wakes
- **THEN** the run starts instead of exiting 75

### Requirement: Kept places
A waiting run whose wait ended by `--wait`, a signal or the death of its process SHALL keep its place for 2 minutes. A kept place MUST count nothing and MUST NOT hold up other runs. A new run with the same project, name and arguments in that time SHALL take the place back. A kept place not taken back SHALL be deleted after 2 minutes. Times in records SHALL be wall-clock seconds, and a time in the future SHALL be set to now.

#### Scenario: Tool timeout
- **WHEN** an agent's tool kills a run that is #2 and the agent runs the same command 40 seconds later
- **THEN** the new run is #2 again, or better if a run ahead of it started

#### Scenario: Other agent
- **WHEN** a different project runs the same command within 2 minutes
- **THEN** it joins at the back

#### Scenario: Clock set back
- **WHEN** the clock moves back an hour while a place is kept
- **THEN** the place is deleted about 2 minutes later, not 62

### Requirement: Fast wakeup
A waiting run SHALL check again when anything in `runs/` changes, and at least every 2 seconds. It MUST NOT hold `runs.lock` while it sleeps, and SHALL wait a random 0 to 50 ms after it wakes before it takes `runs.lock`.

#### Scenario: A run ends
- **WHEN** the run holding the cores the first run needs ends
- **THEN** the first run starts within half a second
