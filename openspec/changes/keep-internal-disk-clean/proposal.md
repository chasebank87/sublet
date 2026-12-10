## Why

On 2026-12-09 the internal 4 TB disk reached 3.5 TB used while the external space had 1.6 TB free. Sublet held 560 GB of it in 37 leases. The causes:

- macOS denied the agent's app access to the external space several times, and the USB disk sometimes stalled past 10 seconds. Each time, the lease started over on the internal disk, and a new lease went there without any message.
- A lease on the internal disk never moved back.
- A space with a limit counted as full whenever one of its folders took too long to measure.
- The internal disk had no limit and no free-space floor, and cleanup only looked at time. One cargo target grew to 611 GB within its 3 day lifespan.
- Leases whose project was deleted waited out their full lifespan.
- A worktree parked on a detached HEAD after the merge blocked the deletion that the merge should start.
- A `sublet top` started from an older installed version counted as use and blocked cleanup.
- The rule did not cover build lifespans, cargo growth, test temp folders, extra checkouts, browsers in tests, Xcode or Docker.

## What Changes

- A lease that lands on the internal disk while spaces exist says why, on stderr, in `reap.log` and through notifications.
- A space check that stalls is tried again before Sublet gives up on the space.
- A measuring error no longer makes a space count as full. Sublet uses free space and cached totals first.
- A lease on the internal disk moves back to the first space with room at its next `lease` call, when nothing is using it.
- The internal disk gets a limit, a free-space floor and a per-lease max, set with `sublet space set local`. Leasing below the floor fails. Cleanup deletes unused leases, oldest first, to get back above the floor or under the limit.
- `sublet lease --max SIZE` caps one lease. Cleanup deletes an oversized lease once it is unused for 15 minutes.
- A lease whose project is gone is deleted an hour after its last use.
- A detached HEAD that contains the merged commit does not block deletion.
- Any sublet program, of any version, that only opens folders to measure them is not use.
- `t` in `sublet top` terminates folders unused for a time the user enters, after a preview and a confirmation.
- The rule and README cover the gaps above, and the README explains a separate APFS volume for the internal fallback.

## Capabilities

### New Capabilities

- `local-fallback`: saying why a lease is on the internal disk, and moving it off again.
- `local-limits`: a limit, a floor and pressure cleanup for the internal disk.
- `lease-size`: a size cap per lease.
- `cleanup-gaps`: projects that are gone, detached HEADs and older sublet programs.
- `agent-rule`: rule and README text.
- `dashboard-terminate`: terminating from `sublet top`.

### Modified Capabilities

None. The earlier changes are not archived yet. Decision 3 of `add-storage-spaces` said a lease in the sublet folder never moves back. This change reverses that for the sublet folder only.

## Impact

Records gain an optional `max` field. `spaces.json` gains an optional `local` object and an optional `max` per space. Folders left on the internal disk get records named `left/local-<id>.json`. New files in the sublet folder: `usage.json` and `fallback.json`. Older versions cannot read records with `max`, or `spaces.json` once `local` or a space `max` is set. They keep those folders. Restart `sublet top` after upgrading. The rule changes, so installed skills show as out of date until `sublet setup --update`. No new crates.
