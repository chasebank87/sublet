## Why

AI agents create storage and forget it: build output, test fixtures, scratch databases, downloaded datasets, caches and temporary files. Each is created for one task, outlives it, and stays on disk. A single active build folder can reach hundreds of gigabytes. Cleanup scripts must guess which folders are disposable and whether anyone still uses them. An agent that leases a folder first removes the first guess, and an idle lifespan answers the second.

**Mission: give AI agents disposable storage that cleans itself up when nobody is using it.**

## What Changes

- Add `sublet`, a Rust CLI that leases folders for any disposable storage. It does not run or know about the tools that use them.
- `sublet lease --idle 2d` prints a folder path. The agent points any build tool, test, database or script at that path.
- Every `lease` call records the folder as used now. Detected file activity also counts.
- A scheduled job deletes folders that have been unused for longer than their idle lifespan.
- `sublet top` shows an optional full-screen dashboard for people.
- `sublet instructions` prints one rule for agents: worktrees are only for code, and everything disposable goes in a leased folder.
- `sublet setup` asks whether to add that rule, or a skill, to the user's agent files.

## Capabilities

### New Capabilities

- `folder-leases`: leasing, reusing, listing and releasing folders.
- `idle-cleanup`: deciding when a folder is idle and deleting it safely on a schedule.
- `lease-dashboard`: viewing and managing leases in the terminal.
- `agent-instructions`: telling agents to lease a folder for storage they could forget.

### Modified Capabilities

None.

## Impact

- New Rust binary crate for macOS.
- New state under `~/.sublet` and one LaunchAgent, installed only on request.
- `sublet setup` edits agent files only after the user accepts each one.
- Agent storage moves from places such as `target/` and `/tmp` into leased folders. Its contents are disposable and are not backed up.
