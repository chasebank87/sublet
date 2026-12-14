## ADDED Requirements

### Requirement: A floor for spaces
`sublet space add` and `sublet space set NAME` SHALL accept `--min-free SIZE|none`. The default SHALL be 1 GB. A new lease MUST NOT go to a space below its floor.

#### Scenario: Floor set
- **WHEN** a space has `--min-free 50gb` and 40 GB free
- **THEN** a new lease skips it and says it is below its floor

### Requirement: Pressure cleanup on spaces
After its normal pass, cleanup SHALL check each connected space. While a space's total is over its limit, or its free space is under its floor, cleanup SHALL delete folders there that are not in use and were last used over an hour ago, left folders first, then least recently used, until both are met. It MUST keep the process check and the folder identity check.

#### Scenario: Over the limit
- **WHEN** a space with a 500 GB limit holds 620 GB, and its two least recently used folders of 80 GB and 60 GB were last used 3 and 2 days ago
- **THEN** cleanup deletes both and logs "to bring NAME under its limit"

#### Scenario: In use
- **WHEN** the oldest folder on a space over its limit is open in a process
- **THEN** it stays and the next oldest goes

#### Scenario: Recently used
- **WHEN** every folder on a space over its limit was used in the last 20 minutes
- **THEN** none is deleted and `sublet service status` says the space is still over its limit

### Requirement: Safe on external disks
A space that does not answer in time SHALL be skipped. Each deletion SHALL be logged as "to free space on NAME" or "to bring NAME under its limit".

#### Scenario: Stalled disk
- **WHEN** a space's disk does not respond
- **THEN** nothing on it is deleted and the internal disk is cleaned as before
