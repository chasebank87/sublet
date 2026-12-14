## ADDED Requirements

### Requirement: List runs
`sublet runs` SHALL print running runs, then the waitlist in order, one block per run with its ticket, project, name, program, agent, cores, memory, state and place, time held or waited, and the estimate's source. `sublet list` SHALL print the same blocks after the folders.

#### Scenario: Two running, one waiting
- **WHEN** 2 runs are running and 1 is waiting
- **THEN** `sublet runs` shows the 2 running first and the third as "waiting #1"

### Requirement: Runs in the dashboard
`w` in `sublet top` SHALL switch the table between folders and runs. The header SHALL show cores and memory in use and the number waiting, and SHALL drop that part first when it does not fit. `r` on a run SHALL ask before it ends the run. Reading runs MUST NOT block drawing.

#### Scenario: Small window
- **WHEN** `sublet top` is 60 by 15 and shows runs
- **THEN** the table, status and key line fit without overlap

#### Scenario: End from the dashboard
- **WHEN** the user presses `r` on a running cargo run and confirms
- **THEN** cargo gets SIGTERM and the run leaves the table

### Requirement: Long runs stand out
A run held for over 2 hours SHALL show its time as a warning in `sublet top` and `sublet runs`.

#### Scenario: Dev server
- **WHEN** an agent wrapped a dev server that has run for 3 hours
- **THEN** its time shows as a warning

### Requirement: Status and notifications
`sublet service status` SHALL show how many runs are running and waiting, the longest wait, and how many runs cleanup took back in the last day. With notifications on, sublet SHALL send one message when the first run in line has waited 30 minutes, at most once every 6 hours, with names only when names are on.

#### Scenario: Long wait
- **WHEN** the first run in line has waited 31 minutes and no such message went out in 6 hours
- **THEN** one message is sent
