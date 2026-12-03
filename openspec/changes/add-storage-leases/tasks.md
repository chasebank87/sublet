## 1. Lease folders

- [x] 1.1 Create the Rust crate, CLI and `.gitignore`
- [x] 1.2 Add lifespan parsing with bounds tests
- [x] 1.3 Add the private data root, cache markers and exclusions
- [x] 1.4 Add stable IDs, atomic records and the global lock
- [x] 1.5 Add `lease`, with reuse, concurrency and failure tests
- [x] 1.6 Add `list`

## 2. Clean up

- [x] 2.1 Add the activity walk, with write, execute, future-time and symlink tests
- [x] 2.2 Add the process check, tested with executable, working directory, open file and memory map
- [x] 2.3 Add `reap`, dry run, trash recovery and invalid-record tests
- [x] 2.4 Test `lease` racing `reap`
- [x] 2.5 Add `release`
- [x] 2.6 Add the LaunchAgent commands and warning

## 3. Dashboard

- [x] 3.1 Add the Unicode and ASCII mark and symbol sets
- [x] 3.2 Add `top` with background refresh, selection, sorting and safe terminal restoration
- [x] 3.3 Add confirmed release and lifespan editing
- [x] 3.4 Test rendering at normal, minimum and small sizes, ASCII, `NO_COLOR` and control characters
- [x] 3.5 Drive it in a real pseudo-terminal, including quit and interrupt

## 4. Agents

- [x] 4.1 Add `instructions`, testing each tool example before including it
- [x] 4.2 Add `setup` and its skill, testing every answer, damaged markers, symlinks, generated files and removal
- [x] 4.3 Test end to end with two worktrees, two build tools and a SQLite database; only the idle folder is deleted
- [x] 4.4 Write the README with known limits
- [x] 4.5 Run formatting, Clippy, tests and an OCR review
