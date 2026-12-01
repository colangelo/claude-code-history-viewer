## Why

`/v1/healthz/ingest` judges a machine by `machines.last_seen`, which moves only when a batch arrives. A machine with a
healthy daemon and no coding sessions (the two CT guests, one idle since 2026-11-17, the other since 2026-10-28) reads
stale forever, so the monitor measures guest use, not daemon health. Reported by infra for ac (ac/infra#366 thread).

## What Changes

- A sync pass that delivered no session sends one empty ingest batch (the machine block only). The hub already
  upserts the machine, guarded to one write per 60 s, so `last_seen` moves. `SyncStats.heartbeat_sent` records it.
- A failed heartbeat is logged as a warning and is not a pass error.
- Passes run at least every `scan_interval_secs` (hourly default), so an idle daemon beats about once an hour.

## Impact

`crates/sync-daemon` only. No hub change, no new route, no new field: the existing `last_seen` is the heartbeat.
Old daemons keep working; the hub accepts the empty batch today (test below). infra can set the idle guests' stale
window to about 3 h once their daemons run this version.

## Verifier

| Required test | Where |
|---|---|
| An idle pass sends exactly one empty batch for the machine; a busy pass sends none | `sync_test::an_idle_pass_sends_one_empty_heartbeat_batch` |
| A failed heartbeat is not a pass error | `sync_test::a_failed_heartbeat_is_not_an_error_of_the_pass` |
| The hub accepts an empty batch and moves `last_seen` | `ingest_test::an_empty_heartbeat_batch_is_accepted_and_moves_last_seen` |
