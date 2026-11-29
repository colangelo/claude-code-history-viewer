## ADDED Requirements

### Requirement: Redaction by exact value

`hub findings dry-run` and `redact` SHALL accept `--literal-fingerprint`, read the values from stdin one per line,
and record a `literal` finding for every occurrence of each value in `raw`, `content` and `search_text`. A value
shorter than 16 bytes, or an empty list, SHALL be refused. A finding SHALL carry no value, fragment or digest, and
the rule SHALL NOT fire at ingest or appear in `messages_by_rule_all`.

#### Scenario: Every occurrence is redacted
- **WHEN** a value is supplied and a message holds it twice, once in a JSON string leaf
- **THEN** in redact mode both become `[REDACTED:literal]` and two findings are recorded

#### Scenario: A short value is refused
- **WHEN** the stdin value is 15 bytes
- **THEN** the command exits 2 before any scan
