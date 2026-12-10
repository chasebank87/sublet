## Context

The sublet folder, called `local`, is on the internal disk. It is the last place a lease can go, so it fills whenever a space cannot be used. Spaces fail for short spells: a macOS privacy denial that lasts until the app is reopened, or a USB disk that stalls under heavy writes. Each spell used to leave leases on the internal disk for good. Build folders also grow inside one lease, because cargo never deletes old build units.

## Decisions

### 1. Say why, every time
`pick` returns where the folder goes, why it moved, and why each space before it was passed over. When the result is `local` and spaces exist, `sublet lease` prints one line to stderr that names each reason. A macOS denial is shortened to "blocked by macOS for APP", because the survey line above it already gives the fix. The same line goes to `reap.log` at most once an hour per lease, and to ntfy at most once every 6 hours. The times are kept in `fallback.json`. The log line lets a person see it even when no one reads the agent's output.

### 2. Try a stalled disk again
A space check that fails with "a disk did not respond" is tried once more after 2 seconds. A denial, a missing disk or a write error is not retried, because it does not change within seconds. This adds at most about 22 seconds to a lease call. A rebuild on the wrong disk costs much more.

### 3. Measure last
A space with a limit has room when the disk's whole used space is below the limit, because Sublet cannot use more than that. Otherwise Sublet uses the space's total from `usage.json` when it is under 2 hours old. Only then does it measure, in parallel, with 60 seconds overall. A measuring error or timeout counts as room. The limit is soft anyway, and a wrong "full" sends a build to the internal disk. Cleanup refreshes each limited place's total once an hour, and `space list` refreshes it too. A lease call never writes the cache, so its own measurement cannot hide later growth. A release takes its folder out of the total. Each deletion gets a number, and a measurement that began before the last deletion in its place is not saved, because it may still count that folder.

### 4. Move off the internal disk
At each `lease` call, a lease on `local` tries the spaces in order. If one has room and `lsof` shows nothing using the local folder, the lease moves there through the existing move path. The local folder gets a left record, `left/local-<id>.json`, and cleanup deletes it after an hour without use. `lease` prints the old path, so an agent can still find its files. If the space still has the folder this lease left there earlier, the lease takes it back with its files.

A folder that has a `.git` file or folder, at its top or one level down, does not move by itself. The rule sends extra checkouts to leases, and a checkout can hold uncommitted work that a move would leave behind. A rebuild is cheap, but lost work is not. Such a lease says why it stays, and the agent can push and release it to start over on the space.

A lease whose space fails its check falls back to `local` as a new lease there, so the limit applies. When `local` still has the folder this lease left there, the lease takes it back and the limit does not apply, because it adds nothing. This reverses decision 3 of `add-storage-spaces` for `local` only. Paths can now alternate when a disk is flaky, but each switch costs one rebuild, while a lease stuck on the internal disk can cost hundreds of gigabytes. A lease never moves between spaces by itself.

### 5. Limits for the internal disk
`spaces.json` gets an optional `local` object with `limit`, `min_free` and `max`. A missing field means the default, and `null` means none. `sublet space set local` changes them. `--priority` is refused for `local`, which always comes last.

- The floor (`min_free`) defaults to 10% of the disk's size or 100 GB, whichever is smaller. A 4 TB disk keeps 100 GB, and a 512 GB disk keeps 51 GB. That leaves macOS room for swap, updates and snapshots without stopping work on a smaller Mac that runs fairly full. Below the floor, every lease on `local` fails, renewals too, with an error that names the free space, the floor and why each space was skipped. Agents join `lease` with `&&`, so the build does not run.
- The limit defaults to 100 GB while any space exists, and to none otherwise. With a space, `local` is only a fallback, and its leases move off at their next call. Without one, `local` is the only place, and only the floor applies. A new lease on `local` fails at the limit. A renewal keeps its folder, as on spaces.
- The per-lease max defaults to 50 GB. See decision 7.

A limit of 1 MB effectively keeps new leases off the internal disk, which covers the wish for a "fail instead of fall back" setting.

