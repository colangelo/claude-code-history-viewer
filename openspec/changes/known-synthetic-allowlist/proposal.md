## Why

A synthetic test value (security-aruba's f210 Path N, entry KS1) sits in the archive and trips the `/v1/healthz/findings`
window every time, so the Gatus check goes red for something that is not a leak. Acking row by row does not scale, and a
by-name allowlist would hide a real secret that shares a name.

## What changes

- A short built-in allowlist of known-synthetic values, each pinned by a sha256 prefix, an exact length and a
  character-class count. A finding whose value matches an entry is reported as `known_synthetic`, never counted in
  `/v1/healthz/findings`, `messages_by_rule` or the dry-run totals, and never paged.
- Entry KS1: sha256[:16] `90106111744e7c7a`, length 32, 2 classes.
- Detection and redaction are unchanged: a matching value is still redacted when its rule is selected.

## Impact

`crates/hub/src/redact.rs` (the table and its check), `findings.rs` and `health.rs` (the count), docs.
