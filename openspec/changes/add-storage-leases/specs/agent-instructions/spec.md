## ADDED Requirements

### Requirement: State one rule
The instructions SHALL state that worktrees are only for the codebase, and that anything an agent creates that could be forgotten and take up space belongs in a leased folder. They SHALL cover build output, test data, scratch databases, datasets, caches and temporary files. They MUST say to call `lease` before each use, name each purpose, choose a lifespan longer than the longest expected gap, and never keep the only copy of needed data there.

#### Scenario: Any tool
- **WHEN** a tool has no example
- **THEN** the instructions tell the agent to use that tool's folder option

#### Scenario: Tool with a fixed folder
- **WHEN** a tool must write inside the worktree
- **THEN** the instructions tell the agent to link that path to a same-named subfolder of the lease, only when nothing exists at the path, to exclude the link from Git, and to call `lease` again before each use so the link's destination exists

#### Scenario: Tool that replaces links
- **WHEN** a tool replaces a linked folder, as npm does with `node_modules`
- **THEN** the instructions tell the agent to leave that tool's folder in the worktree

### Requirement: Print instructions
The system SHALL provide `sublet instructions` to print the rule and `sublet instructions --skill` to print a skill file. Neither changes files.

#### Scenario: Print
- **WHEN** a user runs `sublet instructions`
- **THEN** the Markdown is printed and no file changes

### Requirement: Offer to install instructions
The system SHALL provide `sublet setup`, which lists Claude and Codex instruction files and skill folders for the user and the current project, and asks about each before changing it. The default answer SHALL be no. `--file <path>` limits it to one instruction file and `--yes` answers yes only together with `--file`. Without a terminal and without `--yes`, it MUST change nothing.

#### Scenario: Accept
- **WHEN** the user answers yes for `CLAUDE.md`
- **THEN** one marked block is added, and all other content and the file's permissions are kept

#### Scenario: Decline
- **WHEN** the user answers no or presses Enter
- **THEN** that file is unchanged

#### Scenario: Run again
- **WHEN** the block is already present
- **THEN** it is updated in place without a duplicate

#### Scenario: Damaged markers
- **WHEN** a start or end marker is missing, repeated or out of order
- **THEN** the file is unchanged and the problem is reported

#### Scenario: Generated file
- **WHEN** a file says that another tool manages or overwrites it
- **THEN** the prompt warns that the source should be edited instead

#### Scenario: Existing skill
- **WHEN** a different `sublet` skill already exists
- **THEN** the prompt says it will be replaced

### Requirement: Remove instructions
The system SHALL provide `sublet setup --remove`, which asks the same way and removes only its own marked block or unmodified skill.

#### Scenario: Remove
- **WHEN** the user accepts removal
- **THEN** the file's other content is as it was before installation
