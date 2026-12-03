## ADDED Requirements

### Requirement: Notify after deletion
Cleanup SHALL send one ntfy message when it deleted at least one folder and ntfy is on. The message SHALL contain the count and size, and names only when the user asked. It MUST NOT contain paths or branches.

#### Scenario: Failure
- **WHEN** the message cannot be sent
- **THEN** one line is logged and the cleanup result is unchanged

#### Scenario: Secrets
- **WHEN** a message is sent
- **THEN** the topic and token are not in any process's arguments

#### Scenario: Nothing deleted
- **WHEN** a dry run, a manual release or a missing folder is processed
- **THEN** no message is sent
