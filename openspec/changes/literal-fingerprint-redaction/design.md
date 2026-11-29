## Design

Values live in a process-wide `OnceLock` set from stdin before any scan; `spans()` adds exact-match spans for them. Ingest never sets it, so it is inert there. Matching is plain substring search, so no regex can be driven by an operator value.

## Required tests

| Requirement | Test | Verifies |
|---|---|---|
| Redaction by exact value | `redact::tests::literal_rule_finds_every_occurrence_by_value_and_never_by_ingest` | both scenarios' replace and count |
| Redaction by exact value | `redact::tests::literal_values_are_validated_before_they_are_kept` | the refusal |
| Name match | `redact::tests::a_messaging_token_variable_is_found_by_name` | `CLAUDE_CODE_MESSAGING_TOKEN` in three forms |
