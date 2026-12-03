## ADDED Requirements

### Requirement: Spaces in order
A new lease SHALL go to the first space that is available, below its limit and has 1 GB free, and otherwise to the sublet folder.

#### Scenario: Full space
- **WHEN** the first space is at its limit
- **THEN** a new lease goes to the next one, and existing leases keep their folders

### Requirement: Fall back
A renewal SHALL move when its space is not available or has less than 1 GB free, and SHALL say that the folder is new.

#### Scenario: Unplugged disk
- **WHEN** a lease is renewed while its disk is disconnected
- **THEN** it gets an empty folder in the next space

### Requirement: Absence is not deletion
Sublet MUST NOT forget or delete folders of a space whose ID cannot be read.

#### Scenario: Cleanup without the disk
- **WHEN** cleanup runs while a disk is disconnected, or another disk is at its path
- **THEN** its records stay and nothing at that path is deleted

### Requirement: Clean up what was left
The old folder of a moved lease SHALL be deleted after an hour without use, once its disk is available.

#### Scenario: Disk comes back
- **WHEN** the disk returns
- **THEN** the lease stays in its new folder, and the old one is deleted when due

### Requirement: Take over nothing
A space MUST be a new or empty folder on an APFS or Mac OS Extended disk.

#### Scenario: Folder with files
- **WHEN** a folder with files is added
- **THEN** it is refused and unchanged
