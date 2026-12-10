## ADDED Requirements

### Requirement: Projects that are gone
A lease whose project folder is gone SHALL be due an hour after its last use, with the reason "its project is gone". `sublet top` SHALL show the same time left. A project on a disk under `/Volumes` that is not mounted MUST NOT count as gone.

#### Scenario: Worktree deleted
- **WHEN** a worktree is deleted and its lease, with a 7 day lifespan, was last used 2 hours ago
- **THEN** cleanup deletes the folder

#### Scenario: Dashboard
- **WHEN** a lease's project is gone and it was last used 2 hours ago
- **THEN** `sublet top` shows it as due, as cleanup sees it

#### Scenario: Unplugged project disk
- **WHEN** the project is on `/Volumes/SSD` and that disk is not mounted
- **THEN** the normal lifespan applies

### Requirement: Detached HEAD after a merge
A detached HEAD MUST NOT block a merge deletion when it contains the merged tip and a branch, remote branch or tag contains it. Other detached HEADs SHALL keep blocking.

#### Scenario: Parked on main
- **WHEN** the branch was merged and the worktree is detached at `origin/main`, which contains the tip
- **THEN** the folder is deleted after the quiet hour

#### Scenario: Detached work
- **WHEN** the detached HEAD has a commit that no ref contains
- **THEN** the folder stays

### Requirement: Older sublet programs
A process whose program file is named `sublet` and whose command is `sublet` SHALL count as sublet. Its read-only folder handles MUST NOT count as use.

#### Scenario: Dashboard from before an upgrade
- **WHEN** `sublet top` from version 0.2.5 is measuring a folder while 0.2.6 cleans up
- **THEN** cleanup does not report the folder as in use by sublet
