## Why

Issue #49 stays open after the tail-only fix (0.23.0): on m4m only 67-69% of the messages of changed sessions are
skipped (ac-mbm5: 99.7%), about 40k messages per pass are still re-sent. Some sessions break the acknowledged-prefix
digest on every pass.

The code shows one clear shape. The Codex parser (and Copilot CLI's) merges a `function_call_output` into the
earlier assistant message that made the call (`try_merge_tool_result_into_previous`). A pass that ran while the call
was pending acknowledged that message without the result; the next parse has it with the result, and `message_key`
hashes content, so the key changed and the digest missed. Claude Code's loader parses each line alone and does not
merge. A second, unproven candidate is a Claude record with a real uuid but no timestamp (the timestamp becomes
`now()` and is hashed); it is covered by the diagnostic, not changed here.

## What Changes

- Providers that merge late tool results (`codex`, `openinterpreter`, `copilot`) keep their last 64 messages out of the
  acknowledged-prefix digest. Those are re-sent each pass (the hub dedups); the settled prefix stays skipped.
- On a digest miss the daemon logs provider, message count and the start of the first differing 64-message chunk, and
  counts it in `SyncStats.digest_misses`. No text, keys, paths or session ids.
- The checkpoint gains `digest_len` and `chunk_digests`, both optional; old entries load unchanged.

## Impact

`crates/sync-daemon` only. Ingest stays idempotent; the hub is untouched. A merge further back than 64 messages still
falls back to a full re-send, and the diagnostic will show it.
