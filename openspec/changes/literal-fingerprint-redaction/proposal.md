## Why

A secret that is already leaked and revoked (the old mail MCP token, a messaging token value, Gitea #34) can
sit in the archive as a bare value that no detector shape matches. `hub findings` works by rule shape, so the
only fix was a hand-written SQL update on pg1. infra asked for a by-value pass in the findings tool instead.

## What changes

- New rule `literal`: `hub findings dry-run|redact --literal-fingerprint` reads exact values from stdin (one per
  line, never argv) and finds every occurrence in `raw`, `content` and `search_text`. Findings carry no value.
- The rule is not in `Rule::ALL`, so ingest and `/v1/healthz/findings` are unchanged.
- `CLAUDE_CODE_MESSAGING_TOKEN` is already matched by name by `assign`; a test pins it. Enabling redaction at
  ingest stays the `[redaction] redact` line in `hub.toml` (infra).

## Impact

`crates/hub/src/redact.rs`, `crates/hub/src/main.rs`, `docs/archive/deployment.md`, CHANGELOG.
