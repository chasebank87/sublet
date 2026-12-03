## Context

Build tools differ in how they choose an output folder, but nearly all accept one. An earlier draft wrapped compilers. Review found option conflicts, wrapper scripts, lock inheritance and in-place deletion hazards. Leasing only the folder avoids them.

Measured on macOS 27 with APFS: executing or memory-mapping a file updates its access time. A plain read updates it only when it is older than the modification time, so later plain reads can go unrecorded.

## Goals / Non-Goals

**Goals:** one command before a build; works with any build tool; delete only folders the CLI created; no permanent daemon.

**Non-Goals:** running or configuring compilers, leasing existing folders, disk quotas, pruning inside a folder in use, cleaning output that predates the tool, Linux and Windows.

## Decisions

### 1. `lease` is the only command an agent needs
It prints only the path on standard output:
```sh
dir=$(sublet lease --idle 2d) && CARGO_TARGET_DIR="$dir" cargo test
```
Agents call it before every build, which also renews the lease. Using `&&` stops the build if leasing fails.

### 2. One folder per worktree and name
The key is the canonical Git worktree root, or the current directory outside Git, plus a name that defaults to `build`. Repeated requests return the same path, including after cleanup. Agents use `--name` to keep tools or Cargo workspaces apart.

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
Last used is the latest of the last `lease` call and the modification and access times of files in the folder. Times more than five minutes in the future are ignored. Files are inspected only when the last `lease` call is older than the lifespan. We do not rewrite access times to catch every plain read. That needs a write to every file and still records only one read per cycle.

### 5. Check and rename under one lock
The reaper walks due folders without the lock. It then takes the global lock, rereads the record, repeats the activity and process checks, and renames the folder into `trash/`. Removal happens after the lock is released. `lease` takes the same lock, so it either renews first or recreates the folder afterwards.

### 6. Check for processes
The reaper skips a folder used as an executable location, working directory or open file by any of the user's processes. An error inspecting one of them skips the folder. A process that has exited is not an error. Other users' processes cannot be inspected.

## Risks / Trade-offs

- **An agent does not lease.** Its output is unmanaged.
- **Some plain reads are invisible.** Read-only use should call `lease` again. A mistake costs a rebuild, as long as only rebuildable output is placed in leases.
- **A folder in constant use keeps growing.** Idle cleanup cannot stop that.
- **A build can begin between checks and rename** if it did not call `lease` again. It may fail and need a rerun.
- **Same-name artifacts collide** when builds share a folder. Separate names avoid this.
- **Tools with fixed output paths** are unsupported in this version.
- **Time asleep counts as idle.**

## Migration Plan

Existing folders are untouched. Uninstalling the service leaves all folders in place.

## Open Questions

None block implementation.
