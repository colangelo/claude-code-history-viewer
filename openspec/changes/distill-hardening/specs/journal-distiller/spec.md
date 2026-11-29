## ADDED Requirements

### Requirement: Tool-less summariser

The distiller SHALL call `claude -p` with no tools (`--tools ""`) on both routes, and the direct route SHALL remove every endpoint, proxy and login-override variable from the child's environment.

#### Scenario: A transcript cannot read files
- **WHEN** the distiller builds the `claude -p` command
- **THEN** it contains `--tools` followed by an empty string

### Requirement: One failed group does not stop the run

A group that raises any exception SHALL be counted as failed and logged by date and exception type, without its project path, and the remaining groups SHALL run.

#### Scenario: An unexpected error in one group
- **WHEN** one group raises an `AttributeError`
- **THEN** the next group still runs and the log line holds no project path
