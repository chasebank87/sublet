## Why

Coding agents build the same project in many worktrees and leave the output behind. A single active Cargo target can reach hundreds of gigabytes and fill a disk. Cleanup scripts must guess which folders are build output and whether anyone still uses them. An agent that leases a folder before building removes the first guess, and an idle lifespan answers the second.

## What Changes

- Add `sublet`, a Rust CLI that leases folders. It does not run or know about compilers.
- `sublet lease --idle 2d` prints a folder path. The agent points any build tool at that path.
- Every `lease` call records the folder as used now. Detected file activity also counts.
- A scheduled job deletes folders that have been unused for longer than their idle lifespan.
- `sublet instructions` prints rules and tool examples for an agent's instruction file.

## Capabilities

### New Capabilities

- `folder-leases`: leasing, reusing, listing and releasing folders.
- `idle-cleanup`: deciding when a folder is idle and deleting it safely on a schedule.
- `agent-instructions`: telling agents to lease a folder before each build.

### Modified Capabilities

None.

## Impact

- New Rust binary crate for macOS.
- New state under `~/.sublet` and one LaunchAgent, installed only on request.
- The user adds the printed instructions to their agent rules.
- Build output moves from paths such as `target/` into leased folders.
