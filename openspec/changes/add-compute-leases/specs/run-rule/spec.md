## ADDED Requirements

### Requirement: The rule covers runs
The rule SHALL tell agents to put `sublet run --name NAME --` in front of builds, test suites and other heavy commands, with the same name as the folder lease, or the tool's name when the lease is only for temporary files, and not to use it for servers, watchers or quick commands.

#### Scenario: Printed rule
- **WHEN** `sublet instructions` runs
- **THEN** it prints the example `dir=$(sublet lease --name cargo --idle 1d) && CARGO_TARGET_DIR="$dir" sublet run --name cargo -- cargo test`

#### Scenario: One pattern
- **WHEN** `sublet instructions` runs
- **THEN** the cargo example in the storage section also puts `sublet run --name cargo --` before `cargo test`

#### Scenario: Installed skill
- **WHEN** a skill from the previous version is installed unchanged
- **THEN** `sublet setup --update` replaces it

### Requirement: The rule covers waiting and exit codes
The rule SHALL tell agents to give the command a time limit over 9 minutes or run it in the background, that exit code 75 means nothing ran and running the same command within 2 minutes keeps its place, and that 125 means to stop and tell the user.

#### Scenario: Agent reads exit 75
- **WHEN** an agent follows the rule and `sublet run` exits 75
- **THEN** the rule tells it to run the same command again within 2 minutes

### Requirement: The rule covers job counts
The rule SHALL tell agents not to set job counts themselves, and to pass `-jobs "$SUBLET_CPU"` to xcodebuild.

#### Scenario: Xcode
- **WHEN** `sublet instructions` runs
- **THEN** it names `-jobs "$SUBLET_CPU"` for xcodebuild

### Requirement: The README explains runs
The README SHALL describe `sublet run`, the waitlist, `sublet host`, exit codes, and these limits: memory is a budget, not a cap; tools that ignore job counts use every core; processes that leave the tree and memory in virtual machines are not counted; older versions do not see runs. It SHALL replace "Sublet does not run your tools" with the promise that sublet never changes a command's arguments or folders.

#### Scenario: Reading the limits
- **WHEN** a person reads the Limits section
- **THEN** it lists each of these limits
