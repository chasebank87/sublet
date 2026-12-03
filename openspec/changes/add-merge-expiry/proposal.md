## Why

A finished branch's build folder stays on disk for its full idle lifespan. Scheduled deletion is silent, and nothing shows which agent made a folder. A council of three models reviewed the project, voted on changes and reproduced several bugs.

## What Changes

- `sublet lease --until merge` also ends a lease after the branch's pull request merges.
- `sublet notify` sends one ntfy message after a cleanup that deleted folders.
- `top` and `list` show the agent that leased each folder, and missing projects.
- `release --name`, `reap --dry-run --explain`, a bounded readable log, and a service status that shows failures.
- Fixes for wrong deletions, blocked leases, false reports and stale dashboard data.
- A macOS CI workflow.

## Capabilities

### New Capabilities

- `merge-expiry`: ending a lease after its branch is merged.
- `notifications`: telling a person what cleanup deleted.
- `lease-agent`: recording which agent leased a folder.
- `cleanup-fixes`: rules that correct earlier behavior.

### Modified Capabilities

None. The earlier change is not archived yet.

## Impact

Records gain optional fields that 0.1.0 cannot read. `gh` and `curl` run during cleanup when these features are on. No new crates.
