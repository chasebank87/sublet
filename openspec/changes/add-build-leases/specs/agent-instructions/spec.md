## ADDED Requirements

### Requirement: Print instructions
The system SHALL provide `sublet instructions`, which prints Markdown telling agents to call `lease` before every build, test or later use of its output, to choose a lifespan, and to put only rebuildable output in the folder. It MUST include examples for common tools and MUST NOT edit files.

#### Scenario: Print
- **WHEN** a user runs `sublet instructions`
- **THEN** the Markdown is printed and no file changes

#### Scenario: Any build tool
- **WHEN** a tool has no example
- **THEN** the instructions tell the agent to use that tool's output-folder option
