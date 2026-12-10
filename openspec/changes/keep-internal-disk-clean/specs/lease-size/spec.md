## ADDED Requirements

### Requirement: A max per lease
`sublet lease --max SIZE` SHALL store a size cap, kept by later calls that do not give it. The cap that applies SHALL be the smaller of the lease's own and its place's default.

#### Scenario: Agent asks for more
- **WHEN** an agent leases on the internal disk with `--max 500gb` and the internal default is 50 GB
- **THEN** the cap is 50 GB

### Requirement: Delete oversized folders
Cleanup SHALL delete a folder that is over its cap, not in use and unused for 15 minutes, with the reason "over its max of SIZE".

#### Scenario: Growing cargo target
- **WHEN** a lease on the internal disk reaches 70 GB and is unused for 20 minutes
- **THEN** cleanup deletes it

#### Scenario: Active build
- **WHEN** the folder is over its cap and was written 5 minutes ago
- **THEN** it stays, and `reap --dry-run --explain` says it is over its max

### Requirement: Warn before the cap
`sublet lease` SHALL warn when the folder's last measured size is at least 80% of its cap. `sublet list` and `sublet top` SHALL show the cap and when a folder is over it.

#### Scenario: Near the cap
- **WHEN** cleanup measured the folder at 42 GB and the cap is 50 GB
- **THEN** the next `lease` call warns on stderr, names `cargo clean --target-dir` with the folder's path, and still prints the path
