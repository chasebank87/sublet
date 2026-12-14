## Context

The internal disk already has a limit, a floor and pressure cleanup, from `keep-internal-disk-clean`. Spaces have a limit that is checked only when a new folder is leased. Decisions 3 and 5 of `add-storage-spaces` kept it that way on purpose, so that a folder never vanished because others grew.

## Goals / Non-Goals

**Goals:** a space over its limit or near full gets back under it without anyone running `terminate`; the same protections as the internal disk.

**Non-Goals:** a Time Machine snapshot correction on spaces, since snapshots are on the internal disk; deleting folders that are in use or used in the last hour.

## Decisions

### 1. Pressure cleanup on every space
A space gets the same pressure cleanup as the internal disk. After its normal pass, cleanup checks each connected space that has a limit or a floor. While its total is over its limit, or its free space is under its floor, cleanup deletes folders there that are not in use and were last used over an hour ago, left folders first, then least recently used. It counts deleted bytes the same way. It skips folders that give back little space when only the floor is short.

A space's floor is set with `sublet space set NAME --min-free SIZE|none`, and defaults to the 1 GB that choosing a space already requires. Choosing a space for a new lease uses the same floor. A space's total comes from `usage.json`, measured again when it is over an hour old, with the time limit that space reads already have. A space that does not answer is skipped. The Time Machine snapshot correction stays on the internal disk, where the snapshots are. Each deletion is logged as "to free space on NAME" or "to bring NAME under its limit".

This reverses decisions 3 and 5 of `add-storage-spaces` for folders that are not in use. A full external disk stops new builds as surely as a full internal one. The 1-hour quiet time, the process check and the folder identity check still apply.

### 2. On by default
A space's limit was always meant to cap it. Turning pressure cleanup on for spaces that have one makes the limit mean what people expect. A space without a limit gets only the 1 GB floor, which almost never triggers.

## Risks / Trade-offs

- **Folders get deleted.** A space that is over its limit today loses its oldest quiet folders at the first cleanup after the upgrade.
- **Measuring cost.** Totals come from `usage.json` and are measured again only when over an hour old, so a slow disk is read about once an hour.
- **Older versions.** They cannot read `spaces.json` once a space has a floor.

## Migration Plan

Before shipping, run `sublet reap --dry-run --explain` to see what it would delete, and say in the release notes that it may delete folders on spaces over their limit.

## Open Questions

None.
