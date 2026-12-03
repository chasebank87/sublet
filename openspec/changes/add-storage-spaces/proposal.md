## Why

Build output can fill the internal disk while an external SSD has room. After an upgrade, installed rules and skills stay at the old version.

## What Changes

- `sublet space` adds folders on other disks, in order, each with an optional limit. The sublet folder is the last choice.
- `sublet setup --update` updates rules and skills that are installed.

## Capabilities

### New Capabilities

- `storage-spaces`: choosing other disks for leased folders.
- `setup-update`: updating what setup installed.

### Modified Capabilities

None. The earlier changes are not archived yet.

## Impact

Records gain an optional field that 0.1.0 cannot read. The rule changes. No new crates.
