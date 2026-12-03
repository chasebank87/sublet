## ADDED Requirements

### Requirement: End a lease after a merge
`sublet lease --until merge` SHALL record the checked-out branch, and cleanup SHALL end the lease after GitHub confirms that a pull request containing the branch's latest commit was merged since tracking began. That commit MUST follow the commit at the last lease, or the pull request MUST contain both. The idle lifespan SHALL still apply and default to 30 days.

#### Scenario: Merged
- **WHEN** the merge is confirmed and the folder is unused for an hour
- **THEN** cleanup deletes the folder after its usual checks

#### Scenario: No proof
- **WHEN** no merged pull request contains those commits, one from the branch is open, or GitHub cannot be asked
- **THEN** the folder stays until its idle lifespan ends

#### Scenario: Another branch
- **WHEN** the worktree has another branch checked out that is not the default branch, or another repository took its place
- **THEN** the folder stays

#### Scenario: Cannot be tracked
- **WHEN** HEAD is detached, the branch is the default branch, or there is no github.com remote
- **THEN** `lease` succeeds with a warning and the idle lifespan applies

#### Scenario: Deleted branch
- **WHEN** the branch was deleted
- **THEN** only a merged pull request with the last recorded commits ends the lease

### Requirement: Keep leasing fast
`lease` MUST NOT use the network, and cleanup MUST NOT ask GitHub while it holds the store lock.

#### Scenario: Slow answer
- **WHEN** GitHub does not answer
- **THEN** other `lease` calls are not delayed
