## Design

`FileState.digest_len` is how many leading messages `prefix_digest` covers (`None` = `message_count`). After a
delivery the daemon digests `messages[..len - settle_window(provider)]`; the next pass sends from `digest_len`, so
the last messages are always re-sent for merging providers and a merge into any of them leaves the digest valid.
`chunk_digests` (8 bytes per 64 messages) lets a miss be located to a chunk without storing keys.

Alternatives rejected: keying messages by something stable (the merged content is the content; the hub row for the
unmerged form already exists, so re-keying would rewrite history); digesting per message (checkpoint size).

## Required tests

| Requirement | Test |
|---|---|
| A merged tool result does not re-send the session | `sync_test::a_tool_result_merged_into_an_earlier_message_does_not_resend_the_session` |
| A rewritten prefix is still re-sent and counted | `sync_test::a_rewritten_prefix_is_resent_in_full` |
| Tail-only sync unchanged for non-merging providers | `sync_test::an_appended_session_sends_only_the_new_tail` |
| Old checkpoints load | `sync_test::a_legacy_checkpoint_json_still_loads_without_a_digest` |
