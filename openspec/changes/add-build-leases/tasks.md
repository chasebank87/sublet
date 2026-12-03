## 1. Lease folders

- [ ] 1.1 Create the Rust crate, CLI and `.gitignore`
- [ ] 1.2 Add lifespan parsing with bounds tests
- [ ] 1.3 Add the data root, cache markers and exclusions
- [ ] 1.4 Add stable IDs, atomic records and the global lock
- [ ] 1.5 Add `lease`, with reuse, concurrency and failure tests
- [ ] 1.6 Add `list`

## 2. Clean up

- [ ] 2.1 Add the activity walk, with write, execute, future-time and symlink tests
- [ ] 2.2 Add the process check, tested with executable, working directory and open file
- [ ] 2.3 Add `reap`, dry run, trash recovery and invalid-record tests
- [ ] 2.4 Test `lease` racing `reap`
- [ ] 2.5 Add `release`
- [ ] 2.6 Add the LaunchAgent commands and warning

## 3. Agents

- [ ] 3.1 Add `instructions`, testing each tool example before including it
- [ ] 3.2 Test end to end with two worktrees and two build tools; only the idle folder is deleted
- [ ] 3.3 Write the README with known limits
- [ ] 3.4 Run formatting, Clippy, tests and an OCR review
