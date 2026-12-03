## Context

Agents need storage for builds, tests, databases and scratch data. The tools differ in how they choose a folder, but nearly all accept one. An earlier draft wrapped compilers. Review found option conflicts, wrapper-script gaps, lock inheritance and in-place deletion hazards. Leasing only the folder avoids them.

Measured on macOS 27 with APFS: executing or memory-mapping a file updates its access time. A plain read updates it only when it is older than the modification time, so later plain reads can go unrecorded.

## Goals / Non-Goals

**Goals:** one command before using storage; works with any tool; delete only folders the CLI created; no permanent daemon.

**Non-Goals:** running or configuring compilers, leasing existing folders, disk quotas, pruning inside a folder in use, cleaning output that predates the tool, Linux and Windows.

## Decisions

### 1. `lease` is the only command an agent needs
It prints only the path on standard output:
```sh
dir=$(sublet lease --idle 2d) && CARGO_TARGET_DIR="$dir" cargo test
```
Agents call it before every use, which also renews the lease. Using `&&` stops the next command if leasing fails. A path to a database directory or test fixture works the same way.

### 2. One folder per worktree and name
The key is the canonical Git worktree root, or the current directory outside Git, plus a name that defaults to `default`. Repeated requests return the same path, including after cleanup. Agents use `--name` to keep purposes apart, such as `build`, `test-db` and `fixtures`, each with its own lifespan.

### 3. Records live outside the folders
```
~/.sublet/
  leases/<id>/         # the leased folder
  records/<id>.json    # replaced atomically
  trash/
  lock                 # one global lock
```
A build tool that cleans or removes its folder cannot damage the record. The ID is derived from the key, so it is stable.

### 4. Last used combines lease calls and file times
Last used is the latest of the last `lease` call and the modification and access times of files in the folder. Change times also count, so files moved in with old times are not deleted at once. Times more than five minutes in the future are ignored. Files are inspected only when the last `lease` call is older than the lifespan. We do not rewrite access times to catch every plain read. That needs a write to every file and still records only one read per cycle.

### 5. Check and rename under one lock
The reaper walks due folders without the lock. It then takes the global lock, rereads the record, repeats the activity and process checks, and renames the folder into `trash/`. Removal happens after the lock is released. If protections block it, they are cleared only on folders and on files without other hard links, never through symlinks. `lease` takes the same lock, so it either renews first or recreates the folder afterwards.

### 6. Check for processes
The reaper skips a folder used as an executable location, working directory, open file or memory-mapped file by any of the user's processes. It uses `lsof`, with the leases folder held open as a control. If `lsof` does not list that folder under its exact path, every deletion is skipped. Other users' processes cannot be inspected.

### 7. Dashboard over the same core
`sublet top` uses Ratatui and Crossterm and calls the same functions as the commands. A background thread measures folders. Agents never need it. Borders, marks and symbols all come from one Unicode or ASCII set.

### 8. Marked block in instruction files
`setup` writes between `<!-- sublet:start -->` and `<!-- sublet:end -->`, through a temporary file and rename. A symlinked instruction file is edited at its destination. Files that mention being generated get a warning, since the change would be overwritten.

### 9. Links for fixed folders
A lease path is stable, so a link from a worktree works again after cleanup once `lease` recreates the folder. Measured: Cargo and Bun keep a linked folder, npm replaces a linked `node_modules`, `cargo clean` removes the link, and a Git rule such as `dist/` does not match a link. Agents therefore link to a same-named subfolder, which also keeps Node's module lookup working, and exclude the link in `info/exclude`.

## Risks / Trade-offs

- **An agent does not lease.** Its output is unmanaged.
- **Leased data is lost when idle.** A rebuilt folder costs time, but a deleted database is gone. The instructions say never to store the only copy of something needed, and to choose a lifespan longer than the longest expected gap. A database that is running keeps its folder through the process check. A stopped one does not.
- **Some plain reads are invisible.** Read-only use should call `lease` again.
- **Containers and virtual machines hide their processes.** A folder mounted into a container may show no open files on the host. Use a lifespan that covers the container's idle time, or renew it with `lease`.
- **A folder in constant use keeps growing.** Idle cleanup cannot stop that.
- **A process can start using a folder between checks and rename** if it did not call `lease` again. It may fail and need a rerun.
- **Same-name files collide** when uses share a folder. Separate names avoid this.
- **Some tools replace links**, so their folders stay in the worktree and are unmanaged.
- **Time asleep counts as idle.**

## Migration Plan

Existing folders are untouched. Uninstalling the service leaves all folders in place.

## Open Questions

None block implementation.
