## ADDED Requirements

### Requirement: Known-synthetic values

A finding whose value matches a built-in known-synthetic entry (sha256 prefix, exact length and character-class count
all equal) SHALL be marked `known_synthetic`. It SHALL NOT count in `/v1/healthz/findings`, `messages_by_rule` or a dry
run's totals, and SHALL NOT page. It SHALL still be redacted when its rule is selected. The flag SHALL carry no value or
digest.

#### Scenario: A synthetic value does not turn the check red
- **WHEN** an archived message holds only the KS1 value under a secret-named key
- **THEN** `/v1/healthz/findings` reports no finding in the window and the dry run lists it on a `known_synthetic` line

#### Scenario: A real secret with the same digest prefix is still a finding
- **WHEN** a value has KS1's digest prefix but another length or class count
- **THEN** it is counted as an ordinary finding
