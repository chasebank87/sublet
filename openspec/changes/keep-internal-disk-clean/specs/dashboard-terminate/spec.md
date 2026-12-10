## ADDED Requirements

### Requirement: Terminate from the dashboard
`t` in `sublet top` SHALL ask how long a folder must be unused, with the same lifespans as `sublet terminate --idle`. Enter SHALL show what `sublet terminate --idle X --dry-run` would delete: the number of folders, their total size, and how many stay because they are in use. The deletion MUST require confirmation, and SHALL then run as `sublet terminate --idle X` and show what it deleted.

#### Scenario: Confirm
- **WHEN** the user presses `t` and enters `2d`, and 3 folders were unused for 2 days, 1 of them in use
- **THEN** the dashboard asks to delete 2 folders and says that 1 in use stays
- **AND** `y` deletes them and shows "Deleted 2 folders" with their size

#### Scenario: Nothing to delete
- **WHEN** no folder was unused for the time entered
- **THEN** the dashboard says so and does not ask

#### Scenario: Cancel
- **WHEN** the user presses `n`, `q` or Esc in either step
- **THEN** nothing is deleted

#### Scenario: Invalid time
- **WHEN** the user enters `3`
- **THEN** the dialog stays open and shows the lifespans it accepts
