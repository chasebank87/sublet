## ADDED Requirements

### Requirement: Measure each run
Sublet SHALL sample the command and every process under it every 2 seconds, sum their `ri_phys_footprint`, keep the peak, and work out cores used from CPU times converted with `mach_timebase_info`. It SHALL write the live footprint to the run's record every 10 seconds, and at once when it rises by over 1 GB.

#### Scenario: Link step
- **WHEN** a run's footprint goes from 3 GB to 8 GB between two samples
- **THEN** its record shows 8 GB within 2 seconds

### Requirement: Size the next run
A run's size SHALL come from the first of: flags or `--size`; measured runs with this project and name; measured runs with this name and program in other projects; the built-in size for its program; the host default. Declared memory below the measured peak SHALL be raised to it, with a note on stderr. A measured run that used at least 80% of its grant SHALL count as the cores it asked for.

#### Scenario: Learned
- **WHEN** the last 5 `cargo` runs here asked for 6 cores, used most of them, and peaked at about 7.8 GB
- **THEN** the next run asks for 6 cores and 9 GB, and `sublet runs` says "measured over 5 runs"

#### Scenario: Shrunk grant
- **WHEN** a `cargo` run asked for 6 cores, got 4 and used all 4
- **THEN** the next run still asks for 6

#### Scenario: New worktree
- **WHEN** a new worktree runs `sublet run --name cargo -- cargo test` for the first time and other worktrees have measured `cargo`
- **THEN** it uses their measurements

#### Scenario: Asks for too little
- **WHEN** an agent asks for `--memory 4gb` and the measured peak is 9 GB
- **THEN** the run asks for 9 GB and stderr says why

### Requirement: What is learned
Each key SHALL keep its last 8 samples, dropping those older than 30 days. Runs under 5 seconds and runs that sublet ended MUST NOT be recorded. Full arguments MUST NOT be stored, only a hash of them.

#### Scenario: Cache hit
- **WHEN** a run takes 2 seconds
- **THEN** `estimates.json` does not change

#### Scenario: Damaged file
- **WHEN** `estimates.json` cannot be read
- **THEN** runs use the built-in or default sizes and still start
