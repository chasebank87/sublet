## ADDED Requirements

### Requirement: A budget from the Mac
Sublet SHALL work out a budget of `cores - max(2, ceil(cores / 8))` cores, at least 1, and `RAM - max(8 GB, 25% of RAM)` of memory, at least 1 GB, and a memory floor of `max(2 GB, 5% of RAM)`, from `hw.logicalcpu` and `hw.memsize`. Each value SHALL be read with no child process.

#### Scenario: A 16-core, 64 GB Mac
- **WHEN** `sublet host` runs on a Mac with 16 cores and 64 GB and no settings
- **THEN** it shows a budget of 14 cores and 48 GB, and a floor of 3.2 GB

#### Scenario: An 18-core, 128 GB Mac
- **WHEN** `sublet host` runs on a Mac with 18 cores and 128 GB and no settings
- **THEN** it shows a budget of 15 cores and 96 GB, and a floor of 6.4 GB

### Requirement: Host settings
`sublet host set` SHALL take `--cpu`, `--memory`, `--max-cpu`, `--max-memory`, `--default-cpu`, `--default-memory` and `--nice`. Each SHALL accept `none` where turning it off makes sense, and MUST refuse 0. Settings SHALL be saved in `host.json`, where a missing field means the default and `null` means none. `spaces.json` MUST NOT change.

#### Scenario: Lower the budget
- **WHEN** the user runs `sublet host set --cpu 8`
- **THEN** no more than 8 cores are granted to running runs at once

#### Scenario: No memory budget
- **WHEN** the user runs `sublet host set --memory none`
- **THEN** runs are limited by live free memory, the floor and pressure only

### Requirement: Agents cannot raise the maximums
A run's cores MUST NOT exceed `max-cpu`, and its memory MUST NOT exceed `max-memory`. A request above them SHALL be cut to them with a note on stderr. A maximum set above the budget SHALL count as the budget.

#### Scenario: Asks for more
- **WHEN** `max-cpu` is 14 and an agent runs `sublet run --cpu 20 -- cargo build`
- **THEN** stderr says it asked for 20 cores and gets at most 14

#### Scenario: Maximum above the budget
- **WHEN** the budget is 8 cores and `max-cpu` is 14
- **THEN** no run gets more than 8 cores

### Requirement: Memory pressure
Sublet SHALL read `kern.memorystatus_vm_pressure_level` before each start. At warn, the live memory check SHALL use twice the floor. At critical, no run SHALL start.

#### Scenario: Warn
- **WHEN** pressure is warn, the floor is 6.4 GB, free memory is 20 GB and a waiting run needs 9 GB
- **THEN** it waits, because 20 - 12.8 is less than 9, and stderr says memory pressure is high

#### Scenario: Critical
- **WHEN** pressure is critical
- **THEN** every waiting run keeps waiting, and `sublet host` shows the pressure
