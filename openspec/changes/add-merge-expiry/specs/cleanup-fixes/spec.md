## ADDED Requirements

### Requirement: Delete only what was leased and confirmed
A lease without a record MUST NOT take over a folder that has files. A dashboard confirmation MUST apply only to the folder it showed.

#### Scenario: Replaced folder
- **WHEN** a lease is released and leased again while a confirmation is open
- **THEN** confirming deletes nothing

### Requirement: Do not block on or count itself
Process checks SHALL end after 10 seconds and keep folders. Folders that Sublet opens to measure MUST NOT count as use.

#### Scenario: Stalled check
- **WHEN** `lsof` does not finish
- **THEN** folders are kept and waiting `lease` calls continue

### Requirement: Renew from inside
`lease` inside a leased folder SHALL use that lease's project, and its name when none is given, unless a repository was cloned there.

#### Scenario: Linked output folder
- **WHEN** `lease` runs in a linked folder
- **THEN** the same path is returned

### Requirement: Report the truth
Cleanup SHALL distinguish deleted folders, records without folders, and folders left in the trash. A dry run MUST NOT create a store. The service status SHALL report a missing program, a failed run and the last finished run.

#### Scenario: Missing folder
- **WHEN** the folder of an idle record is already gone
- **THEN** it is reported as forgotten and not as deleted
