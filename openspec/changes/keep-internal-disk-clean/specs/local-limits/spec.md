## ADDED Requirements

### Requirement: Settings for the internal disk
`sublet space set local` SHALL set a limit, a free-space floor and a per-lease max for the sublet folder. Each takes a size or `none`. The defaults SHALL be: a floor of 10% of the disk or 100 GB, whichever is smaller; a limit of 100 GB while any space exists, and none otherwise; a max of 50 GB. Existing `spaces.json` files without these settings SHALL keep working.

#### Scenario: Old settings file
- **WHEN** `spaces.json` has no `local` object
- **THEN** it loads, and the defaults apply

#### Scenario: Priority
- **WHEN** someone runs `sublet space set local --priority 1`
- **THEN** it fails, because `local` always comes last

### Requirement: Refuse below the floor
A lease in the sublet folder MUST fail while the internal disk has less free space than the floor. The error SHALL name the free space, the floor and why each space was passed over.

#### Scenario: Nearly full disk
- **WHEN** the internal disk is below its floor and no space has room
- **THEN** `sublet lease` prints nothing on stdout and exits with an error

### Requirement: Refuse new leases at the limit
A new lease MUST NOT go to the sublet folder while its leases use the limit or more. A renewal SHALL keep its folder.

#### Scenario: Limit reached
- **WHEN** leases on the internal disk use more than the limit and the space is blocked
- **THEN** a new lease fails, and an existing one is renewed

### Requirement: Pressure cleanup
When the internal disk is below its floor or over its limit, cleanup SHALL delete leases in the sublet folder that are not in use and were last used over an hour ago, left folders first, then least recently used, until the bytes it deleted cover the gap. Each SHALL be logged with its own reason.

#### Scenario: Below the floor
- **WHEN** cleanup runs below the floor, with one lease used 3 days ago and one used 10 minutes ago
- **THEN** it deletes the older one and keeps the recent one

#### Scenario: Snapshots hold the space
- **WHEN** deleting a folder does not raise the free space at once
- **THEN** cleanup still stops once the deleted bytes cover the gap
