## ADDED Requirements

### Requirement: Merged tool results do not invalidate the acknowledged prefix

For a provider whose parser merges a late tool result into an earlier message, the daemon SHALL leave the last 64
messages out of the acknowledged-prefix digest and re-send them on the next pass, so a merge into one of them SHALL
NOT cause the session to be re-sent in full.

#### Scenario: A call completes between two passes
- **WHEN** a Codex session with 100 settled messages and a pending call is synced, then the call's output and one
  more message are appended
- **THEN** the second pass sends fewer than 70 messages and counts the rest as already acknowledged

### Requirement: Digest misses are diagnosable without content

When the acknowledged prefix no longer matches the parse, the daemon SHALL log provider, message count and the start
of the first differing 64-message chunk, and SHALL count the miss. It SHALL NOT log message text, keys, paths or
session ids.

#### Scenario: An earlier message is rewritten
- **WHEN** an acknowledged message is edited in place and the file grows
- **THEN** the session is re-sent in full and `digest_misses` is 1
