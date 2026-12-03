## Context

Leases are keyed by worktree and name, so one lease can see several branches. Commit ancestry cannot show a merge: a new branch is an ancestor of `main` at once, and squash merges never are.

## Decisions

### 1. Merge ends a lease, idle still caps it
A merge lease has an idle lifespan of 30 days by default. Without a cap, closed pull requests and abandoned branches would never be cleaned up. The council chose this 2 to 1 over no cap.

### 2. Only one kind of evidence
A merged GitHub pull request with the recorded branch as its head, merged after tracking began, that contains the branch's latest commit. The commit at the last lease must be in it too, or come before the latest commit in local history. A rewritten branch therefore needs a new lease. When the branch was deleted, as `gh pr merge --delete-branch` does, its latest commit is the last one cleanup saw. Deletion itself proves nothing. An open pull request from the same branch name, a list that may be cut off, and any failure keep the folder. Sublet never fetches.

### 3. A quiet hour
A confirmed merge is recorded, and the folder is due after an hour without use. A `lease` call clears the confirmation. Deletion needs a new confirmation in the same cleanup. Under the lock, the record must be unchanged and the branch must have no newer commit. The project path must be missing or belong to the same repository. The worktree must be removed, on that branch, or on the default branch. The worktree's own Git folder shows its branch even after it was moved.

### 4. Nothing slow under the lock
`lease` reads local Git before taking the lock and uses no network. GitHub and ntfy requests run outside it. The last check under it runs a few local Git commands of at most 3 seconds each. Git, `lsof`, `gh`, `ps` and `curl` have time limits, and a timeout keeps folders.

### 5. The nearest agent
Nested agents inherit variables, so parent processes are checked first. A caller that cannot be identified keeps the last known name.

### 6. Secrets
The ntfy topic and token reach `curl` through standard input and are stored with mode 0600. Sublet stores no Git URL and no GitHub token.

### 7. One folder per confirmation
The dashboard passes the device, inode and birth time of the folder it showed. A lease without a record never takes over a folder that has files.

## Risks / Trade-offs

- Scheduled cleanup cannot use a token that exists only in a shell. Status reports it.
- Commits added and deleted between two cleanups, without a lease call, are not seen. Only disposable data is at stake.
- A pull request with 100 or more commits counts only when its head equals the branch's latest commit.
- A crash after deletion loses the message. The log has it.
