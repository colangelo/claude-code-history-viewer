## Design

`KNOWN_SYNTHETIC: [(&str, usize, u8)]` holds `(sha256_prefix16, len, classes)`. `finding()` already sees the value, so it
computes the sha256 only when `len` and `classes` equal an entry's (a cheap pre-check, so ordinary values are never
hashed) and sets a `known_synthetic` flag on the `Finding`. The flag carries no value or digest. Counting code skips
flagged findings; the dry-run lists them on their own line. The value is never stored or logged.

Why three keys: the digest alone makes a collision attack the only way in; the length and class count make an accidental
match with a real secret of another shape impossible to confuse with it.

## Required tests

| Requirement | Test | Verifies |
|---|---|---|
| Known-synthetic values are not counted | `redact::tests::known_synthetic_is_flagged_not_counted` | the flag and the count |
| Known-synthetic values are not counted | `findings_test::healthz_findings_ignores_known_synthetic` | the healthz window stays green |
| Collision guard | `redact::tests::same_digest_prefix_wrong_length_is_a_finding` | length and classes are checked |
| Redaction unchanged | `redact::tests::known_synthetic_is_still_redacted` | replacement happens when selected |
