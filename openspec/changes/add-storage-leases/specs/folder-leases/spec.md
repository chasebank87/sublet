## ADDED Requirements

### Requirement: Lease a folder
The system SHALL provide `sublet lease [--idle <duration>] [--name <name>]`, which ensures a folder under the data root exists, records it as used now, and prints only its absolute path to standard output. A new lease SHALL default to 7 days.

#### Scenario: New lease
- **WHEN** an agent runs `sublet lease --idle 2d`
- **THEN** an empty folder exists and its path is the only standard output

#### Scenario: Failure
- **WHEN** the folder or record cannot be created
- **THEN** the command exits non-zero with nothing on standard output

### Requirement: Keep leased data private
The data root and its folders MUST be accessible only to their owner.

#### Scenario: Permissions
- **WHEN** a folder is leased
- **THEN** the data root and the folder have mode 0700

### Requirement: Reuse a lease
The system SHALL identify a lease by worktree root, or current directory outside Git, and name. A repeated request SHALL return the same path and renew it.

#### Scenario: Repeated or concurrent request
- **WHEN** two requests use the same worktree and name
- **THEN** both return the same path and the existing contents are kept

#### Scenario: Different worktrees or names
- **WHEN** requests differ in worktree or name
- **THEN** they return different paths

#### Scenario: After cleanup
- **WHEN** a lease is requested again after its folder was deleted
- **THEN** the same path is returned as a new, empty folder

#### Scenario: Lifespan change
- **WHEN** a repeated request gives a different `--idle`
- **THEN** the new lifespan applies, and omitting `--idle` keeps the existing one

### Requirement: Parse lifespans
The system SHALL accept a positive integer followed by `m` (minutes), `h`, `d`, `w` or `mo` (30 days), from 15 minutes to 365 days.

#### Scenario: Valid lifespan
- **WHEN** the lifespan is `2mo`
- **THEN** it is 60 days

#### Scenario: Invalid lifespan
- **WHEN** the lifespan is `5m`, `0h` or `forever`
- **THEN** the command fails, names the accepted values and changes nothing

### Requirement: List leases
The system SHALL provide `sublet list`, showing each lease's ID, project, name, path, size, lifespan and last use, without renewing any lease.

#### Scenario: List
- **WHEN** a user runs `sublet list`
- **THEN** all leases are shown and no last-used time changes

### Requirement: Release a lease
The system SHALL provide `sublet release <id>`, which deletes a folder now unless a process is using it.

#### Scenario: In use
- **WHEN** a process has a file open in the folder
- **THEN** the command fails and deletes nothing
