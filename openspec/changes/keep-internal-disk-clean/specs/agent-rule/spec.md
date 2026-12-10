## ADDED Requirements

### Requirement: The rule covers what filled the disk
The rule SHALL tell agents: a 1 day lifespan for build output, one cargo lease per worktree and what to do when `lease` warns about its max, `TMPDIR` from a lease for every test run, leases for throwaway clones and extra checkouts, no user Google Chrome in tests, Xcode DerivedData in a lease, no new Docker or VM storage, to stop and tell the user when `lease` fails, and to go on but tell the user when `lease` warns that the folder is on the internal disk. It SHALL stay short enough to read every session.

#### Scenario: Printed rule
- **WHEN** `sublet instructions` runs
- **THEN** it prints each of these points

#### Scenario: Installed skill
- **WHEN** a skill from the previous version is installed unchanged
- **THEN** `sublet setup --update` replaces it

### Requirement: The README explains the internal disk
The README SHALL describe `--max`, the settings of `local`, pressure cleanup, a separate APFS volume excluded from Time Machine with exact commands, and the macOS permission that the agent's app needs for external spaces.

#### Scenario: Setting up a volume
- **WHEN** a person follows the README section on a separate volume
- **THEN** they have a volume with a quota that Time Machine skips, added as a space
