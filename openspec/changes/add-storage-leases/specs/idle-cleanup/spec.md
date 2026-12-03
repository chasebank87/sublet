## ADDED Requirements

### Requirement: Determine last use
The system SHALL use the latest of the last `lease` call and the modification and access times of files in the folder, and the change times of the folder and everything in it. It MUST NOT follow symlinks and MUST ignore times more than five minutes in the future.

#### Scenario: Use without a new lease call
- **WHEN** a tool writes to a file or executes a binary in the folder
- **THEN** that activity restarts the idle lifespan

#### Scenario: Old files moved in
- **WHEN** files with old times are moved or copied into the folder
- **THEN** that restarts the idle lifespan

#### Scenario: Future time
- **WHEN** a file is dated next year
- **THEN** that time does not extend the lease

### Requirement: Delete idle folders
The system SHALL provide `sublet reap`, which deletes each folder unused for longer than its lifespan and then its record. It SHALL log the path and size.

#### Scenario: Idle
- **WHEN** a 2-day folder was last used 49 hours ago and no process uses it
- **THEN** the folder is deleted

#### Scenario: Recently used
- **WHEN** a 2-day folder was last used 47 hours ago
- **THEN** it is kept

#### Scenario: Process using it
- **WHEN** a process has an executable, working directory, open file or memory-mapped file in an idle folder
- **THEN** the folder is kept

#### Scenario: Idle database
- **WHEN** a database server runs with its data in a leased folder and receives no queries for longer than the lifespan
- **THEN** the folder is kept while the server holds its files open

### Requirement: Delete only leased folders
The system MUST delete only a direct child of its leases directory that has a valid matching record and is not a symlink. It MUST keep and report anything it cannot verify.

#### Scenario: Invalid record
- **WHEN** a record cannot be parsed or its path is outside the leases directory
- **THEN** nothing is deleted for it and other leases are still processed

#### Scenario: Symlink inside
- **WHEN** an idle folder contains a symlink to another directory
- **THEN** the link is removed and its destination is untouched

### Requirement: Coordinate leasing and deletion
The system SHALL repeat all checks and rename the folder into trash under the lock used by `lease`. Later reaps SHALL finish interrupted removals.

#### Scenario: Lease during reap
- **WHEN** `lease` and `reap` target the same folder concurrently
- **THEN** either the lease is renewed and kept, or `lease` returns a new, empty folder after the rename

#### Scenario: Crash after rename
- **WHEN** reaping stops after the rename
- **THEN** the next reap removes the trash entry, and any record without a folder is removed once idle

### Requirement: Preview
The system SHALL support `sublet reap --dry-run`, which changes nothing.

#### Scenario: Preview
- **WHEN** a user runs a dry run
- **THEN** folders that would be deleted are listed and kept

### Requirement: Schedule
The system SHALL provide `sublet service install`, `status` and `uninstall` for a LaunchAgent that reaps every 15 minutes.

#### Scenario: Not installed
- **WHEN** `lease` runs without the service installed
- **THEN** it succeeds and warns on standard error

### Requirement: Keep system readers out
The system SHALL mark the data root as a cache and exclude it from Spotlight and Time Machine.

#### Scenario: First use
- **WHEN** the data root is created
- **THEN** it has `CACHEDIR.TAG` and `.metadata_never_index`, and a Time Machine exclusion is requested
