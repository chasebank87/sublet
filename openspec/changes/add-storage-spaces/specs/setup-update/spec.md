## ADDED Requirements

### Requirement: Update installed text
`setup --update` SHALL update rules between Sublet's markers and unchanged skills, and MUST NOT add either to other files.

#### Scenario: Changed skill
- **WHEN** a person changed the skill
- **THEN** it is kept and reported

### Requirement: Say when text is old
`top` and `service status` SHALL say when an installed rule or skill is from another version.

#### Scenario: After an upgrade
- **WHEN** the installed rule differs from this version's
- **THEN** the command to update it is shown
