## ADDED Requirements

### Requirement: Say why a lease is on the internal disk
When a lease ends up in the sublet folder while storage spaces exist, `sublet lease` SHALL print why each space was passed over. Sublet SHALL also write it to `reap.log` at most once an hour per lease, and send it through notifications at most once every 6 hours.

#### Scenario: New lease while a space is blocked
- **WHEN** a new lease goes to the sublet folder because macOS blocks the only space
- **THEN** stderr says the folder is on the internal disk and that the space is blocked by macOS for the app, and `reap.log` gets one line

#### Scenario: Build loop
- **WHEN** an agent calls `lease` 50 times in an hour for the same lease on the internal disk
- **THEN** `reap.log` gets one line and at most one notification is sent

### Requirement: Retry a stalled space
A space check that does not respond SHALL be tried once more after 2 seconds before the space is passed over. Other failures SHALL NOT be retried.

#### Scenario: Short stall
- **WHEN** the lease's space stalls on the first check and answers on the second
- **THEN** the lease keeps its folder on that space

### Requirement: A measuring error is not full
Sublet SHALL decide whether a limited space has room from the disk's used space first, then from a total cached within 2 hours, and only then by measuring. A measuring error or timeout MUST NOT make a space count as full.

#### Scenario: Slow folder
- **WHEN** one folder on a limited space cannot be measured within the time limit, and the disk is far from full
- **THEN** a new lease still goes to that space

### Requirement: Move off the internal disk
A lease in the sublet folder SHALL move to the first space with room at its next `lease` call, unless a process uses its folder or it holds a git checkout. `sublet lease` SHALL print the old folder's path. The old folder SHALL be deleted after an hour without use. A folder that the lease left on that space earlier SHALL be taken back with its files.

#### Scenario: Space comes back
- **WHEN** a space was blocked, a lease went to the internal disk, and the space works again
- **THEN** the next `lease` call prints the folder on the space, and cleanup deletes the internal copy after an hour without use

#### Scenario: Build still running
- **WHEN** a process has a file open in the lease's internal folder
- **THEN** the lease stays there for now

#### Scenario: Extra checkout
- **WHEN** the lease's internal folder has `wt/.git` and a space works again
- **THEN** the lease stays on the internal disk, and stderr says why
