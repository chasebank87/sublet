## Why

Cleanup deletes the oldest unused leases first only on the internal disk. `relieve_from` in `src/store.rs` passes over every lease with a space, `sublet space set` refuses `--min-free` for any space but `local`, and the pressure reason always names the internal disk. A space that grows past its limit, or nearly fills its disk, keeps every folder until each one goes idle. A full external disk then sends new leases to the internal disk, which is what the limits were meant to prevent.

This came out of planning `add-compute-leases`. It does not depend on that change and can ship first.

## What Changes

- `sublet space add` and `sublet space set NAME` accept `--min-free SIZE|none` for every space. The default is the 1 GB that choosing a space already needs. A new lease skips a space below its floor.
- After its normal pass, cleanup checks each connected space with a limit or a floor. While the space is over its limit or below its floor, it deletes folders there that are not in use and were last used over an hour ago, left folders first, then least recently used.
- It is on by default for every space that already has a limit.
- Each deletion is logged as "to free space on NAME" or "to bring NAME under its limit". The internal disk uses the same two labels, so a deletion there for its limit now says "to bring the internal disk under its limit".

## Capabilities

### New Capabilities

- `space-pressure`: a floor for spaces, and oldest-first cleanup on a space over its limit or below its floor.

### Modified Capabilities

None. The earlier changes are not archived yet.

This change reverses decisions 3 and 5 of `add-storage-spaces`, which made a space's limit soft: it stopped new folders, and old ones stayed. Now cleanup also deletes the oldest unused folders on a space while it is over its limit.

## Impact

`spaces.json` gains an optional `min_free` per space. Older versions cannot read a `spaces.json` once one is set. `last-run.json` writes more than one low-space reason as a list, which older versions cannot read. `usage.json` gains a record of deleted bytes per space once cleanup deletes on a space for its floor. Older versions then cannot read it and start a new one, which only means that they measure again. Cleanup may delete folders on a space that is already over its limit or below its floor (1 GB free by default) at its first run after the upgrade, and the release notes must say so. No new crates.