### 6. Pressure cleanup
After the normal pass over `local`, cleanup checks the floor and the limit. If either is broken, it deletes `local` leases that are not in use and were last used over an hour ago, left folders first, then least recently used. It stops when the free space at the start plus the bytes it deleted reaches the floor, and the total minus those bytes is under the limit. It counts deleted bytes instead of reading free space again, because Time Machine local snapshots can keep deleted data for a day. It counts only the bytes that deleting gives back. A file with a hard link outside the folder does not count. On APFS, a file that may share blocks with a clone counts only its private size. uv, for example, clones packages from its cache into each `.venv`.

Later runs must not delete again for the same gap. Cleanup saves the bytes it deleted in `local`, with the free space at that time, in `usage.json`. The free space that cleanup and `lease` compare with the floor includes those bytes, less what free space has risen by since. Each run's bytes count for a day from that run, so frequent runs do not keep older bytes counting. Once free space shows them, nothing more is counted. Without this, each run every 15 minutes would delete another batch, and every lease on `local` would fail at the floor until the snapshots expire. Each deletion is logged with the reason "to free space on the internal disk". If the floor is still broken at the end, cleanup reports that once, and `service status` shows it.

### 7. A size cap per lease
`sublet lease --max SIZE` stores `max` in the record, and later calls keep it, as with `--idle`. The cap that applies is the smaller of the lease's own and its place's default: 50 GB on `local` unless changed, none on a space unless `sublet space set NAME --max` sets one. An agent cannot raise the internal disk's cap. Cleanup measures every lease that has a cap on each run. One that is over its cap, not in use, and unused for 15 minutes is deleted with the reason "over its max of SIZE". The 15 minutes keep an active build loop from losing its folder between two commands. Cleanup stores the sizes it measured in `usage.json`. A `lease` call reads its own size from there and warns at 80% of the cap, so the agent can clean before the whole folder goes. The warning names `cargo clean --target-dir` with the folder's path, because a bare `cargo clean` cleans `./target`.

A deleted folder must not keep its place full. Cleanup measures each place again where it deleted a folder, spaces included. `sublet release` takes the folder's size out of its place's total.

### 8. Projects that are gone
A lease whose project folder is gone is due an hour after its last use, with the reason "its project is gone". `sublet top` shows the same time left. A project under `/Volumes/NAME` counts as gone only while `/Volumes/NAME` exists, so an unplugged disk does not count.

### 9. Detached HEADs
A detached HEAD does not block a merge deletion when it contains the merged tip and some branch, remote branch or tag contains HEAD. That covers a worktree parked on `origin/main` or a release tag. A detached HEAD with commits that no ref has still blocks, because it may be new work.

### 10. Any sublet program
A process counts as sublet when it runs this program, when it is this process, or when its program file is named `sublet` and its command is `sublet`. That covers a `sublet top` started before a Homebrew upgrade. As before, only read-only folder handles of such a process are ignored. Its working directory or open files still count as use.

### 11. Terminate from the dashboard
`t` in `sublet top` asks how long a folder must be unused. It then runs the same cleanup as `sublet terminate --idle` as a dry run, and shows the number of folders, their size, and how many stay because they are in use. `y` runs it. Nothing is asked when nothing would go. Both runs happen off the UI thread. The dashboard sends no notification, as with `r`.

## Risks / Trade-offs

- A lease on a flaky disk can switch back and forth, and each switch starts an empty folder.
- A lease with a checkout stays on the internal disk until it is released. The limit and pressure cleanup still apply to it.
- Deleted bytes count as free for up to a day. If snapshots let them go while other files fill the disk, free space does not show the rise, and cleanup sees less of a gap than there is until the day ends.
- The default floor can make leases fail on a Mac that was already nearly full. The error says why, and `--min-free none` turns it off.
- Measuring every capped lease on each run adds disk reads every 15 minutes. Local scans are fast, and spaces have no cap by default.
- A build that needs more than 50 GB on the internal disk is deleted between sessions until the cap is raised.
- Older versions cannot read the new fields. They keep the folders they cannot read.
