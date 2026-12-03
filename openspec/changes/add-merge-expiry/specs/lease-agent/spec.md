## ADDED Requirements

### Requirement: Record the agent
`lease` SHALL record `SUBLET_AGENT`, or else the nearest known agent among its parent processes, or else the agent named by a variable. `top` and `list` SHALL show it.

#### Scenario: Unknown caller
- **WHEN** no agent is found on a renewal
- **THEN** the last known agent stays

#### Scenario: Narrow terminal
- **WHEN** the dashboard is too narrow for the column
- **THEN** the agent of the selected lease is shown below the table
