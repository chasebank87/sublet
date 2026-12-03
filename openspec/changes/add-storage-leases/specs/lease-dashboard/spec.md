## ADDED Requirements

### Requirement: Show a dashboard
The system SHALL provide `sublet top`, a full-screen view of every lease's project, name, size, last use, time until due and status, with total leased size and free disk space. Loading SHALL NOT block input or renew leases, and data SHALL refresh every 5 seconds.

#### Scenario: Large folders
- **WHEN** sizes take time to measure
- **THEN** the dashboard still responds to keys and shows sizes when ready

#### Scenario: No leases
- **WHEN** no leases exist
- **THEN** the dashboard says so and shows how to create one

#### Scenario: Not a terminal
- **WHEN** standard input or output is not a terminal
- **THEN** the command exits non-zero and suggests `sublet list`

### Requirement: Manage leases from the dashboard
The dashboard SHALL let the user select a lease, sort, change its lifespan and release it, using the same rules as the commands. Release MUST require confirmation. A lifespan change counts as use.

#### Scenario: Release
- **WHEN** the user presses `r` and confirms
- **THEN** the lease selected when `r` was pressed is released, or the reason it was kept is shown

#### Scenario: Cancel
- **WHEN** the user cancels a release or lifespan edit
- **THEN** nothing changes

#### Scenario: Refresh while selected
- **WHEN** rows reorder during a refresh
- **THEN** the same lease stays selected

### Requirement: Work in any terminal
The dashboard SHALL restore the terminal after normal exit, error, panic or interrupt, remain usable at 60 by 15 cells, show a resize message when smaller, and respect `NO_COLOR`. Status MUST NOT depend on color alone. Control characters in project and lease names MUST NOT reach the terminal from any human-readable output.

#### Scenario: Small terminal
- **WHEN** the terminal is smaller than 60 by 15
- **THEN** a resize message is shown and quitting still works

### Requirement: Show the brand safely
The system SHALL provide a Unicode and an ASCII mark. It SHALL use ASCII when the locale is not UTF-8 or `SUBLET_ASCII` is set, and MUST NOT print a mark in `lease` standard output.

#### Scenario: ASCII terminal
- **WHEN** `LC_ALL=C` is set
- **THEN** dashboard output, including marks and borders, is ASCII
