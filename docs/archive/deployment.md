# Cross-machine history archive — deployment

A durable, searchable archive of your AI coding history across every machine.
It solves the problem that Claude Code (and others) delete local history after a
fixed window: once a message reaches the archive it stays, even after the local
file is gone.

## Architecture

```
each machine:  sync-daemon ──(HTTPS over Tailscale, bearer token)──▶  hub ──▶ Postgres
                  │                                                    │
                  └─ reads ~/.claude, ~/.codex, …                      └─ /v1/ingest /v1/search /v1/projects …
                     via the shared history-core parser                   (the ONLY component with DB creds)
```

- **hub** (`crates/hub`) — the only component that touches Postgres. Exposes
  bearer-authenticated `/v1/ingest` (idempotent upserts) and a read API
  (`/v1/search`, `/v1/projects`, `/v1/sessions`, `/v1/sessions/{id}/messages`).
- **sync-daemon** (`crates/sync-daemon`) — runs on each machine, backfills then
  incrementally pushes local history to the hub. Holds only a hub URL + token.
- **Postgres** — normalized + raw-fidelity + full-text-searchable storage.
  Designed to add pgvector later without a breaking migration.

The archive is **cumulative**: the daemon only ever ingests; deleting a local
file never deletes anything from the hub.

## 1. Postgres

> **House deployment (this homelab): use the shared pg1, not a self-provisioned
> Postgres.** Follow `~/_sync/dev/CONTEXT/PATTERNS/shared-backends.md`: ask infra
> (home-network agent, via the relay) to provision role `cchv` + db `cchv_archive`
> on pg1; the credential lands in 1Password as `cchv - app role @ pg1` (vault
> `AC-DevOps`) — **being superseded** by the bao-owned, self-rotating
> `database/static-creds/cchv-svc` (home-network #31; read path and cutover in
> §3b), after which that 1P item is historical and must not be read; connect via
> `db.internal:5432`. You inherit pg1's
> nightly logical backups + PVE backups for free. Never put literal passwords or
> tokens in `hub.toml` committed anywhere — they are resolved **at launch, bao-first**
> by `scripts/cchv-launch.sh` (see "House deployment: bao-first secrets" below).
> The generic instructions below are for deployments outside the homelab. The
> local dev/test setup (CI `postgres` service containers, `cchv_archive_dev/_test`)
> is unaffected — the shared-backend rule concerns the *deployed* archive only.

Generic (non-homelab) setup:

```bash
# Create a database and a role the hub will use.
createdb cchv_archive
psql -d cchv_archive -c "CREATE ROLE cchv LOGIN PASSWORD 'CHANGE_ME';"
psql -d cchv_archive -c "GRANT ALL ON DATABASE cchv_archive TO cchv;"
```

The hub applies the migrations in `migrations/` automatically on startup, so no
manual migration step is required.

### A row in `messages` is not a conversation turn (#41)

Any figure quoted from this database has to say which unit it means. **91.1 % of
`claude`-provider rows have `content IS NULL`** — they are sidecar state records
(`permission-mode`, `agent-color`, `worktree-state`, …), not messages anybody wrote
or read. A session reported as "67,889 messages" is **5,997 conversation items**, so
a raw count overstates conversation by roughly **11x**. It is also why about half of
any journal backfill legitimately posts `skip`: a day made only of state records has
nothing to distil.

**This does not retroactively invalidate the row counts already in this file, and
that distinction is the point.** Sizing an index, timing a migration, or reading a
query plan are all *per-row* operations — `7.22 M rows` for the `0006` build and
`8,138,011 live rows` for the index sizing above are the correct unit for what they
measure. The caveat binds when a count is offered as a measure of **how much
conversation the archive holds**, which is the reading a number like "8.1 M messages"
invites. Say "rows" when you mean rows.

The analytics-side conversation-only count is deliberately **not** solved here: it is
an API change with its own surface and its own decision about what "a message" means
to a reader. Tracked on #41.

**Session rows now carry `conversation_count` (#41).** `GET /v1/sessions` keeps
`message_count` unchanged and adds `conversation_count`, the stored rows with
`content IS NOT NULL` — what a person would call the messages of that session. The
webapp's session rows lead with it. **`message_count` is not a count of stored rows**: it
is a per-session counter that can exceed them (#47 — in one project 69 of 209 sessions
carry more than they store), so never read it as a row count and do not size anything
from it. The row-level figures are separate and still hold: `attachment` is ~73 % of the
content-less rows, and since #30's cleanup ~50 % of `claude` rows are content-less
(1,010,831 of 2,039,210 on pg1, 2026-10-01), not the 91 % quoted above — so counting
**rows** as messages overstates a session by about 2x now, not 11x. That is also why the
journal legitimately skips about half of its days: a day made only of state records has
nothing to distil. The project-level counts (`/v1/projects`) are untouched —
aggregating every session per project is the expensive shape and nobody has asked for it.

**`attachment` rows carry their payload from #46 on — new rows only.** Claude Code puts
an attachment's substance (hook output, file mentions, reminders) in an `attachment`
object, which the parser used to drop, so every `attachment` row archived before #46
has `raw` without it. From the first daemon running #46, new ones store it as
`raw->'attachment'`: still `content IS NULL`, so they still do not count as conversation
items and add nothing to `search_text` or the FTS index. **Nothing is backfilled, by
design**: the payload is kept out of the sync daemon's `message_key`, so an old row keeps
its key and the hub's conflict rule leaves it as stored rather than storing the record a
second time (`attachment_payload_does_not_change_message_key`,
`attachment_payload_does_not_backfill_an_archived_record`). A query that needs the
payload must therefore expect `raw ? 'attachment'` to be false for older rows. The
payload sits inside `raw`, so #34's credential scan and `[redaction]` cover it like any
other field.

### pg1 analytics schema (`0005`) — applied 2026-07-25, infra-verified

The analytics migration (`message_id` column on `messages`, plus
`message_tool_uses` / `message_tool_results`) and its backfill were executed
against the live pg1 `cchv_archive` under running ingest, from the
`feature/hub-analytics` lane (task 3.5; results in
`openspec/changes/hub-analytics/design.md`). **Infra re-ran the counts directly
against the live db rather than taking our report on trust** (relay `3c57d8ee`,
home-network `073abc3`) and every figure matched: `message_tool_uses` 132,342 ·
`message_tool_results` 132,168 · `messages.message_id NOT NULL` 271,752 · both
new tables present · `/var/lib/postgresql` at 14G/47G (30%).

Three things that outlive the ack:

- **No monitoring or backup change is warranted for an additive schema.** The
  `cchv-*` Gatus checks and pg1's nightly logical dump operate at a level new
  columns and tables don't touch, so a migration like this needs no infra
  follow-up. The rollback one-liner stays valid:
  `UPDATE messages SET message_id=NULL; TRUNCATE message_tool_uses, message_tool_results;`
- **The hub binary swap is still owed as a normal deploy relay** (§2b) when
  Deliverable 1 lands, together with the second backfill sweep that catches rows
  the *old* binary ingested in the meantime (task 8.4). Infra has this queued as
  expected and has nothing pending on their side — so the swap arrives through
  the usual §2b path, not as a surprise.
- **Headless access to pg1 must use the FQDN** `db.internal`: bare
  `ssh pg1` fails host-key verification on m4m (no `Host pg1` alias, and
  `known_hosts` holds the key under the FQDN). Infra owns that alias; nothing to
  change here, since `scripts/cchv-launch.sh` and the §1 note above already use
  the FQDN — but a future script that shortens it would break only when run
  unattended.

### pg1 journal-day index (`0006`) — ships with `cchv-v0.19.0`, runs at hub startup

`migrations/0006_messages_session_timestamp.sql` adds one btree,
`messages (session_id, "timestamp")`. Additive, no rewrite, `IF NOT EXISTS`.

**What it costs on deploy: hub startup latency, and nothing else.** sqlx applies
pending migrations before the listener binds, so the first start after the §2b
swap builds the index before answering anything. It was deliberately unmeasured
before the deploy — measuring it means building the index on prod, which *is* the
deploy — so this section shipped an estimate of "under two minutes", calibrated
against a full parallel seq scan of the same table at 5.4 s.

**Now measured, on the real deploy: 6.66 s** (`_sqlx_migrations` version 6,
`success = t`, `execution_time` 6.6616719590 s, over the 7.22 M rows pg1 held on
2026-08-21; `messages_session_timestamp_idx` `indisvalid = t`). The whole
bootout→first-200 window was **17 s** (00:27:03Z → 00:27:20Z), so the migration
was not even the dominant term in it. The estimate was ~18× high — publishing it
was still right (a caller who budgets two minutes and waits seven seconds loses
nothing), but **the next deploy carrying a migration of this shape should budget
from this number, not re-derive the caution.** Do not read a longer-than-usual
connection-refused window after such a swap as a failed bootstrap — while
knowing that "longer than usual" here means seconds.

Reading `_sqlx_migrations` on pg1 needs `sudo -u postgres psql`: `psql -U cchv`
over ssh fails **peer** authentication (the ssh user is not `cchv`), which reads
like a missing grant and is not one.

**The `SHARE` lock it takes cannot bite here, and it is worth knowing why**, since
`0005` above needed real care about exactly this. `CREATE INDEX` blocks writers on
`messages` for the build. During a §2b swap the hub is stopped, and the hub is the
only writer — every daemon and the distiller reach Postgres *through* it — so the
lock is uncontended. And unlike `0005` no deadlock cycle is possible: this
migration touches one table and takes one lock, so there is no second lock for
ingest to be holding. Hence no `lock_timeout` / `LOCK TABLE` preamble, and none
should be added: an unbounded wait is the better failure mode here, because a
clean abort would crash-loop the hub under `KeepAlive` until the writer finished.

If a future deploy ever *does* run it against live writers, pre-build it out of
band instead — `CREATE INDEX CONCURRENTLY messages_session_timestamp_idx ON
messages (session_id, "timestamp")`, then confirm `pg_index.indisvalid`, and the
migration's `IF NOT EXISTS` turns into a no-op. **Check validity before relying on
that**: a failed concurrent build leaves an `INVALID` index that `IF NOT EXISTS`
happily skips, and queries cannot use it — the deploy would silently ship without
the index.

**The file is frozen now.** sqlx records a checksum per applied migration and
refuses to start when one changes, so `0006` must not be edited — not even its
comments — now that it has been applied anywhere. Corrections go in a `0007`.

### pg1 journal-fold covering index — OPERATOR STEP, not a migration (#36, `journal-query-floor`)

**Not built, and deliberately not asked for — this is a recorded decision, not a
pending step.** Nothing in the codebase references it, so a database without it is
simply the status quo. The statement is kept here because the analysis is worth
having if the table's shape changes; it is not a queued task, and nobody should
run it without re-measuring first.

**Why it was declined (measured on pg1 2026-08-23, #36 comments 7505/7511).** The
real fix for #36 turned out to be `work_mem`, which is free, ours alone to ship, and
was measured *before* asking infra for a production window — that ordering is the
whole reason the index was not built. The journal fold spilled to disk on every call
at the 4 MB default; `SET LOCAL work_mem = '64MB'` (shipped in the hub, see
`journal::JOURNAL_FOLD_WORK_MEM`) takes `healthz_journal` from **3,545 ms to
2,252 ms** and its temp writes from **17,163 blocks to zero**.

Against *that* baseline the covering index is worth about **124 ms — 5 % of the
endpoint**. The archive supplies its own control for the figure: forward-shape
`journal::pending` already folds the same window index-only in **1,493 ms**, against
the 64 MB fold's **1,617 ms**. Five per cent does not buy ~400 MB, a production DDL
on 8.1 M rows, and permanent write amplification on the hottest table in the archive.

**And the 5 % is generous to the index in three independent ways**, all pointing the
same direction: the control elides `max(created_at)`, which the real index must carry
in `INCLUDE`; every reading was taken at the *optimistic* end of the vacuum cycle
(16 %, 10.6 % of the window needing `Heap Fetches`); and at the pessimistic end
(~46 %+) an index-only scan pays heap fetches on half the window and could be
**slower** than the sequential scan `work_mem` has already made cheap.

**The planner was never given the chance to decline it** — worth stating plainly,
since that is the other outcome this section was written to record. No index was
built, so no plan chose or rejected one. Anyone reviving this should build it
`CONCURRENTLY`, measure at *both* ends of the vacuum cycle, and compare against the
64 MB `work_mem` baseline rather than against the original 4 MB one, or the win will
be double-counted with a fix that has already shipped.

```sql
CREATE INDEX CONCURRENTLY messages_journal_fold_idx
    ON messages ("timestamp", session_id) INCLUDE (created_at);
```

**Why it is not a `migrations/*.sql`.** `CREATE INDEX CONCURRENTLY` cannot run
inside a transaction block, and sqlx runs every migration in one. The
non-concurrent form is not an option either: unlike `0006` above — which is safe
precisely *because* a §2b swap stops the only writer — this index is worth
building **without** a swap window, against live ingest.

**Recovery, and the reason it needs stating.** A failed concurrent build leaves an
`INVALID` index behind. It consumes space, it is maintained on every write, and no
query can use it — so the failure is silent and looks like "the index did nothing".

```sql
-- always check first; do not infer validity from the build appearing to finish
SELECT indisvalid FROM pg_index WHERE indexrelid = 'messages_journal_fold_idx'::regclass;
-- if false:
DROP INDEX CONCURRENTLY messages_journal_fold_idx;   -- then retry
```

**Size: expect ~400 MB, possibly ~575 MB — not the ~300 MB the change's design
first estimated.** Derived 2026-08-23 from the real indexes on this table at
8,138,011 live rows rather than from first principles:

| index | key | measured |
|---|---|---|
| `messages_pkey` | `id` (uuid, 16 B) | 194 MB · 23.8 B/row |
| `messages_timestamp_idx` | `"timestamp"` (8 B) | 249 MB · 30.6 B/row |
| `messages_session_timestamp_idx` | `(session_id, "timestamp")` (24 B) | 249 MB · 30.6 B/row |

The third row is the one that matters: a 24-byte key costs the same as an 8-byte
one because btree **deduplication** collapses its repeated leading `session_id`
values. The proposed index gets no such help — it leads on `"timestamp"`, which is
near-unique, and **`INCLUDE` columns disable btree deduplication outright**. So it
should be sized against the *undeduplicated* shape (8 B header + 32 B payload),
giving ~400 MB, and up to ~575 MB if it bloats in the ratio `messages_timestamp_idx`
already shows. Against 209 GB free and 2,335 MB of existing indexes on this table
the difference does not change the decision — but the estimate should not be quietly
low in the doc that an operator budgets from.

**If it is ever revived, the expected win is ~5 %, not ~14x and not ~1.8x — and
which baseline you measure against is the whole question.** The change's design
projected ~14x from byte counts. Against the *original* 4 MB `work_mem` baseline the
measured proxy said ~1.8x. Against the 64 MB baseline that actually shipped it is
~5 %, because `work_mem` had already collected almost all of the same win — the two
levers were never the clean split the design assumed (*"the index removes bytes read,
`work_mem` removes bytes written"*). They overlap heavily: the index's benefit comes
substantially from replacing an `external merge` sort with an ordered scan, which is
the same spill `work_mem` removes outright. Adding the two separately measured wins
would double-count.

Two further constraints on any revival:

- **It would change `healthz_journal` only.** Both shapes of `journal::pending` already
  run an index-only scan on the *existing* `messages_session_timestamp_idx`, because
  their `grp` never references `latest_arrival` and the planner elides `max(created_at)`
  accordingly. `healthz_journal` does select it, which is exactly why it seq-scans — and
  exactly what `INCLUDE (created_at)` would fix.
- **Measure at a known vacuum-cycle position, at both ends.** The visibility map over the
  hot range decays between insert-triggered vacuums, so the same index measures anywhere
  from excellent to mediocre depending on the hour (0 % -> ~60 % of the window needing
  `Heap Fetches`). Capture `n_ins_since_vacuum` and `relallvisible`/`relpages` before and
  after every timing, or the reading is not interpretable. All the figures above are from
  the optimistic end.

**When to run it:** off-peak, no swap window needed, and the hub keeps running
throughout. It is infra's to execute — a production write on pg1.

### `backfill-analytics` and `mirror rebuild` travel together

**Any run of `hub backfill-analytics` must be followed by `hub mirror rebuild`.**
This is not housekeeping — skipping it makes the statistics endpoints report
inflated token totals, silently and indefinitely.

Why: the DuckDB statistics mirror (`~/.config/cchv/stats-mirror.duckdb`) marks,
for each logical message, which stored row carries its usage — so a response
split across several rows is counted once. Incremental refresh maintains that
correctly for *inserts*, because row ids only ever grow. `backfill-analytics` is
an `UPDATE messages SET message_id = …` over **existing** rows, which regroups
them in Postgres while the mirror still holds them under their old grouping.
The affected rows then each count their own usage. Design D2 of
`openspec/changes/hub-stats-duckdb-mirror/` has the full argument.

```bash
export HUB_CONFIG=~/.config/cchv/hub.runtime.toml
hub backfill-analytics        # idempotent, resumable
hub mirror rebuild            # required after the above
```

`mirror rebuild` builds a complete new mirror at `<path>.rebuild-<stamp>` and
renames it into place, so **the running hub keeps answering `/v1/stats/*` from
the old mirror for the whole build** — unlike deleting the file, which would
cause a multi-minute `503 warming`. The live hub notices the swap on its next
refresher tick (default 300 s) and reopens; no restart is needed, and none
should be issued mid-rebuild.

**One process per mirror file (#105).** DuckDB locks the mirror file. A second
hub on the same file (a canary or test hub without its own `[stats_mirror]
path`, or a swap's new hub started while the old one is still exiting) waits up
to `lock_wait_secs` (default 30) for the lock, then runs WITHOUT a mirror
(`/v1/stats/*` answers 503, log: "locked by another process … left untouched")
and leaves the file alone. Before cchv-v0.41.1 it renamed the live file aside
instead, and the live hub adopted an empty one and cold-built: on 2026-11-02 that
cost about 33 min of 503 and left 30 aside files (28 GB). So: give every extra
hub its own mirror path, and in a swap wait for the old hub's pid to exit after
`bootout` before `bootstrap`. A hub that started without its mirror needs a
restart once the other process is gone.

The rebuild is also the recovery path for any other Postgres-side `UPDATE` of a
mirrored column, and for a mirror suspected of being wrong for any reason: it is
derived state, so rebuilding it can never lose data.

One lesson from the migration is **deliberately not yet written up as a house
standard**: `0005` must take its locks *up front, in the ingest writer's order*,
or migration and live ingest deadlock — and `lock_timeout` does **not** save you,
because Postgres' deadlock detector fires first. Infra flagged it as a
`CONTEXT/PATTERNS` candidate but declined to author it from a headless poller;
it needs an attended session (see `81683f7b` on the lane for the fix itself).

## 2. Hub (on the always-on tailnet node)

Build it:

```bash
cargo build --release -p hub
# binary: target/release/hub
```

Create a config file (`/etc/cchv/hub.toml`). The `tokens` table maps a bearer
token to the machine id it authenticates — one entry per machine:

```toml
database_url = "postgres://cchv:CHANGE_ME@localhost/cchv_archive"
bind_addr = "0.0.0.0:8787"   # reachable over the tailnet

[[tokens]]
token = "GENERATE_A_LONG_RANDOM_SECRET_FOR_MBP"
machine_id = "11111111-1111-1111-1111-111111111111"
label = "mbp"

[[tokens]]
token = "GENERATE_A_LONG_RANDOM_SECRET_FOR_M4M"
machine_id = "22222222-2222-2222-2222-222222222222"
label = "m4m"
```

> The `machine_id` here must match the id the daemon reports (see step 3 — the
> daemon prints its id on first run, or you can pre-seed it).

**Token kinds.** Three, in two tables:

| entry | may | is refused (401) on | m4m launcher source |
|---|---|---|---|
| `[[tokens]]` | everything: reads, ingest under its machine id, journal writes, identity aliases | — | the Mac template + `kv/infra/cchv/hub-tokens` |
| `[[tokens]]` with `ingest_only = true` | `POST /v1/ingest` under its own machine id | every read, every other write | `kv/agents/cchv/<guest>` |
| `[[readers]]` (`token`, `machine_id`, `label`) | every authenticated GET | any method but GET/HEAD/OPTIONS, on any path | `kv/agents/cchv-readers/<reader>` |
| `[[readers]]` with `stats_only = true` (cchv-v0.41.0+) | `GET /v1/stats/daily`, `GET /v1/stats/tool-calls` | everything else, `/v1/login` included (**403**) | `kv/agents/cchv-stats-readers/<name>` |

Readers have their own table on purpose: a hub binary older than cchv-v0.37.0
does not know it, ignores it, and grants the token nothing (fail closed). Both
entry types refuse unknown fields, so a stray `read_only = true` under
`[[tokens]]` (the cchv-v0.36.0 format, never minted) fails the load instead of
loading as a full token. The read-only refusal is a router layer, so a write
route added later refuses a reader with no code of its own (OpenSpec
`read-only-tokens`, security review ac/security 8c52aa9).

Both launcher sources hold `token` (64 lowercase hex) and `machine_id`
(lowercase UUID); the entry's label is the child's name. A malformed child is
skipped and logged. **A duplicate is fatal:** a token string or machine id that
appears twice anywhere in the rendered file (Mac entries included) stops the
launch, and the launcher does NOT fall back to the cached runtime file; the hub
itself refuses the same at load. The hub's AppRole needs read and list on both
paths; each client reads only its own leaf.

**Stats readers (`stats_only`).** For services that store counts and must read
no message: monitoring's dashboard loader and quota-tap (OpenSpec
`stats-read-api`, security's D3 condition 3). The scope comes from the folder the
token is minted in, `kv/agents/cchv-stats-readers/<name>`; the launcher renders
those children as `[[readers]]` with `stats_only = true`, so nothing inside a leaf
decides it. **Infra:** the hub's AppRole needs read and list on that folder too.
A hub older than cchv-v0.41.0 refuses a config with `stats_only` at load (unknown
field), so render these only once the hub is 0.41.0 or later.

**Revoking a reader (or guest).** Delete its bao leaf, relaunch the hub
the way §2b does (bootout + bootstrap), then confirm the label is gone from the rendered runtime file:
`grep -c 'label = "<name>"' ~/.config/cchv/hub.runtime.toml` must print 0. A
launch that cannot reach bao reuses the cached runtime file, which still holds
the revoked token, so a revocation is only done when that count is 0 and the
token answers 401 on `GET /v1/projects`.

**Stats-read routes (cchv-v0.41.0+, OpenSpec `stats-read-api`).** Two GET routes
for services, both **lab sessions only for a lab reader, in observe as under
enforce** (security's D3 ruling (a)): a client session adds nothing to any count.
Both take only the parameters below (any other is 400) and at most 31 days. A hub
without `[client_scope]` answers them 503 for lab and stats-only readers rather
than serve every session; nothing in either answer moves when only client data is
ingested.

- `GET /v1/stats/daily?from=YYYY-MM-DD&to=YYYY-MM-DD&tz=<IANA>`: one row per local
  day and project. Defaults: `tz` Europe/Rome, `to` today, `from` 30 days before.
  Answers `{from, to, tz, unscanned_excluded, rows}`. From the stats mirror (503 while it builds).
  Columns (monitoring's names):

  | column | meaning |
  |---|---|
  | `day`, `project` | local day; the project identity's display name (identities that share a name share a row) |
  | `space` | `ac` on every row (no client row under ruling (a)) |
  | `sessions` | distinct sessions with a row that day |
  | `messages` | rows with content (#41's conversation items), not `/v1/stats/global`'s rows-with-a-role |
  | `turns` | user rows with non-tool-result content, minus compaction boundaries, per session and day |
  | `tokens_in`, `tokens_out` | usage sums, deduplicated as in `/v1/stats/global` |
  | `active_seconds` | per session, gaps between consecutive rows, each capped at 300 s |
  | `ac_messages` | always null (not derivable from what is stored) |
  | `compactions` | `compact_boundary` rows |
  | `cost_usd` | reported cost; null when no row reported one |

- `GET /v1/stats/tool-calls?prefix=<name>&since=<RFC 3339>`: tool calls since T
  (at most 31 days back) whose name equals `prefix` or ends in `__<prefix>`.
  Answers `{since, last_message_at, unscanned_excluded, by_tool: [{tool, server, count}], by_host:
  [{host, count}]}`. From Postgres. Codex MCP calls count from cchv-v0.41.0 on,
  under `mcp__<server>__<tool>` (#102); earlier Codex calls stay `exec`.

**A 200 to a lab reader is complete (from the release after cchv-v0.42.1;
openspec `stats-stale-after-generation`).** After a client-scope generation
change, every session is unscanned until `client-scope sweep` stamps it, and a lab
reader never sees an unscanned session. Both routes therefore answer **503**
(reason: `N lab sessions in the window are unscanned under generation G; a
client-scope sweep stamps them`) while a session in the window whose class is
`none` or unset carries another generation and was last written more than 15
minutes ago. Run the sweep, and the routes answer 200 again. Such a session written
within the last 15 minutes (the sweep skips sessions an ingest touches) is left out
instead, and both answers carry the count as `unscanned_excluded`. An unscanned
client-class session is hidden whatever its stamp and does not count. A full-scope
reader sees unscanned sessions, so its `unscanned_excluded` is always 0. The hub
never sweeps by itself.

**The mirror rebuild with cchv-v0.41.0.** The mirror gains three columns
(`has_content`, `prompt`, `compaction`) that need the Postgres row, so the first
start of 0.41.0 resets the mirror file (schema version 2) and builds it cold:
**every `/v1/stats/*` route answers 503 + `Retry-After` for the build, about 8
minutes** (497 s measured for the last full build). Announce it with the swap;
`/v1/healthz/stats` shows the build. A later binary bumps the version only when a
new mirrored column needs it.

**Client scope (OpenSpec `hub-client-read-scope`).** This keeps client sessions away from every
reader that is not Claude-only. Off unless `hub.toml` has:

```toml
[client_scope]
routing_file = "/Users/ac/.config/cchv/distill-routing.toml"        # the distiller's
floor_file   = "/Users/ac/.config/cchv/distill-routing.floor.json"
enforce      = false   # observe: classify and count, hide nothing
```

- **The flag.** Every session gets a sticky client class.
  - *What sets it:* the routing file's path markers, matched against the project path, the
    project's name, git remote and main checkout path, the session row, every `content` and `raw`
    string, `search_text`, `cwd`, tool inputs and results. An unknown content block type is
    `unreadable`. Content terms are not used for the flag.
  - *When:* at ingest, in the batch transaction (a batch that only updates a project row raises
    that project's sessions too), and in the sweep (`cchv-hub client-scope sweep [--dry-run]`).
  - *After a release that changes the extractor:* the generation does not move, so run
    `cchv-hub client-scope sweep --rescan` once (dry run first). It reads the sessions already
    stamped lab again, raise-only.
  - *Unscanned:* a session not scanned under the current generation counts as client.
  - *Bad routing file:* a missing, invalid, below-floor or changed file is `unknown`, and every
    session counts as client.
  - *Narrowing:* a removed or replaced marker is `unknown` until `client-scope accept-routing`.
    So is a newly registered instruction block (below).
- **Registered instruction blocks** (OpenSpec `client-scope-instruction-subtraction`). Claude Code
  injects ac's instructions files into every session (an `instructions` attachment, and again in
  the `api-request-blob` rows). A file whose text names a client folder would mark every session.
  The routing file's owner can register exact versions of such a file:

  ```toml
  [protected]
  instruction_blocks = [
    { sha256 = "…", bytes = 7137, head_sha256 = "…", git_repo = "…", git_commit = "<40 hex>",
      git_path = "private_dot_config/claude/CLAUDE.md", form = "injected" },   # and form = "search"
  ]
  ```

  - *Entries:* `cchv-hub client-scope instruction-entry --git REPO REV:PATH` prints both entries for
    a file at a commit: as Claude Code injects it (trailing whitespace removed), and its
    `search_text` form (whitespace collapsed). Register both. It refuses a file whose edges could
    carry part of a live marker or a `%` escape (security review U5); at match time such an
    occurrence is scanned anyway. A block under 256 bytes, a malformed entry or two descriptors
    for one sha256 make the policy `unknown`.
  - *What it does:* every occurrence of a block that starts at a word start (offset 0 or after
    whitespace) is removed from a message string; the rest of the string, and every other string,
    is still matched. Nothing is skipped by row or attachment type, so a client file injected next
    to the block still marks. `cwd` is matched exactly.
  - *Before registering:* `cchv-hub client-scope census --routing CANDIDATE --floor CANDIDATE_FLOOR
    --ids` (read-only) re-reads the sessions stamped client under the candidate and lists those
    that would be lab. The candidate must keep the live markers.
  - *Allowed sources:* `hub.toml` lists the only git sources a block may come from (security
    review V1); with none listed, no block can be accepted:

    ```toml
    [client_scope]
    instruction_sources = [
      { git_repo = "/Users/ac/.local/share/chezmoi", git_path = "private_dot_config/claude/CLAUDE.md" },
    ]
    ```

    `[client_scope]` refuses unknown keys, so add this line only once the hub that knows it (the
    release after 0.41.0) is live, never before the swap.
  - *Accepting:* a new block is a narrowing, and the hub never accepts one on its own, not even on
    an empty accepted set. `client-scope accept-routing` refuses a source not on the list (repo
    compared canonically, path exactly), re-derives every block from its `git_commit` with
    `git cat-file blob`, and refuses on any mismatch. Its audit row lists each hash with its form,
    repo, commit and path. The
    owner writes the routing file and its floor record, then the pg1 writer runs `accept-routing`
    before the hub's next refresh, so there is no `unknown` window.
  - *Classes only rise:* sessions marked before the registration stay client. Each one goes back
    to lab only through `client-scope clear`, on the census list and the client desk's word.
- **Who reads what.** Machine tokens, `[[readers]]` and the trusted Tailscale identity are lab
  read. With `enforce = true` they never get a client session, path, journal entry, thread, stats
  row or identity: a hidden row answers exactly as a missing one.
  `[[client_readers]]` (`token_sha256`, `machine_id`, `label`) read everything and write nothing.
  The launcher renders them from `kv/agents/cchv-client-readers/<name>` as the token's sha256,
  never the token.
- **Holders.**
  - The distiller reads with `kv/agents/cchv-client-readers/distiller` (cached
    `~/.config/cchv/distill-client-token`, mode 600, never from the environment) and writes with
    the machine token.
  - A browser trades a token once at `POST /v1/login` for an `HttpOnly` cookie of the same scope
    (8 h); `DELETE /v1/login` signs out.
- **Probe.** `GET /v1/healthz/client-scope` reports the effective `mode`, the `policy` and counts
  only. It answers 503 when the policy is unknown, or when the latch overrides a config that says
  observe.
- **The latch.** The first start with `enforce = true` sets the latch. After that, `enforce = false`
  still enforces (a stale cached render cannot lift it). Only
  `client-scope unlatch --reason … --approved-by …` does, and it is audited. Roll back to an
  enforcing build, never to one older than this change.
- **Audited actions** (pg1 writer, on ac's row; for client sessions with the client desk's word):
  - `client-scope accept-routing`;
  - `client-scope clear --session N`;
  - `client-scope unlatch`;
  - `client-scope restamp-history --from FILE --dry-run | --approved-by …`, which makes an
    unstamped journal entry lab again only when the distiller's live router listed it (design
    R3-E8). It never runs before its code review and release (0.40.0), and then in this order:
    1. On m4m, `cchv-distill --restamp-history ~/.local/state/cchv/restamp-<date>.json` (hub GETs
       only, no model call). It refuses another generation, protect-all routing, or a lab caller
       under enforce. It prints counts only, and the file lists only restampable entries.
    2. Its counts go to security and the client desk.
    3. The pg1 writer runs `--from FILE --dry-run`, which applies the same re-checks and writes
       nothing.
    4. ac's row, with the client desk's word.
    5. The pg1 writer runs `--from FILE --approved-by …`, within 24 h of step 1. Each restamp
       commits together with its audit row (file sha256, distiller version).
    6. The file goes to the trash after the apply, or after 24 h, whichever comes first.

  Every action writes a row in `client_scope_audit`.
- **Stats.** The mirror copies each session's class and generation. Lab statistics come from
  visible sessions only, and answer 503 while the mirror is older than the last session that turned
  client.

Run it (systemd unit, Linux node):

```ini
# /etc/systemd/system/cchv-hub.service
[Unit]
Description=CCHV archive hub
After=network-online.target postgresql.service

[Service]
Environment=HUB_CONFIG=/etc/cchv/hub.toml
Environment=RUST_LOG=info
ExecStart=/usr/local/bin/hub
Restart=on-failure

[Install]
WantedBy=multi-user.target
```

```bash
sudo systemctl enable --now cchv-hub
curl http://<tailnet-host>:8787/v1/healthz   # {"status":"ok","db":"up"}
```

Transport security is provided by Tailscale (WireGuard); the bearer token gates
access. TLS termination (e.g. behind a reverse proxy) can be added later.

### Optional: serve the static archive browser at `/`

The hub can host the standalone archive webapp (a backend-free build of the
viewer's Archive mode) so one process serves both the UI and the API —
same-origin, so no CORS or mixed-content concerns:

```bash
just archive-web-build        # in the cchv repo → dist-archive/
```

> **Deploy-request verify rule (house deployment).** When relaying a webapp swap
> to home-network (infra), quote the asset content-hash (`assets/archive-<hash>.js`)
> **only from the immutable released CI artifact** — never from a local `dist-archive/`
> build dir. Local rebuilds are not bit-reproducible, so a hash read from the build
> dir can go stale against the released tarball (this is how a stale `Cqi5MIOj` +
> `cac62595` pair got quoted once, costing a confirm round-trip). Corollary: a
> tarball sha1 is not reproducible either — use the content-hash from the release as
> authoritative, not the tarball checksum.

Then either add to `hub.toml`:

```toml
static_dir = "/path/to/dist-archive"
```

or set `HUB_STATIC_DIR=/path/to/dist-archive` when running from env vars
(TOML mode ignores env, same precedence as every other hub setting). `/v1/*`
routes always win over static files; static assets are served without auth
(the bearer token still gates all data endpoints). Unset = `/` stays 404,
exactly the pre-static behavior. First visit shows a connect screen (hub URL
+ read token, persisted in that browser's localStorage) — with same-origin
hosting the URL is just the page's own origin.

### Credential findings and redaction (`[redaction]`, cchv-v0.23.0+, #34)

Every ingested message is scanned for credential shapes (`pem` private keys,
known token `prefix`es, `bearer` headers, secret-named `assign`ments, and the
password part of a URL's userinfo, `scheme://user:secret@host`, as `userinfo`). Each hit
becomes a `credential_findings` row (rule, count, key *names*, redacted or not),
never the value. A rule listed under `redact` also replaces the value with
`[REDACTED:<rule>]` in `raw`, `content` and `search_text` before storage; an
unknown rule id is a startup error. Env-configured hubs are flag-only.

ac's day-one choice (2026-10-10, asks row a1009-03): redact `pem` and `prefix`,
flag `bearer` and `assign`:

```toml
[redaction]
redact = ["pem", "prefix"]
```

`userinfo` (OpenSpec `userinfo-credential-rule`) is flag-only until
security adds it to `redact`: a git credential-store line carries a bare token no
other rule can see. It skips templates, `$` variables, `*` masks and short display masks
(`ab12...cd34`); words like `changeme` are findings. It reads the authority up to its last
`@`, takes a token in the user position, and replaces exact repeats of a detected
secret across the message. The one-off real run works without the setting:
`hub findings redact --rule userinfo --expect <row> --max-rows N`.

Applies from the next hub start, to new ingest only. Rows already archived are
rewritten only by the real run below; the Mac-side transcript files are never
touched, so a finding still means "rotate".

**The real run (`hub findings redact`, #34 task 3.3).** It runs the same dry run
first and rewrites exactly the rows that dry run lists, for the rules named, and
nothing else:

```bash
hub findings dry-run  --rule pem --rule prefix --expect <known leak>      # read N rows
hub findings redact   --rule pem --rule prefix --expect <known leak> --max-rows N
hub findings dry-run  --rule pem --rule prefix                            # expect 0 hits
```

**A known, revoked value (`--literal-fingerprint`, cchv-v0.44.3).** For a secret already leaked and revoked that
no detector shape matches, pass the exact values on stdin (one per line, never argv). The flag adds the `literal`
rule; each value must be 16 bytes or more. Findings carry no value; add `--fingerprint-key-file` to tell hits apart.

```bash
printf '%s\n' "$OLD_VALUE" | hub findings dry-run  --literal-fingerprint --expect <known row>
printf '%s\n' "$OLD_VALUE" | hub findings redact   --literal-fingerprint --expect <known row> --max-rows N
printf '%s\n' "$OLD_VALUE" | hub findings dry-run  --literal-fingerprint        # expect 0 hits
```

- **Refusals, all before the first write:** no `--rule`; a missed `--expect`
  (verdict COULD NOT LOOK); more rows than `--max-rows`. `--max-rows` is required:
  it is the row count the operator read from their own dry run, so a scan that grew
  since stops the run.
- **Per row, one transaction:** the row is re-read `FOR UPDATE`, and its hits for the
  named rules must equal the dry run's field by field, or that row rolls back and the
  run stops. Rows already rewritten stay rewritten; rerunning the same command finds
  nothing left in them.
- **What a rewrite touches:**
  - `raw`, `content`, `search_text`, with `text_search` regenerated from them;
  - `message_id`;
  - the findings rows, upserted as `redacted`;
  - `ingest_xid`, restamped so the row's journal day reads dirty and is re-distilled
    (expect `/v1/healthz/journal` to show those days pending until the distiller drains
    them; days older than its horizon need a `--backfill`);
  - tool rows, re-derived only when the redacted payload extracts differently.
- **Needs no rebuild:** the stats mirror holds no message text.
- **Not reached:** journal text already distilled from those days stays as it is until
  re-distilled (scanning it is out of scope, task 3.4), and the Mac-side files.
- **Backups:** take a fresh pg1 backup point first. The run cannot be undone from the
  database, because the replaced values exist nowhere else in it.

Monitoring: `GET /v1/healthz/findings?since=24h` is unauthenticated like the
other health checks and carries counts only: `200` (`status: ok`) while no
finding was recorded in the window, `503` (`status: findings`) once one was,
with `total`, `by_rule`, `redacted` and `latest_detected_at`. The Gatus check on
it pages infra to rotate the credential (Q-b). `messages_by_rule` leaves a rule
out when it has no messages in the window, and the paging conditions rely on
that (`has([BODY].messages_by_rule.pem)`); `messages_by_rule_all` carries every
rule with an explicit `0`, for per-rule thresholds (`< N`), since a Gatus
condition on a missing path fails (ac/security#14). The authenticated
`/v1/findings/summary` returns the same counts. To see where a hit is, run
`hub findings dry-run --since 24h`: read-only, it prints locations and value
shapes, never values. Its `--since` is **not** the check's window. It filters on the
message `timestamp`, while the check counts `detected_at` (ingest time), and a NULL
timestamp never passes it. Every archived Cursor session has NULL timestamps on all its
rows (25 of 25, plus 3 Codex and 1 Antigravity session; `/v1/sessions` from ac-mbm5 at
2026-10-10T16:18Z, all 5,351 sessions). So `--since` never reaches them. Drop `--since`
to include them.

**`503` is this check's steady state, not a window after a deploy, and tuning the `assign`
deny list (#34 task 4.3) will not change that on its own.** Measured from ac-mbm5 at
2026-10-10T15:59Z, six minutes after the cchv-v0.24.0 restart: `total` 181 in 24 h
(`assign` 177, `bearer` 4, `redacted` 0), 21 in the last hour, and `latest_detected_at`
15:58:29Z, which is after the restart. `assign` and `bearer` are flag-only, so they keep
adding rows. The window empties only after 24 h with no hit at all. The 181 rows are not
a day's sample. Infra's pg1 reading at 16:08:08Z (relay `d5ba399b`) puts the oldest at
11:24:23Z, so they cover the detector's whole life since cchv-v0.23.0 went live (11:10Z):
4 h 34 min, about 40 rows and 14 messages an hour. Nothing new arrived between 15:58:29Z
and 16:08:08Z, which is too short to read as a change. The key names show why tuning
cannot clear it: `password` alone is in 11 of the 63 messages, and no key-name deny list
can drop `password` (breakdown in #34 task 4.3). The Gatus check (infra `3219fc0`) went live before the tuning it
was meant to follow, and that order was our relay's. While the check is red it cannot
signal a new finding. If the alert fires on the state change, as Gatus alerts normally
do, the next real credential sends no page.

A row is one message × stored field × rule, so one hit can be up to three rows (`raw`,
`content`, `search_text`). The 4.3 tuning input is already in the table and needs no
full scan: `key_names` holds the secret-named keys and never a value.

```sql
SELECT cf.rule, coalesce(k, '-') AS key_name,
       count(DISTINCT cf.message_ref) AS messages, count(*) AS rows
FROM credential_findings cf
LEFT JOIN LATERAL unnest(cf.key_names) AS k ON true
WHERE cf.detected_at > now() - interval '24 hours'
GROUP BY 1, 2 ORDER BY 3 DESC;
-- where the hits come from (machine, session); still no values
SELECT mc.hostname, s.session_id, count(DISTINCT cf.message_ref) AS messages
FROM credential_findings cf
JOIN messages m  ON m.id = cf.message_ref
JOIN sessions s  ON s.id = m.session_id
JOIN machines mc ON mc.machine_id = m.machine_id
WHERE cf.detected_at > now() - interval '24 hours'
GROUP BY 1, 2 ORDER BY 3 DESC LIMIT 20;
```

### Optional: semantic journal search (embed model directory)

Semantic + hybrid `mode=` on the `/v1/search` journal leg needs a local
sentence-embedding model on disk — the hub embeds in-process on CPU (no
network, no keys). Absent/broken directory = keyword-only with
`journal_degraded: true` on semantic requests, never an outage.

Stage the model once (bge-small-en-v1.5, ~128 MB total):

```bash
MODEL_DIR=~/.config/cchv/embed-model   # any path; m4m house convention
mkdir -p "$MODEL_DIR" && cd "$MODEL_DIR"
for f in config.json tokenizer.json model.safetensors; do
  curl -sL --fail -O "https://huggingface.co/BAAI/bge-small-en-v1.5/resolve/main/$f"
done
```

**Wire it on the branch the hub actually uses — this is a hard either/or, not
two interchangeable options, and the wrong branch fails silently:**

- **`HUB_CONFIG` is set → TOML only. The env var is ignored entirely.**
  `HubConfig::load()` returns as soon as it has parsed the file; it never
  merges env. Put `embed_model_dir = "<MODEL_DIR>"` in that TOML.
  The house m4m LaunchAgent is this branch — `cchv-launch hub` renders
  `hub.runtime.toml` and exports `HUB_CONFIG`, so exporting
  `HUB_EMBED_MODEL_DIR` there does nothing.
- **`HUB_CONFIG` unset → env only.** Set `HUB_EMBED_MODEL_DIR=<MODEL_DIR>`
  (alongside `DATABASE_URL` etc.).

Setting the wrong one yields a *fully green* deploy — clean `healthz`, green
Gatus check, no error line anywhere — with semantic search silently off. The
only honest check is a paraphrase probe (below). Same precedence as every
other hub setting (`static_dir`/`HUB_STATIC_DIR`, …).

The model loads lazily on first use; a background sweep embeds journal
entries at startup, on an interval, and after journal writes. **Budget tens of
seconds for the first sweep, not "a few"** — CPU embedding of 101 entries took
~37 s on m4m (model loaded → `embedding sweep pass` logged once with
`embedded=101 failed=0`). The gap reads like a hang; it is not, do not roll
back through it. Embeddings are derived data — `DELETE FROM
journal_embeddings` is always safe (the sweep regenerates).

Verify it is really on — deploy assertions and symbol probes cannot see a
feature wired off, so run a paraphrase probe whose wording does not appear in
the text (`scope=journal`): `mode=keyword` should return **0** hits and
`mode=semantic`/`mode=hybrid` should return several. The keyword zero is what
makes the semantic hits mean anything. Also check `mode=` omitted still
returns the old keyword result, byte-compatible.

**`journal_degraded` is ABSENT on healthy responses, not `false`** (the field
is `skip_serializing_if = "Option::is_none"`, so pre-`mode=` responses stay
byte-identical). Grepping for `"journal_degraded": false` finds nothing on a
healthy hub — absence is the healthy reading; presence with `true` means the
semantic leg fell back to keyword.

> **House deployment:** bind the hub to the node's tailscale IP (not `0.0.0.0`),
> follow the tailnet-services pattern (`~/_sync/dev/CONTEXT/PATTERNS/
> tailnet-services.md` — ideally Tailscale Serve `:443` for in-tailnet TLS), and
> wire a Gatus uptime check on `/v1/healthz` per `PATTERNS/monitoring.md` when it
> goes live. Bearer tokens live in OpenBao (`kv/infra/cchv/hub-tokens`; 1Password
> vault `AC-DevOps` is the human vault + fallback), referenced by path/item title,
> never committed.

### The hub host must stay awake (m4m)

The hub assumes its host is always on, and nothing in it can serve through a sleep.
m4m's AC power setting is `pmset -c sleep 1` (idle sleep after one minute). From
2026-10-10 to 10-13 it stayed awake only because coreaudiod happened to hold audio
sleep assertions. They released at 2026-10-13T23:15:26Z and m4m began idle-sleeping
and dark-waking: 37 sleeps by 08:00Z the next day.

What that looks like:

- **While asleep:** every Gatus cchv check times out, plain `/v1/healthz` included.
- **On each dark wake:** the 10 pooled pg1 connections are dead (`ping on idle
  connection … Connection reset by peer`). Requests wait past the 5 s
  `acquire_timeout`, so `healthz` returns 503 after exactly 5 s and ingest or journal
  POSTs return 500. Every stall on 2026-10-14 began 5–20 s after a DarkWake in
  `pmset -g log`.
- **The distiller:** a model call that spans a sleep "hangs" for as long as the Mac
  sleeps, so the backlog drains at the pace of the wakes. `/v1/healthz/journal` stays
  `stale` meanwhile.

**Diagnose a hub stall on m4m against `pmset -g log` first** (local time, `+0200`).
Pool timeouts that line up with DarkWakes are this, not the database. No hub change
fixes it: `acquire_timeout` is doing its job.

Fix: a keep-awake on AC. An interim no-sudo `caffeinate -s` LaunchAgent went on m4m
2026-10-14. The permanent power policy is ac's decision, asks row
`gestore-lab.a1014-01`; the recommendation is to stay awake on AC.

## 2b. House deployment: swapping the m4m hub binary

> **Swap proof, from `cchv-v0.21.0` on: read the version off the running hub.**
> `GET /v1/healthz` carries `"version"` (`build-identity-surfaces`, #39), so the
> proof that a swap took is one unauthenticated GET, for every release, including
> ones that add no route:
>
> ```bash
> REL=0.21.0   # the tag minus `cchv-v`
> got=$(curl -fsS "$HUB/v1/healthz" | jq -r .version)
> [ "$got" = "$REL" ] && echo "swap proven: $got" || { echo "NOT swapped: running $got, expected $REL"; exit 1; }
> ```
>
> Compare with `=`, never a prefix/substring match (`0.18.1` is a prefix of
> `0.18.10`). A pre-0.21 hub answers with **no** `version` key (`jq` prints
> `null`), which the `=` test correctly reads as "not swapped". Everything below
> about route probes, header probes and 405-vs-404 is the history of how this
> was proven **before** the field existed; keep it for the record and for a hub
> older than 0.21, not as the procedure. Never re-hash the installed binary
> against the release `.sha256` — §2b's ad-hoc `codesign --force --sign -`
> guarantees the mismatch, so it proves nothing either way. **Gatus may report
> the field; it MUST NOT pin it** — infra's widen-before/narrow-after rule
> (`ac/infra`): a `== 0.21.0` condition nobody widens turns the next release
> into a false alarm.
>
> **Both halves, one read.** `GET /v1/healthz/journal` reports `hub_version`
> next to `last_tick_distiller_version` / `last_tick_distiller_blob` (#40). A
> release has two halves — this swap and the §3c distiller reinstall — and
> after the **first tick following both**, the two versions agree. Right after
> the hub swap and before that tick, a skew is expected and says nothing; a
> skew that persists past a tick means the distiller half is still the old
> copy. A `null` distiller identity means a pre-0.21 distiller is ticking.
>
> **Ship the binary as a release asset with a `.sha256` — that is the default
> path for a tagged release.** (Was: "not deployed from the GitHub Release";
> that is now false for tagged releases. Established on the v0.11.2 deploy,
> 2026-07-20, thread 51a74a49.) The workflow attaches
> `cchv-hub-<version>-aarch64-apple-darwin` (`<version>` = the tag minus the
> `cchv-v` prefix) plus its `.sha256` to the `cchv-vX.Y.Z` release — that exact
> string is what to grep the release for; infra downloads it, checks the digest
> against the asset's `.sha256` *and* the GitHub API's own `digest` field, and
> stages it at `~/.config/cchv/staging/`. This removes the local cargo build,
> the cross-Mac `scp`, and — the expensive one — the "swap `<sha>`" ambiguity
> between *pushed* and *actually staged on m4m* that has cost round-trips
> before. Only when no release asset exists does the old path apply: build
> locally → stage on m4m → relay → swap. **Proven end-to-end on `cchv-v0.12.0`**
> (2026-07-21, thread 3dc909f8): the first tag after the CI change, all three
> assets uploaded by `github-actions[bot]`, and infra's `shasum -a 256 -c`
> consumed the `.sha256` straight from download with no massaging.
>
> **The green that authorizes a deploy is scoped to the workflow that builds
> the asset.** What made a red `Rust Tests` on `main` a non-stopper for the
> v0.17.0 swaps was provenance, not seniority: the deployed assets come out of
> `server-release.yml`, a separate and green workflow, so the red run never
> touched a shipped byte. The moment a deploy asset starts coming out of a red
> workflow, that red IS a deploy stopper — re-derive the scoping whenever the
> CI layout changes instead of caching the conclusion. (Infra flag on the
> v0.17.0 thread `e05b6f2e`, msg `910ee098`; recorded on their side in
> `hosts/m4m.md` with the failure's named owner.) The re-derive clause got its
> worked counterexample the same day: the very commit that fixed the red
> (`258345fa`) also moved cargo audit off the push gate into
> `security-audit.yml`, so any workflow set these records name is one reshuffle
> stale — at swap time, read the tag's checks fresh
> (`gh run list -R "$FORK" --commit <tag-sha>`) instead of trusting a cached
> list. (Infra ack `3c7909c9`, same thread; their `hosts/m4m.md` entry says the
> same out loud.)
>
> **The digest proves what was installed, never which rev it is.** A macos-14
> runner build and a local Mac build of the same rev are differently
> linker-signed files, so a matching `.sha256` only says infra installed what we
> published. Naming the rev on the *installed* file still takes a symbol probe
> (`strings -a`, as for the sync-daemon below), so keep announcing the
> added/removed strings per rev in the handoff — the release asset does not
> make that line redundant.
>
> **And never re-hash the *installed* file to verify a swap took.** Step 4's
> ad-hoc `codesign` guarantees the live binary can never hash to the asset's
> sha256 — a mismatch there is the expected state, not a failed swap, however
> much it reads like one. Audited by infra on the v0.15.0 install
> (2026-07-25, thread `4bd0ad43`): live `80828947…` vs asset `65b0f6b0…`,
> the live file 71,184 bytes *smaller* — yet stripping both signatures
> (`codesign --remove-signature` on copies) leaves the same 15,243,616 bytes
> with a byte-identical payload (everything past the load commands hashes
> `b8c7c1bd…` on both; the whole stripped files differ in exactly one byte,
> inside the load-command region). The `codesign -dv` tell: live
> `Identifier=cchv-hub-<40 hex>` (ad-hoc, derived from the filename at
> install) vs asset `Identifier=hub-7d6fcdf5865f0c25` (CI). So the sha256
> agreement above is load-bearing only *before* the copy — relay digest,
> `.sha256` sidecar, GitHub API digest, which is where this recipe puts it;
> after the copy, a file hash answers a different question than the one being
> asked. Verify the installed rev by behaviour instead: a symbol probe, a
> route flip (v0.14.0's 404→200), or a response header (v0.13.1) — all
> signature-independent. Third member of the marker-trap family, after the
> v0.11.1 class fragment and the v0.14.0 CSS chunk: a check that looks
> stricter than the real one while answering something else. (Recorded
> infra-side in `hosts/m4m.md` next to the v0.15.0 rev probe.)
>
> Either way, **do not `cp` a new binary over the live one in place.** macOS
> caches the code signature per inode; overwriting in place with a
> differently-linker-signed binary trips the kernel's signature check and the
> process is killed on every spawn with `OS_REASON_CODESIGNING`. A hung
> `launchctl kickstart -k` then wedges the job in `spawn scheduled`.
>
> **Relay sizing: the 900 s split is RETIRED (2026-07-27, home-network
> `1396e9e`, closing their #34).** A full deploy — binary swap + a multi-minute
> backfill + webapp swap + verify — now fits in **one** message: the
> supervisor's `CLAUDE_TIMEOUT` is **3600 s**, not 900 s (home-network
> `6c67445`, 2026-07-25; per-host override `RELAY_SUPERVISOR_TIMEOUT`), and a
> timeout no longer NAKs like a transient failure — `rc=124` gets its own branch
> with a budget of **2** deliveries instead of 4, then `term()` plus a
> priority-5 ntfy. So split a deploy only when splitting *buys* something (the
> §2b/§2c split still chooses the dependency-ordered divergence direction and
> keeps each blast radius small), never to fit a ceiling.
>
> **What replaces the split: publish a checkpoint after every irreversible
> step.** `tools/relay-outcome --msg-id <id> --checkpoint "<what irreversibly
> landed>"` after the binary swap, after the backfill, after the webapp swap —
> that is how a replayed handler learns what a killed predecessor already did
> instead of inferring it (mandatory for mutating asks under agent-relay spec
> v2.15). **The test is replay-safety, not the tool** (v2.15, home-network
> `527bbb4`): committing and pushing content edits needs no checkpoint — a
> redelivery finds them present and writes nothing new — but a `cchv-v*` tag
> push, a release publish, or a force-push is a mutating step in git clothing
> and gets one. Read a thread's whole `RELAY_AUDIT` trail with `tools/relay-history
> --msg-id <id>` (exit 3 = no events found). **The replay window is not zero**:
> one retry is still permitted, but delivery 2+ now gets a warning block
> prepended to its prompt with the probe ladder inline, instead of the
> byte-identical prompt that gave the v0.14.0 handlers no way to know. Write
> §2b/§2c asks end-state-shaped regardless — the §2c rule below is unchanged by
> any of this.
>
> **A checkpoint's absence does not prove nothing landed** — a handler killed
> mid-step publishes nothing at all. Probing live state remains the check that
> settles it, and here that means probing by **content** (symbol probe, route
> flip, response header), never by hash: step 5's ad-hoc re-sign guarantees the
> installed file cannot hash to the published asset (the paragraph above).
> Detail: home-network `docs/2026-07-27-relay-timeout-replay-safety-design.md`
> and `debug-logs/2026-07-19-ac-mbm5-relay-supervisor-timeout-redelivers-completed-work.md`.
> Spec-copy caveat as announced: the runtime behaviour above is live on both
> Macs (supervisors restarted 2026-07-27 21:33/21:34 CEST) while `relay-sync`
> has not run, so a conformance record reading **2.13** against spec **v2.15**
> is expected and reconciles on the next fleet sync — do not chase it. The drift
> is fleet-wide, not ours: infra's conformance doctor shows **all 10 participants
> stamped 2.13**, so v2.14 never synced either and the next daily `relay-sync`
> takes everyone to 2.15 in one step.

Working sequence (validated on m4m 2026-07-13, thread 7938448b):

```bash
STAGED=~/.config/cchv/staging/cchv-hub-<sha>          # the new binary
RELEASE_SHA256=<the digest the .sha256 sidecar, the GitHub API `digest` field and
                the relay all agree on — step 4b compares against this>
LIVE="$HOME/.local/bin/cchv-hub"                      # m4m's REAL target — see the note below
STAMP=$(date +%Y%m%d-%H%M)

# 1. Back up the currently-live binary (to staging, timestamped).
cp "$LIVE" ~/.config/cchv/staging/cchv-hub-preswap-$STAMP

# 2. Unlink the old binary FIRST — do not cp over it (inode codesign cache).
#    `trash` is the house rule and works the same here: either way the path is
#    unlinked and step 3 gets a fresh inode; step 1's backup is the rollback
#    point regardless.
rm "$LIVE"

# 2b. Assert the removal actually took before copying. This makes the
#     inode-codesign trap unreachable: the one way step 3 quietly becomes an
#     in-place overwrite is a removal that failed while the script carried on.
#     (Infra hardening from the v0.17.0 swap, thread e05b6f2e.)
[ ! -e "$LIVE" ]

# 3. cp the staged binary → a fresh inode.
cp "$STAGED" "$LIVE"

# 4. chmod — `gh release download` stages assets -rw-r--r--, and because step 2
#    removed the old inode, the cp above inherits the SOURCE mode: without this
#    the live binary is not executable and bootstrap fails to exec it.
chmod 755 "$LIVE"

# 4b. Hash the LIVE file against the RELEASE DIGEST. This window — after the cp,
#     BEFORE the re-sign — is the only one in which that comparison is exact, and
#     it costs nothing: the installed bytes are still the published bytes.
#     Strictly stronger than step 6b's `strings` marker and with none of the
#     marker-SELECTION risk (nothing to measure both ways, nothing to choose).
#     ORDER IS LOAD-BEARING: move this one line below step 5 and it inverts into
#     the "never re-hash the installed file" trap — the ad-hoc re-sign guarantees
#     a mismatch from then on. The two rules do not conflict; they govern
#     different moments of the same file.
#     (Infra, v0.21.1 swap 2026-08-23, thread a04d98a6 — used there and matched.)
[ "$(shasum -a 256 "$LIVE" | awk '{print $1}')" = "$RELEASE_SHA256" ]

# 5. Sign (the kernel rejects the cached signature otherwise). Since 2026-11-30
#    (macos-setup #114, manager-lab) the standard is `mac-sign`, not ad-hoc:
#    Apple Development identity, identifier `dev.cchv.hub` (daemon:
#    `dev.cchv.daemon`). Infra signs the STAGED copy before step 2, as for
#    v0.45.0, so a keychain prompt cannot leave the hub down; step 4b then hashes
#    the still-unsigned staged copy and `live == signed copy` is the assertion
#    after the swap. Exit 2 means refused, nothing signed. The very first signing
#    on each Mac raises ac's keychain prompt once: announce it to manager-lab.
/Users/ac/_sync/dev/macos-setup/bin/mac-sign "$STAGED" dev.cchv.hub

# 6. Eyeball the mode before restarting — must read -rwxr-xr-x.
ls -l "$LIVE"

# 6b. FALLBACK ONLY, when the binary was built locally and there is no published
#     digest for step 4b to compare against. Probe the LIVE path by CONTENT before
#     restarting — a wrong-path swap passes steps 1-6 intact, because cp CREATES
#     the file it was aimed at. By content, never by hash: step 5 has now run, so
#     a hash here answers a different question (unlike at 4b, one step earlier).
#     Pick the marker by MEASURING it against the outgoing binary first (see the
#     version-string trap below): a marker is only a marker if it counts 0 there.
strings -a "$LIVE" | grep -c '<the rev marker from the handoff>'   # expect 1, was 0

# 7. bootout + bootstrap — NOT `kickstart -k` (which can wedge in
#    "spawn scheduled"). If a prior kickstart hung, kill it first.
launchctl bootout  gui/$(id -u)/dev.cchv.hub 2>/dev/null || true
#    bootout returns before the job is gone; an immediate bootstrap then fails with
#    "Bootstrap failed: 5: Input/output error" (infra, v0.22.0 swap 2026-10-01).
until ! launchctl print gui/$(id -u)/dev.cchv.hub >/dev/null 2>&1; do sleep 1; done
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.cchv.hub.plist
```

**`LIVE` corrected 2026-08-16 (v0.18.1 swap, thread `8c5d5eb0`): it was
`/usr/local/bin/cchv-hub`, a path that has never existed on m4m.** The inline
comment ("whatever the plist ExecStart points at") was carrying the whole truth
while the code carried a wrong concrete value — and a concrete value is what gets
copy-pasted. Resolve it from the plist rather than from memory; on m4m the chain is
`dev.cchv.hub` → `~/.local/bin/cchv-launch hub` → `exec "$HOME/.local/bin/cchv-hub"`
(`scripts/cchv-launch.sh` line 229), so `$HOME/.local/bin/cchv-hub` is the target,
and it is what every swap since v0.16.0 has actually written to (the `chmod` and
exec-bit findings recorded above were all measured there).

The failure this invites is quiet, not loud: `cp`ing to `/usr/local/bin/cchv-hub`
**creates** that file, so every step of the recipe succeeds, `ls -l` shows
`-rwxr-xr-x`, `codesign` reports success — and the running hub is untouched. Every
check that looks at the *staged* copy passes; only a probe of the **live** path or
the **running process** can tell you nothing happened. That is the same shape as
this section's marker-trap family: a check that looks strict while answering a
different question. Probe `$LIVE` itself after step 5, as the recipe now does.

**The version string is NOT a rev marker — measure any candidate against the
OUTGOING binary before trusting it.** Fifth member of the marker-trap family
(v0.11.1 class fragment, v0.14.0 CSS chunk, v0.15.0 installed-file re-hash,
the permanent `x-total-count` header decoy), and the one the recipe invites
most, because `0.19.0` is the obvious thing to grep for. Measured by infra on
the v0.19.0 swap (2026-08-21, thread `576c10a3`): `strings | grep -c '0.19.0'`
returns **2 in the new asset and 2 in the outgoing v0.18.1 binary** —
dependency versions carry the same digits — so the probe is vacuously green
before the swap and proves nothing after it. Same failure mode as the class
fragment: a check that reads as strict while answering "does this file contain
some crate at 0.19.0", not "is this the new hub".

What infra used instead: `messages_session_timestamp_idx`, the migration's index
name, **counted 1 in the new asset and 0 in the outgoing binary** — i.e. a
string that only exists because of the change being shipped. That is the
general rule for choosing one: prefer a symbol the release *introduces* (a new
route, a new column/index name, a new error string) over anything derived from
the version number, and prove the 0 on the outgoing file rather than assuming
it. A relay handing off a rev marker should carry both counts, new **and** old.

> **From `cchv-v0.21.0` this entire marker-trap family is retired for the hub
> binary** — see the swap-proof block at the top of §2b. `GET /v1/healthz` now
> reports `version`, so there is no longer any reason to choose a `strings`
> marker, a class fragment, a new route, or a header for a *hub* swap: ask the
> running process what it is. Keep the passage above, because the reasoning still
> governs the **webapp** swap (which has no such field, only the bundle's
> embedded version) and because the family's shape — a check that reads as strict
> while answering a different question — recurs far beyond this file. What it no
> longer governs is the case it was written for.
>
> **One moment it does not cover, and infra caught this on the v0.21.0 deploy: step 6b,
> the probe of the *live path* taken BEFORE the restart.** The version field is served by
> the running process, so it cannot answer for a binary copied into place but not yet
> started — precisely the moment step 6b exists to check. A `strings` marker measured
> **both ways** still does that job (they used `last_tick_distiller_version`: 2 in the
> new asset, 0 in the outgoing one). So the two proofs cover **different moments** rather
> than one replacing the other: marker before the restart, version field after it.
>
> **And the pre-restart moment has a better probe than a marker, sitting in a window the
> recipe was walking straight past — new step 4b** (infra, v0.21.1 deploy 2026-08-23,
> thread `a04d98a6`; used and matched there). Between step 4 (`chmod`) and step 5
> (`codesign`) the installed file is *still byte-identical to the published asset*, so
> `shasum -a 256 "$LIVE"` against the release digest is an **exact** check where a marker
> is only a proxy — and it retires the marker-SELECTION problem entirely: nothing to
> measure both ways, nothing to choose, nothing that can read as strict while answering
> a different question. It is free in the literal sense; the bytes were already there and
> nobody was looking at them.
>
> **This does not contradict "never re-hash the installed file", and the reason is worth
> stating precisely, because the two rules are one step apart and look like each other.**
> That rule governs the file's state **after** step 5's ad-hoc re-sign, where a mismatch
> is guaranteed and therefore meaningless. Step 4b reads the **same path one step
> earlier**, where a match is exact. A hash of `$LIVE` is a valid check or a worthless one
> depending on which side of `codesign` it is taken — so the rule to carry is *"a file
> hash answers a different question after the re-sign"*, not *"never hash `$LIVE`"*. The
> shorter form was true of every window we had looked at, which is exactly how a rule
> ends up wider than its evidence.
>
> **The blind spot 4b shares with 6b, and does not close:** both read `$LIVE`, so neither
> can answer *"is `$LIVE` the path the plist actually execs"* — point them at the wrong
> path and both go green on the file you just wrote there. That question is answered only
> by resolving `$LIVE` **from the plist** (the correction below) and by the post-restart
> `/v1/healthz` `.version` read. Three checks, three moments: 4b = the right bytes are at
> this path, plist resolution = this path is the right path, healthz = the process is
> running them.
>
> Applies to any swap installed from a release asset — that has been the default path
> since `cchv-v0.12.0`, so in practice every swap from `cchv-v0.21.1` on. On the
> local-build fallback there is no published digest and step 6b's marker remains the only
> pre-restart probe.

**2026-10-10, `cchv-v0.23.0` → `cchv-v0.24.0` (release `ff940a33`; infra's readings in
relay `7524e78b`, their record `3219fc0`). All four steps landed. Two of the follow-up checks
could not fail.** Infra ran everything below on m4m except the lines marked as ours.

- Hub: digest `709889d6…`, agreeing three ways (sidecar, `shasum` of the download, API
  `digest`). At step 4b the live file hashed to the same digest. Bootstrap 15:53:40Z;
  `/v1/healthz` `.version` read `0.24.0` at 15:53:43Z. Backup
  `staging/cchv-hub-preswap-20261010-1753`.
- Route probes, GET, pre → post: `/v1/healthz/findings` 404 → 503;
  `/v1/journal/open-questions` 404 → 401. Controls: `/v1/projects` 401 → 401,
  `/v1/totally/bogus` 404 → 404, and `POST /v1/totally/bogus` 405.
- Migration: `_sqlx_migrations` max 11 → 12; `open_question_threads`, `resolved_threads`,
  `journal_thread_id_seq` and the `journal_entries_thread_links_aligned` check are present;
  `journal_entries` still 1,262 rows.
- Redaction: `[redaction] redact = ["pem", "prefix"]` went into the hub.toml **template**
  (backup `hub.toml.pre-0.24.0`) and `cchv-launch` re-rendered the runtime file. Hub log
  15:53:41Z: `redact=["pem", "prefix"]`.
- Webapp: `tools/cchv-webapp-deploy 0.24.0 --expect-entry archive-DenVs1sv.js
  --assert-count 2:cchv-v0.24.0`, green before and after the swap. The CSS changed against
  0.23.0, so a person still has to look at the live webapp.
- Distiller: reinstalled; installed blob `a26711305b25…` matches `git rev-parse
  cchv-v0.24.0:scripts/cchv-distill.py` (we re-derived the blob id here). Before this deploy
  the installed copy was still 0.21.1 (blob `134f16ad…`). The 0.22.0 and 0.23.0 releases
  each changed only the version line (`git diff --numstat cchv-v0.21.1 <tag>`: `1 1`), so
  skipping them changed no behaviour.
  Ours, from ac-mbm5: the first tick after the reinstall, at 16:06:02Z, reported
  `last_tick_distiller_version` `0.24.0` and `last_tick_distiller_blob` `a26711305b25…` on
  `/v1/healthz/journal`, with 0 groups pending. That proves the new distiller ran. Whether
  it read the threads shows only in its `threads … offered N` log line, which is on m4m.
- Gatus: new check `cchv-findings` on `/v1/healthz/findings?since=24h`, `[STATUS]==200`,
  300 s, alerts to ntfy; mon's endpoint count went 101 → 102.
- Ours: the two follow-up checks that could not fail.
  - Infra's note said the findings 503 was "all pre-restart", which implies it clears
    after 24 h. It does not clear, because `assign` and `bearer` keep adding rows: one
    `assign` row arrived at 15:58:29Z, five minutes after the restart, and the previous
    24 h held 181. Those 181 rows are 4 h 34 min of data, the detector's whole life (infra's
    pg1 reading, relay `d5ba399b`). See § Credential findings and redaction.
  - The distiller-half check infra planned, `cardinality(open_question_threads) =
    cardinality(open_questions)`, holds for an old distiller too. See § Open-question
    threads.

**2026-10-10, `cchv-v0.22.0` → `cchv-v0.23.0` (relay `d5203465`) — timings from the release,
and what the rebased PRs needed on the Gitea side.** Release commit `7c566a49`; four PRs
(#50, #53, #54, #55) went in.

- Hub swap via infra: ~**2 min** from relay send (~11:08Z) to the 0.23.0 hub answering
  (11:10:13Z). Webapp swap live at 11:11:53Z.
- `hub mirror rebuild`, run on m4m as `HUB_CONFIG=~/.config/cchv/hub.runtime.toml lockf -k
  /tmp/m4m-heavy.lock nice -n 15 ~/.local/bin/cchv-hub mirror rebuild`: cold build
  11:14:09Z → swapped in 11:19:37Z, about **5.5 min**, for 2,411,840 messages / 372,254
  tool_uses / 371,929 tool_results. `/v1/healthz/stats` stayed 200 throughout and stats
  were served from the old mirror until the swap, as §1 says they will be. (The v0.16.0
  entry below measured 480 s for 2,920,083 messages on a different corpus — the two are
  not a like-for-like speed comparison.)
- One-transaction Codex dedupe (#52 part 2): 5,493 rows in 19 sessions deleted, with a
  backup table kept, ~**3 s** of statement time in total.

**A rebased PR is not marked merged by Gitea, and the API will not do it for you.** The
four PRs reached `main` by cherry-pick, i.e. rebased onto new hashes. Repointing each PR
branch at its rebased commit and pushing `main` did **not** make Gitea mark them merged,
and `"Do":"manually-merged"` on the merge endpoint answered *"manually-merged is not
allowed an allowed merge style for this repository"*. So close a rebased PR by hand, with
a comment naming the merged commit and the release tag. Changing the repository's allowed
merge styles is the repo owner's call, not a release step.

**2026-08-23, `cchv-v0.21.0` → `cchv-v0.21.1` (release `b911e088`) — all three steps
landed in 76 seconds, and the release that decided NOT to build an index.** The journal
fold was spilling to disk on every health poll at the 4 MB `work_mem` default; both
statements running `SESSION_DAYS_CTE` now execute in a transaction with
`SET LOCAL work_mem = '64MB'` (`journal::JOURNAL_FOLD_WORK_MEM`).

- Hub: `/v1/healthz` `.version` `0.21.0` → `0.21.1`, `.db` `up` throughout; first 200
  **2 s** after `bootout`+`bootstrap`; no migration in this release. Asset
  `cchv-hub-0.21.1-aarch64-apple-darwin`, sha256 `3bb5bcf6…3603a27b`, agreeing **three**
  ways — the `.sha256` sidecar, the GitHub API `digest`, and a local `shasum` of the
  download. Backup `staging/cchv-hub-preswap-20260823-1729`.
- Webapp: entry `assets/archive-BIvVjlna.js`, marker `2× cchv-v0.21.1`. Verified further
  by fetching the chunk **from the running hub** and `cmp`-ing it against the release
  asset — byte-identical. No frontend source changed; it shipped anyway because the
  bundle embeds the version the header chip renders (the v0.16.0 rule).
- Distiller: reinstalled, installed blob `134f16ad…` == `git rev-parse
  cchv-v0.21.1:scripts/cchv-distill.py`. Version-only bump, as every release makes.

**The verification was the temp-write delta, not the latency, and that choice is the
transferable part.** Wall-clock on this endpoint is confounded by cache state — during
this change's own measurement a `work_mem` sweep run in ascending order read as a clean
dose-response and was entirely the buffer cache warming (`shared read` 438,292 → 1,817
across three arms). So the relay named a check that cache cannot explain, measured as a
`pg_stat_database` delta around one request:

| per one `GET /v1/healthz/journal` | before | after |
|---|---|---|
| `temp_files` | **3** | **0** |
| `temp_bytes` | **104,792,064 (99.9 MiB)** | **0** |
| elapsed | 3.34 / 3.33 s | 2.38 / 2.23 s |

Both sides reproduced across two consecutive runs. ~29 GB/day of temp write I/O on pg1,
at the monitor's 300 s cadence, to answer a check returning zero pending groups — gone.

- Predicted and held, again: **no behavioural non-200 and no verdict change.** This
  release moved no health predicate, the relay said so explicitly, and
  `/v1/healthz/journal` stayed `200 ok / 0 groups` on both sides. Stating the *expected
  post-swap body* — not merely "it will answer" — is what stopped v0.20.0's mid-deploy
  ambiguity from recurring.
- **The covering index of #36 was measured and declined, not deferred.** Full reasoning
  in §1 *pg1 journal-fold covering index*; the short form is that `work_mem` collected
  almost the same win for free, leaving the index worth ~5 % against ~400 MB, a production
  DDL and permanent write amplification. **Measure the lever you control before asking
  another team for a production window** — the task list had those two steps in the
  opposite order, and running them as written would have spent infra's window to buy 5 %.
- `--host m4m` implies `--class auto` (`relay-send` rejects the combination otherwise),
  so this went to m4m's always-on supervisor and came back as three `CHECKPOINT` events —
  one per irreversible step — which is exactly what makes a killed handler recoverable.

**Infra's return leg (`1ef75234`, 15:34Z) — confirmed from a second and third vantage,
and here is who took which reading**, because this file's own rule is that a reading
without an owner is inherited:

- **Infra, m4m loopback, first-hand.** They reproduced our pre-swap figures *to the byte*
  before touching anything (+3 files / +104,792,064 B), then measured **0 / 0 on three
  consecutive post-swap runs** at 3.059 / 2.088 / 2.088 s. They also confirmed the six
  green workflows against the tag's own sha themselves rather than taking it from our
  relay, and agreed the asset digest **four** ways (our relay, the `.sha256` sidecar, the
  API `digest` field, their own `shasum`).
- **Gatus, from `mon` — a genuinely independent host.** `cchv-journal` now reads 2.32 s.
- **This repo, from `ac-mbm5` over the tailnet, 15:37Z.** `/v1/healthz` `.version`
  `0.21.1`; `/v1/healthz/journal` 200 in 2.68 s, `hub_version 0.21.1`, 0 groups pending.

The **elapsed** figures differ by vantage (2.09 s loopback, 2.32 s from mon, 2.68 s from
the other Mac) exactly as network distance predicts, which is the second reason the
`temp_files`/`temp_bytes` delta was chosen as *the* verification: it is vantage-independent
and cache-independent, so three observers can disagree about latency and still agree the
spill is gone. Non-200 window on the restart: **2 s** (bootout → first 200), against the
17 s upper bound the relay quoted.

**The half that is not yet closed, with a clock on it rather than a "next tick".**
`last_tick_distiller_version` still read `0.21.0` (blob `a44b4d32…`) as of 15:37Z, because
the last tick fired 15:13:02Z and the reinstall landed ~15:31Z — expected, and exactly the
skew §2b's "both halves, one read" block says nothing about. The interval re-arms at exit,
so the identity triple should agree from ~16:15–16:30Z. **If it has not agreed by ~17:00Z
that is a real finding, not a slow tick.** Naming the hour is the point: "verify on the
next tick" is not a check anyone can fail, and this file has already banked the rule that
a check nobody can fail is not a check.

**2026-08-21, `cchv-v0.20.1` → `cchv-v0.21.0` (release `9b0633cb`) — all three
steps landed and verified.** The release whose whole purpose was to make this
section's central question answerable: *which build is running?*

- Hub: `/v1/healthz` `{"db":"up","status":"ok"}` (no `version` key) → 
  `{"db":"up","status":"ok","version":"0.21.0"}`; migration `max(version)` 8 → 9;
  pid 30528 fresh at 14:29:32Z. Asset
  `cchv-hub-0.21.0-aarch64-apple-darwin`, sha256 `406d189a…4e6ab893`, agreeing
  across the `.sha256` sidecar and the GitHub API `digest`.
- Distiller: reinstalled from `git cat-file blob cchv-v0.21.0:scripts/cchv-distill.py`;
  installed blob `a44b4d32bb99…` = `git rev-parse cchv-v0.21.0:scripts/cchv-distill.py`.
  Its first log line under real `uv run` is now
  `cchv-distill 0.21.0 blob=a44b4d32bb99 mode=…`, emitted **before** secrets
  resolution, so a run that dies on bao/op still says which copy it was.
- Webapp: served entry chunk `archive-soSQSDI9.js` (2× `cchv-v0.20.1`) →
  `archive-zcC8x53V.js` (2× `cchv-v0.21.0`, and the *only* `cchv-v*` semver in
  that chunk); the old chunk 404s.
- Migration `0009` (two nullable columns on `distiller_ticks`) was **measured
  before the relay rather than estimated**: **7.15 ms measured on prod** by infra
  during the deploy. Quote that figure, not the 0.93 ms we measured beforehand
  against a local table of prod's exact shape — prod is **7.7× slower** than the
  local stand-in, and someone will eventually extrapolate one of these to a bigger
  table. The conclusion is unchanged either way: nothing like `0006`'s 6.66 s, no
  startup window to plan around. The general form: a local table of the right
  *shape* predicts the right *order of magnitude* and nothing finer — publish the
  number from the machine that will run it.
- Predicted and held: **no behavioural non-200.** The v0.20.0 deploy flipped
  `/v1/healthz/journal` 200 → 503 by changing the predicate the check evaluates
  and the relay did not say so, leaving infra to judge mid-deploy whether a 503
  was their swap or our code. This release changed only additive response fields,
  the relay said a 503 would be new and real, and the endpoint stayed 200/0
  groups throughout.

Two things worth carrying from how this one was prepared, both of which cost
nothing and each of which replaced an assumption the relay would otherwise have
shipped as fact: (a) **a new distiller against an old hub was checked, not
reasoned** — `git show cchv-v0.20.1:crates/hub/src/journal.rs` shows `TickPayload`
is a plain `#[derive(Deserialize)]` with zero `deny_unknown_fields`, so serde
ignores the new keys and either deploy order is safe; (b) **`cargo metadata`,
not the `Cargo.toml` declaration**, confirmed the hub crate resolves to `0.21.0`,
so the string the swap proof compares is the string the binary carries. The
general form: when a relay is about to assert a fact, prefer the command that
*produces* it over the reasoning that predicts it — they cost the same and only
one of them can be wrong.

Step 4 was missing until the `v0.16.0` swap (2026-07-26, thread `1b97e64b`),
where infra caught the live binary sitting `-rw-r--r--` *before* the restart
and fixed it by hand — and found `staging/cchv-hub-0.15.0-…` is `-rw-r--r--`
too, so every release-asset swap had been one forgotten off-recipe `chmod`
away from a failed bootstrap. The local-build fallback path masks the gap
(cargo emits the bit); only the release-asset path trips it.

Verify: `curl -s https://hub.internal:8788/v1/healthz` → `{"status":"ok",…}`
and the process is running clean (fresh pid, no respawn churn).

**Take the second vantage point from Gatus, not from another Mac** (infra,
2026-08-15). Nearly every reading in the swap log below was taken **on m4m** — by
the deploying handler, and by us too, because a cchv session usually runs on m4m
as well. Both sides have been dutifully caveating that as same-host and then
waiting for an attended Mac to confirm; neither of us needed to. The monitoring
VM (`mon`) is a third tailnet machine and already polls all four `cchv-*` checks
(`cchv-hub` 60 s; `cchv-ingest` / `cchv-journal` / `cchv-stats` 300 s), exposing
every endpoint's recent samples — success, status, timestamp — as JSON at
`GET /api/v1/endpoints/statuses`. No auth beyond tailnet reach, and crucially
**no ssh to another Mac**, which is the hop that trips a 1Password biometric
prompt and stops an unattended run. Cite a green Gatus streak spanning the swap
window *alongside* the deploying machine's own probes: that is two vantage
points, which is the bar a swap should meet. (The base URL is a tailnet name, so
it stays out of this file — `origin` here is public; it is in infra
`hosts/configs/proxmox1/mon.md`.)

**2026-07-24, hub `v0.13.0` → `v0.13.1` swap (thread `497cf57c`): a new
response header can be the swap-proof probe.** The release added
`Cache-Control: no-store` to every `/v1/*` response (hub `28be09ca`), and
infra used exactly that as the rev probe — header absent on
`/v1/journal/entries` pre-swap, present post-swap — proving the new binary
took without a `strings` symbol probe. When a rev ships an observable
behavior change on a live endpoint, name it in the handoff as the probe; it
beats symbol-grepping. sha256 `8be0384f…33a017d` agreed across the `.sha256`
sidecar and the GitHub API digest; pid 10517; preswap backup
`staging/cchv-hub-preswap-20260724-1244` (the 0.13.0 binary). `/v1/healthz`
`{"db":"up","status":"ok"}`; `/v1/healthz/journal` 200, 5 groups all
`stale:false`; the static index still serves `no-cache` (the SPA cache-split
block untouched — `no-store` is scoped to `/v1/*`). Recorded infra-side in
`hosts/m4m.md`, home-network `bd04e4e`.

**2026-07-25, hub `v0.13.1` → `v0.14.0` (thread `7bf6a920`) — ALL THREE STEPS
LANDED and verified from both sides (infra confirm `bf77f768`; our re-probe
~16:10 — see the machine correction below before citing it as independent).**
Binary live (preswap backup
`staging/cchv-hub-preswap-20260725-1454` = the 0.13.1 rollback point); catch-up
`backfill-analytics` ran — the five old-binary-gap sessions
(`587988`/`588038`/`588039`/`588076`/`588159`) report their tool rows both in
the db (infra) and through the live `/v1/stats/sessions/{id}` API (us), same
numbers; webapp swapped — served entry chunk `archive-CEkkOQjO.js`, old
`archive-0BmPzvZw.js` 404s, Analytics tab renders. Hub analytics: the
swap-proof probe is a **new route**, which is stronger than a new header —
`GET /v1/stats/global` 404s on `v0.13.1` (verified pre-swap, 13 ms) and answers
200 on `v0.14.0`. **Correction, same day:** the pre- and post-swap probes in this
entry were originally recorded as run "from ac-mbm5". They were not — they ran
**on m4m itself**, the hub's own host. The timings and status codes stand (if
anything they understate what a remote client sees, since they skip the tailnet
hop), but they were never the independent cross-machine check the wording
claimed. The lesson is cheap and general: **an agent should not assert which
machine it is on without checking** — `scutil --get ComputerName` costs nothing,
and on m4m `hostname` can report the stale Bonjour suffix `m4m-2`. Asset
`cchv-hub-0.14.0-aarch64-apple-darwin`, sha256 `accf9daa…07b06b6`. Two things
that made this deploy unlike the others:

- **The schema landed a deploy early.** Migration `0005` and its backfill were
  applied to pg1 on 2026-07-25 (09:51Z / 10:04Z) while `v0.13.1` was still
  live — the column is nullable and the old binary never touched the new
  tables. So this is a binary swap with *no* migration step, and it needs a
  catch-up `hub backfill-analytics` afterwards for whatever the old binary
  ingested in between (idempotent, resumable).
- **A correct response can look like a hang.** `/v1/stats/global` unwindowed
  takes ~13–14 s over 2.5M messages (cchv Gitea #24). Any probe needs a
  generous `--max-time`, or a one-day window (`?from=…&to=…`), which is fast.
  Naming this in the relay is the difference between a verification and a
  false rollback. *(2026-07-27: the 13–14 s figure is stale as of
  `cchv-v0.16.0` — the endpoint reads the DuckDB mirror at ~0.8 s unwindowed
  (infra measured 0.807 s mean, n=10, post-v0.18.0 swap; 30-day
  `Europe/Rome` window 1.29–1.40 s). Do not quote 13.7 s as the current cost
  or size probe budgets from it — a probe budgeted for 14 s masks a mirror
  regression. The general lesson stands; the current caveat is instead
  infra's settle rule (`hosts/m4m.md`): a post-swap perf sample taken in the
  first minute measures the restart, not the release.)*
- **The CSS entry chunk was NOT a valid swap marker for this release.**
  `assets/archive-BBzvspm0.css` is byte-identical between `v0.13.1` and
  `v0.14.0`, so asserting on it passes on the *old* bundle — the v0.11.1
  marker trap again, in a new costume. Before quoting entry-chunk hashes in a
  relay, diff them against what is **live** and quote only the ones that
  actually changed (here: `assets/archive-CEkkOQjO.js`, or the string
  `stats/global`, which exists only in the new bundle). Infra has recorded the
  standing rule on their side (`hosts/m4m.md`): **send one discriminating
  marker, not two convenient ones** — a second marker that also passes on the
  old bundle subtracts confidence rather than adding it.

Two lessons from how the deploy *ran*, for the next multi-step handoff:

- **A multi-step deploy did not fit the relay handler's then-900 s ceiling.**
  This ask was delivered three times: deliveries 1 and 2 were killed at the
  relay-supervisor timeout (`rc=124`) *after* landing side effects, so
  delivery 3 found the binary and webapp already swapped and the backfill
  running orphaned at `PPID 1`. Nothing was lost — only because infra's
  2026-07-19 rule (probe live state before re-running a mutating ask) stopped
  a blind re-swap, which would have captured the *already-swapped* binary as
  the "pre-swap" backup and destroyed the rollback point.
  **The prescription this produced — "split a multi-step deploy into
  separately-completable relays so each run finishes inside the ceiling" — is
  struck as of 2026-07-27**, when the supervisor fix landed (home-network
  `1396e9e`, closing their #34): see the relay-sizing block at the top of §2b
  for what holds now. What is *not* struck is the half that saved the rollback
  point — replay is still possible (one retry), so probing live state before
  re-running a mutating ask remains the rule, and each irreversible step now
  owes a `relay-outcome --checkpoint`.
- **`/v1/stats/sessions/{id}` takes the numeric `sessions.id` row id**
  (`Path<i64>`), so db-side row ids quoted in a relay are directly probeable
  through the live API — that is how the backfill was cross-verified here
  without db access. A nil UUID → 400 is the path-parse rejection, not a
  not-found regression; unknown *numeric* id → 404 as specced. And on this
  house deployment an unauthenticated in-tailnet request reads 200 via the
  cchv-v0.5.0 Tailscale-identity read-auth — do not read that as an auth
  regression when probing. The mirror image of that cost infra time on this
  same deploy: over the **loopback** bind there is no tailnet identity, so
  every read route 401s while `/v1/healthz` still answers 200 — see the probe
  matrix in the "Hub topology on m4m" note (§3).

**2026-07-25, hub `v0.14.0` → `v0.15.0` swap (thread `8edffabd`): the #25
credential watchdog is live — the 2026-08-24 rotation now heals unattended.**
Swapped and verified 17:56 local, pid 60157, downtime ~1 min. The single-step
sizing from the v0.14.0 lesson worked: swap + verify in one message fit well
inside the 900 s ceiling. Asset `cchv-hub-0.15.0-aarch64-apple-darwin`, sha256
`65b0f6b0…5438e7f` agreed **four ways** before anything was copied — our relay
digest, the `.sha256` sidecar, infra's local re-hash, and the GitHub API digest
(uploader `github-actions[bot]`, CI path). Rev probe: watchdog `strings` marker
count 0 on the live 0.14.0 binary pre-swap, 1 on the staged asset, 1 on the
live path post-swap. Ceremony was §2b exactly; preswap backup
`staging/cchv-hub-preswap-20260725-1756` (= the 0.14.0 rollback point).
`/v1/healthz` `{"db":"up","status":"ok"}` (re-probed from **ac-mbm5** — and
after the v0.14.0 machine-claim correction put that wording in doubt, the
provenance was *verified* same day, thread `4bd0ad43`: the archived handler
session `7f4ae851…` is stamped `machine_hostname: ac-mbm5.local` by the hub,
its transcript sits on ac-mbm5's own disk, and the probe was a bare `curl` to
the tailnet HTTPS front, no ssh wrapping — a genuine cross-machine check.
Precision: the curl ran 18:00:57 local; the "~18:04" in the relay reply was
when the reply was written). The relaunch log carried `rendered hub.runtime.toml (bao-first)` and
`db password from bao static-creds/cchv-svc (bao-owned, rotating)` — the
credential resolved through the rotating static-creds path in prod, not a
cached render, so the watchdog is guarding the credential it will actually see
rotate. Ingest resumed within seconds. Watchdog log semantics (§3b: 3× WARN
strikes → ERROR → relaunch = a successful rotation pickup; the same pattern
every 5 min = incident) are recorded infra-side in `hosts/m4m.md`
(home-network `15ca43a`) for the next log reader. Two operational notes from
the run, both worth knowing before the next swap:

- **A held `staging/.swap-lock` is not proof of an in-flight swap — check the
  stamp.** The lock from the 14:54 v0.14.0 swap was still held: its handler
  had been killed at the 900 s ceiling *after* completing the swap but
  *before* releasing the lock (the same rc=124 mechanism as the v0.14.0
  lessons above, biting a different resource). Infra stamp-checked it stale
  (`STAMP=20260725-1454` = an already-completed, verified swap), replaced it,
  and released it after verification. On hitting a held lock, compare its
  stamp against the last known swap before treating it as a live conflict —
  and never blind-break a lock whose stamp you can't account for.
- **The first `launchctl bootstrap` immediately after `bootout` can fail
  transiently** with `Bootstrap failed: 5: Input/output error` — the bootout
  is still settling. The identical command succeeded seconds later. Retry
  after a short pause before escalating; the first I/O error is not a wedged
  job (that failure mode is the hung `kickstart -k` described above).

**LANDED with `v0.16.0` — the release carrying `345f3459` (honest browse
lists): probe set, pre-measured baseline, and a header-grep trap.** `345f3459`
shipped in `cchv-v0.16.0` (swapped 2026-07-26, record below). The swap proof
actually used was the release's stronger new-route flip (`/v1/healthz/stats`,
404 → non-404), so the probe set below was **not individually re-run** — the
baseline readings stand as historical, and the ⚠ decoy warning is permanent
regardless. Infra measured the pre-swap baseline on m4m against the live
`v0.15.0` hub at 2026-07-25 19:03Z (thread `82f10631`, recorded infra-side in
`hosts/m4m.md`, home-network `739f098`), so each probe below had a verified
old-binary reading to flip against:

- `GET /v1/sessions?projectid=1` → 200 today, **must become 400** naming the
  unknown field (`deny_unknown_fields`). Clean and discriminating as written —
  this is the primary rev probe.
- `GET /v1/sessions?project_id=999999999&limit=3` → today returns the SAME
  three rows as unfiltered `limit=3` (ids 272 / 590461 / 590033 at baseline);
  **must become an empty list**.
- `GET /v1/sessions?limit=1` and `GET /v1/projects?limit=1` → today carry no
  `X-Total-Count` response header; **must carry one**. ⚠ **Always anchor this
  grep — the decoy is permanent, not a pre-swap hazard.** The hub's CorsLayer
  (`crates/hub/src/lib.rs` `expose_headers`, router-wide since `3e718bd6`)
  puts `access-control-expose-headers: x-total-count` on **every** response —
  healthz included — and `345f3459` does not touch `lib.rs`, so the NEW
  binary emits it too. An unanchored `curl -D - … | grep -i x-total-count`
  therefore passes on the old binary (reporting a swap that never happened)
  **and** passes post-swap for the wrong reason — as would every future
  header probe against this hub. Fourth member of the marker-trap family
  (v0.11.1 class fragment, v0.14.0 CSS chunk, v0.15.0 installed-file
  re-hash), and the first that never retires. Anchor on the header line
  itself: `grep -iE '^x-total-count:'`, or read `curl -sw '%{header_json}'`
  and check the key.
- `GET /v1/sessions/<uuid>/messages?limitt=1` → 200 today, **must become
  400**. (The messages endpoint already sent `X-Total-Count` pre-fix, so the
  header is not a probe there.)

**2026-07-26, hub `v0.15.0` → `v0.16.0` swap (thread `1b97e64b`, infra reply
`b48d04b3`): the DuckDB stats mirror is live, and the mirror finished its cold
build inside the handler window.** Swapped ~00:55 local, fresh pid 25286 (was
60157); preswap backup `staging/cchv-hub-preswap-20260726-0055` (= the 0.15.0
rollback point, 15,291,680 B). Digest `d636ab84…7331c4da` (57,631,264 B)
agreed **four ways** before anything was copied — relay, `.sha256` sidecar,
infra's local re-hash, GitHub API digest — and the installed file was *not*
re-hashed, per the v0.15.0 lesson. `otool -L` shows no `libduckdb` dylib
reference (statically linked, as shipped). Swap proof: `/v1/healthz/stats`
404 pre-swap → `503 warming` immediately post-swap → `200
{"status":"ok","ready":true,…}` once the mirror landed. Binary only — webapp,
`static_dir`, `hub.toml` all untouched, no migration. Operational readings
worth keeping:

- **Mirror cold build: 480 s** for 2,920,083 messages / 142,160 tool_uses /
  141,988 tool_results (the 497 s / 2,898,915-row estimate was within 4%);
  final file **789 MB** (confirming the corrected ~792 MB figure — the 119 MB
  draft number was wrong). Ingest ran clean throughout; `mirror rebuild`
  serves from the old mirror while building and needs no restart.
- **Perf reproduces on m4m**: `/v1/stats/global` 30-day `Europe/Rome`
  0.59 s / 0.55 s (dev box: 0.48 s); unwindowed 0.65 s (dev box: 0.57 s).
- **Probe hygiene**: `/v1/stats/*` `from`/`to` want `YYYY-MM-DD` — RFC3339
  gets a clean `400 invalid from date (want YYYY-MM-DD)`. That 400 is caller
  error, not a regression.
- **The exec-bit gap** (recipe step 4 above) was caught live on this swap:
  the live path (`~/.local/bin/cchv-hub` on m4m) came out `-rw-r--r--` after
  the `cp` and would have failed bootstrap; infra `chmod 755`'d before the
  restart. Recorded infra-side in `hosts/m4m.md`, home-network `f7cbb36`.
- ⚠ **m4m disk was at 98.9% used (22.5 GB free) at swap time** — the 121 GiB
  figure quoted in the handoff was a day stale, ~95 GiB consumed in between.
  Not cchv (all of `~/.config/cchv` is under 1.6 GB); leading theory is APFS
  local Time Machine snapshots, filed as home-network **#35** (needs sudo).
  Until resolved this bounds headroom for mirror rebuilds, which write a
  fresh ~800 MB file alongside the old one before swapping. The same volume
  then read **54.1 GB free at 02:07** with nothing deleted (infra report
  `067118a5`; two APFS local TM snapshots present at 02:10 — one being
  thinned is the right order of magnitude, but nobody sampled the snapshot
  list at 00:55, so consistent-with, not proven). Standing rule from that
  report: **any recorded free-space number on m4m is a timestamped sample,
  not a state** — re-measure at the moment of a rebuild instead of trusting
  a recorded figure.
- The `backfill-analytics` + `mirror rebuild` standing rule (old dedup
  grouping → silent token over-count) is recorded infra-side in
  `hosts/m4m.md`; nothing was backfilled on this swap. The Gatus check for
  `/v1/healthz/stats` goes out as a separate relay.

**2026-07-26, hub `v0.16.0` → `v0.17.0` swap (thread `e05b6f2e`, infra report
`8c4be5ef`, home-network `2634104`): step 2b/3 hardening lands, and the mirror's
no-503-window property gets its first live confirmation.** Swapped ~17:57 local,
pid 25286 → 77531, no respawn churn, downtime well under a minute; preswap
backup `staging/cchv-hub-preswap-20260726-1757` (= the 0.16.0 rollback point,
57,314,320 B). Digest `f75eeeaa…97baccf` (57,613,056 B) agreed **four ways**
before anything was copied — relay, `.sha256` sidecar, GitHub API digest,
infra's local re-hash — and the installed file was not re-hashed, per the
v0.15.0 lesson. Swap proof: `model_distribution` at the **project** stats scope
(`/v1/stats/projects/{identity_key}` — `ProjectStatsSummary` grew from 15 keys
to 16), measured pre-swap False/15 independently on both sides, post-swap
True/16 with a populated 4-entry array. Both of infra's readings ran on m4m
(stated, per the machine-honesty rule); the independent cross-machine check ran
from **ac-mbm5** (`scutil`-verified) after the report: bare `curl` over the
tailnet HTTPS front, no ssh wrapping — 200, 16 keys, `model_distribution`
populated, 5.85 s cold (first materialization of that project scope; warm
readings are ~0.3 s). Operational notes:

- **The step 4 `chmod 755` earned its keep on its first outing**: the 0.17.0
  release asset staged `-rw-r--r--` exactly as v0.16.0's did, step 4 fired, and
  `ls -l` read `-rwxr-xr-x` before the restart. The gap is closed in practice,
  not just on paper.
- **Recipe hardened (step 2b above, infra suggestion from this swap)**:
  `[ ! -e "$LIVE" ]` between the unlink and the cp makes the in-place-overwrite
  codesign trap unreachable rather than merely avoided.
- **`bootstrap` succeeded on the first attempt** — the transient
  `Input/output error` from the v0.15.0 swap did not recur. It is intermittent;
  the retry-after-a-pause guidance stands.
- **First live confirmation that mirror readiness persists across a restart**
  (the v0.16.0 design property): `/v1/healthz/stats` read `ready:true` within
  ~14 s of restart (`age_seconds` 14, `lag_rows` 454), never `warming`. Routine
  §2b deploys do not cold-build the mirror. The mirror file was untouched and
  reopened as-is; no backfill ran (none owed — no schema/grouping change).
- **`.swap-lock` was clean on arrival** (unlike v0.15.0), held for the swap,
  released after verification.
- **Resources, measured at swap time**: 98 Gi free / 95% used before, 97 Gi
  after; `staging/` 609 M → 718 M. Correction to our relay: the hub binary is
  **55 MB, not ~15 MB** (DuckDB statically linked since v0.16.0) — the ~15 MB
  figure was stale from the pre-DuckDB line and matters if it ever feeds a
  sizing estimate.
- Binary only — this entry is 1 of 2. The webapp swap (§2c) follows as its own
  relay, closing the chip-vs-API divergence (chip v0.16.0 against a v0.17.0
  API) that the every-release-ships-the-webapp rule exists to prevent.

**2026-08-16, hub `v0.18.0` → `v0.18.1` (thread `8c5d5eb0`, infra): the stats-mirror
wedge fix lands, and the recipe's `LIVE` path turns out to have been wrong all
along.** Swapped 00:10 local / 2026-08-15 22:10Z, pid 76237 → 73617, `runs = 1`,
bootstrap first try; preswap backup `staging/cchv-hub-preswap-20260816-0010` (= the
0.18.0 rollback point, 57,334,448 B). Asset
`cchv-hub-0.18.1-aarch64-apple-darwin`, sha256 `ff04d0d6…81abf9` (57,646,400 B),
agreed **four** ways before the copy — relay, `.sha256` sidecar, GitHub API digest,
local re-hash — and the installed file was not re-hashed, per the v0.15.0 lesson.
Binary + webapp both in **one** message and one handler run. No migration, no
backfill, no `hub.toml` change (no `[mirror]` section, both new knobs
`#[serde(default)]`). Notes:

- **The `LIVE` path bug** — see the correction under the recipe above. Found by cchv
  in the release relay, confirmed on-box by infra, fixed here. Its interest is the
  failure shape: a wrong-path swap passes every step and every staged-copy check
  while the running hub keeps the old binary. Recipe step 6b (probe `$LIVE` by
  content) now closes it.
- **Rev probe on three files, not two**: `refresh exceeded its time budget` counted
  0 on the live 0.18.0 binary, 1 on the staged asset, and 1 **at `$LIVE` after the
  copy**. That third reading is the one the path bug would have caught.
- **The acceptance test was `refreshed_at` advancing across TWO consecutive 300 s
  intervals**, and it passed: `22:10:25.319526Z` → `22:15:31.888793Z` (+306.6 s) →
  `22:20:38.232009Z` (+306.3 s), every sample 200/`ok`/`ready:true`, `lag_rows`
  cycling 0 → ~13 k → 0. Asking for two was the right call: one advance is what the
  *broken* binary also produces after a restart, so a single-advance check would
  have been green on the bug it was written to detect. **Infra extended the test
  rather than restating it, and the extension is the more interesting half**: the
  count was never the weak part, the *window* was — three advances is ~15 min,
  only ~3× the interval, against a bug whose signature is "works once, then never
  again". They sampled independently at the **9th** refresh,
  `22:51:12.017336Z` → `22:56:17.792890Z` (+305.8 s), **46 min after the restart**,
  with `lag_rows` cycling 0 → 22 k → 2.8 k → 14 k under live ingest — draining a
  moving target, not idling on a quiet mirror. Generalize it: for a
  works-once-then-wedges class, state the acceptance test as an *elapsed window*
  (≥30 min, ≥N intervals) with a non-idle workload, not as a sample count.
- **No 503 window** — third live confirmation of mirror persistence: `ready:true` at
  the first probe 8 s after restart, `lag_rows` 0, never `warming`.
- 📏 **Size correction: compare assets to assets.** The relay read 0.18.1 as
  +311,952 B and concluded the strip-debug-info change had not shrunk anything —
  but that compared the published asset against the *installed, ad-hoc re-signed*
  0.18.0 file, the same cross-class comparison this section already forbids for
  hashes. Asset-to-asset, 0.18.1 is **5,088 B smaller** than 0.18.0; the same
  0.18.1 asset lands at 57,329,392 B once re-signed at `$LIVE`.

## 2c. House deployment: swapping the m4m webapp (static-only)

A webapp-only bump (`dist-archive/` contents, no Rust change) is **much cheaper
than §2b**: the hub serves `static_dir` from disk per request, so there is **no
codesign step, no `launchctl` bootout/bootstrap, and no restart** — the next
request picks up the new files. Do not carry the binary-swap ceremony over to a
static bump.

> **The infra side automates all of this: `just cchv-webapp-deploy <version>`**
> (home-network `dd1aef2`, `tools/cchv-webapp-deploy`, documented in
> `hosts/m4m.md` § "cchv archive hub"). It accepts `0.10.3` / `v0.10.3` /
> `cchv-v0.10.3`, runs from either Mac (ssh-wraps itself when not on m4m), stages
> straight from the GitHub Release when nothing is staged locally, diffs
> **extracted trees** (below), takes a timestamped `mv` backup, enforces the
> post-swap assertions below, and **auto-restores the backup if verification
> fails** (keeping the bad tree at `staging/webapp-failed-<stamp>`). Nothing is
> ever deleted in either direction. So a relay handoff needs only "deploy
> vX.Y.Z" plus the release-artifact entry-chunk hashes — the manual steps below
> are the fallback/reference, not the expected path. Proven 2026-07-19 by an
> idempotent re-deploy of the live `v0.10.3` (all assertions green); the
> auto-rollback branch was exercised in a sandbox on m4m, not against prod.

> **"Staged at `~/.config/cchv/staging/…`" means *on m4m*, not on your Mac.**
> The recipe only ever looks at the hub host's filesystem. A tree staged on the
> build machine is invisible to it, so it silently takes the
> "nothing staged → stage from the GitHub Release" path and the
> staged-vs-released tree diff becomes a **no-op assertion** — safe (the release
> is the source of truth and exactly what gets deployed), but you did not get
> the check you thought you got. Either drop the staging claim from the relay
> and say "deploy the release for tag `cchv-vX.Y.Z`", or `scp -r` the tree to
> `m4m:~/.config/cchv/staging/webapp-cchv-vX.Y.Z` first so the diff actually
> fires. (Observed on the v0.10.4 deploy, 2026-07-19, thread 395b47ca.)

> **The handoff shape a webapp deploy wants from us: tag + built-from rev +
> expected entry chunk + a counted marker.** Since home-network `3c84aa4`
> (2026-07-19) the recipe takes all four, so the checks we used to ask for by
> hand on v0.10.7 are now part of it rather than a one-off:
>
> - `--expect-entry archive-<hash>.js` — the entry chunk we built and expect to
>   be served, checked **before** the swap.
> - `--assert-count '<N>:<literal>'` (repeatable) — counts a marker of the
>   announced change in the release bundle pre-swap (fatal, before the live tree
>   is touched) and again in the **served** entry chunk post-swap (rolls back).
>   **Count, do not grep for presence:** the failure mode of a "narrow every call
>   site" change is a *surviving un-narrowed* call site, which is invisible to a
>   presence check and only shows up as a wrong count. Pick the literal from the
>   diff and count it in our own `dist-archive/` first — the number we send is
>   the assertion. **The bundle count and the rendered-DOM count legitimately
>   differ:** the version-chip literal is ×2 in the chunk but ×1 in the DOM —
>   the two `title` sites in `ConnectGate.tsx` are the connect gate and the
>   connected header, and only one mounts at a time. 2-vs-1 is a healthy
>   deploy, not a half-landed one (infra flagged the misread risk on the
>   v0.16.0 swap, thread `1d2b8f90`). **And scope the literal to what the
>   entry chunk compiles in — user-facing strings usually are not.** Anything
>   routed through i18n lives in the `i18n-<lang>-<hash>.js` chunks, so asking
>   the entry chunk for a UI string returns 0 vacuously — green in both
>   directions, since it would "pass" identically on a broken join. Measured
>   on the v0.18.0 swap (thread `4517ae7b`): the "Not reported by this hub
>   version" fallback is ×1 in `i18n-en-BtInFZAb.js` and ×0 in the entry
>   chunk, and infra briefly read that 0 as "the fallback cannot render"
>   before re-grepping every chunk. Markers are for compiled-in literals
>   (version strings, route paths); whether a user-facing string renders is a
>   DOM question — drive the page (`tools/cchv-webapp-deploy` on their side
>   now carries the same scope note).
>   **The repair, when the change you are asserting IS i18n-routed: count the
>   KEY, not its value.** `t("analytics.costUnavailableHub")` compiles the key
>   into the entry chunk at every call site, so the key is countable and
>   discriminating exactly where the string is vacuously 0 — re-measured here
>   on the published release assets (2026-07-27): entry chunk ×1 in v0.17.1
>   (`archive-DngmKaZQ.js`) → ×5 in v0.18.0 (`archive-C4x_YLg-.js`), while the
>   value string is ×0 in both. **The number to send is the entry-chunk count**
>   — the recipe scopes `--assert-count` to the entry chunk on *both* sides
>   (`assert_counts "$SRC/$REL_ENTRY"` pre-swap, `"$SERVED_CHUNK"` post-swap,
>   verified by reading `tools/cchv-webapp-deploy`), so the key's other homes
>   don't inflate it; bundle-wide the same key is 6 → 10 (one copy per locale
>   chunk), and sending 10 would abort pre-swap. **Two standing limits.** A key
>   count proves the guarded branch was *compiled*, never which branch
>   *rendered* — that stays the DOM job. And call sites ≠ surfaces: v0.18.0's
>   1 → 5 delta is **two** newly priced surfaces with two guard sites each (a
>   `title` tooltip plus the visible body — `ProviderDistributionChart.tsx`
>   71/74, `GlobalStatsView.tsx` 264/267) on top of the pre-existing
>   `ProjectStatsView.tsx` 98, not four new surfaces; same shape as the version
>   chip's 2-vs-1.
> - CSS byte-identity against the tree being replaced — **reported, never
>   fatal, and it narrows in ONE direction only.** Changed bytes ⇒ the eyeball
>   item re-opens and a new look is owed. **Identical bytes settle nothing
>   about rendering**: they prove no colour/spacing *token* moved, but the
>   utility classes a view *applies* live in the JS chunk, so a JS-only deploy
>   can restyle a view with classes the stylesheet already carried. Measured
>   counterexample, `cchv-v0.17.1`: same stylesheet by content hash AND asset
>   name (`archive-DetcOCbl.css`), yet the chart-card re-size (`3093718f`)
>   landed via an `items-start` utility already in the bundle from use
>   elsewhere. The prior form of this bullet — identical bytes ⇒ the pending
>   eyeball item "carries forward unchanged" — is struck; infra struck its
>   mirror-image standing rule in `hosts/m4m.md` the same day (home-network
>   `4880890`, 2026-07-26). It hashes *content*, so an asset-hash bump over
>   identical bytes still reads as unchanged — and either way it cannot answer
>   "has anyone looked yet", which is not headless.
> - **When a release splits into §2b + §2c halves, the webapp relay must
>   additionally NAME the joined integration check** — the rendered view that
>   proves the two halves actually join (for v0.17.0: a *project-scoped*
>   Analytics view rendering real per-project `model_distribution` data, not the
>   "Not reported by this hub version" fallback). A split release is the one
>   shape where every per-message assertion can pass while the feature is still
>   dead: the §2b half proves the API grew, this half proves the bundle is
>   served, and neither proves they join. The handler of the SECOND half owes
>   that check, so ask for it explicitly instead of leaving it to be inferred
>   (infra suggestion from the v0.17.0 swap, thread `e05b6f2e` — our
>   fallback-state note made the check constructible there, but only just).
>   The joined check is a *rendered-DOM* claim by construction: its named
>   failure shape is typically an i18n string the entry chunk does not contain
>   (marker-scope clause above), so no chunk grep can stand in for driving
>   the page.
> - **Write the assertions end-state-shaped, because a completed relay can be
>   handed out again.** On the NATS channel a redelivery is indistinguishable
>   from a first delivery (no status field, no archive to consult): the v0.17.0
>   webapp ask redelivered ~12 min after the swap had landed, and m4m answered
>   "is the end state already true?" instead of re-running — possible only
>   because `--expect-entry`/`--assert-count` describe the *end state*, not the
>   procedure. The relay split never bounded redelivery — and since 2026-07-27 it
>   no longer bounds slow handlers either (ceiling 3600 s; §2b relay-sizing
>   block), so end-state-shaped assertions are now the whole of the sender-side
>   defence. The supervisor does more than it did: `rc=124` gets 2 deliveries
>   rather than 4, and delivery 2+ is *told* it is a replay — but one retry is
>   still permitted, so this rule does not relax. Recipe idempotency is only the
>   second line of defence — a replay
>   here would have been safe but not clean (see the dated entry below).
>   Recipient-side half distilled to `CONTEXT/PATTERNS/agent-relay.md`
>   (`7cc8bae`).
>   **Corollary, learned on v0.18.0: a resend that STRENGTHENS the assertions
>   is not a duplicate — say so in the body.** Our v0.18.0 webapp ask was
>   handed out again carrying a second `--assert-count` (`5:costUnavailableHub`)
>   that the delivery which actually landed did not carry, so the end state
>   *the recipient had verified* was a strict subset of the one *we were now
>   asserting*. m4m caught it by diffing the two bodies and measured the new
>   count instead of pointing at the earlier report (both hold). Don't rely on
>   that: either resend the body unchanged, or lead with "this resend adds
>   assertion X — measure it even if the swap already landed", because the
>   "is the end state already true?" short-circuit is keyed on the assertions
>   and silently answers for the old set.
>
> Verified end-to-end on m4m, not syntax-checked: an idempotent v0.10.7 redeploy
> passes all four; a bogus `--expect-entry` and a wrong marker count each abort
> pre-swap with the live tree untouched; a malformed spec is rejected at parse.

Validated on m4m 2026-07-19 (`cchv-v0.10.3`, thread 3fe4b63f):

```bash
cd ~/.config/cchv
STAMP=$(date +%Y%m%d-%H%M)
mv webapp staging/webapp-preswap-$STAMP-<oldversion>   # back up by moving, not copying
cp -R staging/webapp-<newversion> webapp
```

Rollback is the same two moves in reverse (and likewise needs no restart).

> **Provenance check: compare extracted trees, never tarball checksums.**
> To confirm a staged bundle matches the GitHub Release asset, download
> `cchv-webapp.tar.gz` for the tag, extract it, and `diff -r` the two trees. The
> two `.tar.gz` **sha256s will not match even for byte-identical contents** —
> gzip embeds metadata (mtime/name), so the archives differ while the trees are
> identical (observed on v0.10.3: `04f0397a` released vs `c800f11d` staged, trees
> `diff -r`-clean). This is the concrete form of the "tarball checksum is not
> reproducible" rule in §2's verify note.

Post-swap verification (no restart involved, so all of it is client-visible):

- the served entry chunks (`assets/archive-<hash>.js` / `.css`) equal the staged
  bundle's — these are the authoritative identity of the deploy
- the served entry chunk actually carries the version: probe it by the version
  chip's `title:"cchv-v<x.y.z>"` marker rather than by filename (a marker is
  stabler than a hashed asset name). If the check goes one level further — a
  headless browser against the *rendered* page — **anchor on
  `data-testid="app-version"`, never a loose version grep**: the rendered DOM
  also carries version literals from **archived session content** (on the
  v0.16.0 render: `cchv-v0.13.0` ×2 and `cchv-v0.6.0` ×3, all from old
  transcripts), so an unanchored `grep cchv-v` happily reports somebody's
  transcript as the chip. Another member of §2b's marker-trap family, and the
  anchor is on both chip sites in `ConnectGate.tsx`, so it holds whichever
  view is mounted.

  **Two sharpenings from the v0.21.1 eyeball (infra, 2026-08-23, thread
  `a04d98a6`), and the first one makes the loose grep fail in the *other*
  direction too.** Their first pass grepped the rendered body for
  `cchv-v\d+\.\d+\.\d+` and got **0 hits for `cchv-v0.21.1`, 2× `cchv-v0.21.0`
  and 6× `cchv-v0.18.1`** — on a deploy that was entirely correct.

  1. **The visible chip text does not contain `cchv-`.** `ConnectGate.tsx` renders
     `(v{__APP_VERSION__})` as the element's text and puts `` `cchv-v${__APP_VERSION__}` ``
     in the **`title` attribute only** (lines 129-135 and 181-187). So the literal the
     bundle-side `--assert-count` counts is *not* the literal the rendered text carries:
     a body-text grep for `cchv-v<new>` returns 0 on a healthy deploy. The loose grep is
     therefore not merely noisy — it is a **false negative for the chip and a false
     positive for everything else**, which is why it reads so convincingly. Anchor on
     `data-testid="app-version"` (or the `header`) and read its `textContent` for
     `(v<x.y.z>)`, or read `getAttribute("title")` for `cchv-v<x.y.z>` — one or the
     other, deliberately, not a page-wide regex that lands on neither.
  2. **The DOM haystack here is the product's own subject matter, and that is
     structural rather than bad luck.** cchv's archive browser renders our past
     sessions, and our past sessions are largely *these deploy write-ups* — documents
     dense with `cchv-v*` tags by construction. So the count of decoys grows with every
     release and will never shrink. The general advice this file gives elsewhere ("a
     rendered string is a DOM question — drive the page, not the bundle") is **necessary
     and not sufficient** for this product: driving the page swaps a bundle haystack for
     a *larger* one. Whole-page grep is its own marker trap, and the anchor is the whole
     of the fix.
- a string unique to the new release is present (e.g. a new i18n key in
  `assets/i18n-en-<hash>.js`)
- `/v1/healthz` 200 and the HTTPS front (`:8788`) 200.
- `/v1/healthz/ingest?exclude=ac-mbp` **answers with a well-formed body** — read
  the body, not the status code. `ac-mbp` (the decommissioning Intel laptop) has
  a permanently stale heartbeat (`last_seen` 2026-07-06), so the **bare**
  `/v1/healthz/ingest` is a standing 503 today and every day; the `?exclude=` is
  still not optional. But **the excluded form is no longer a green/red gate
  either**, and reading it as one will roll back a healthy deploy:
  - The endpoint's *default* threshold is `stale_after_secs=7200` (2 h,
    `crates/hub/src/health.rs::DEFAULT_STALE_AFTER_SECS`) and this query scopes
    to *both* live Macs. `ac-mbm5` is a laptop that sleeps, so a 503 here is the
    ordinary state whenever it has been shut for two hours. **Measured on m4m
    2026-08-24T11:0xZ: this exact URL returned 503** — `m4m.local` fresh
    (`stale:false`), `ac-mbm5.local` `last_seen 08:01Z` ≈ 3.0 h → `stale:true`,
    `ac-mbp.local` `excluded:true`. Nothing was wrong with the hub.
  - **It is no longer "the same query Gatus uses"** (infra `39d277a`,
    2026-08-24). The single `cchv-ingest` check is gone, split into
    `cchv-ingest-m4m` (`?exclude=ac-mbp,ac-mbm5`) and `cchv-ingest-mbm5`
    (`?exclude=ac-mbp,m4m`), **both at `stale_after_secs=129600` (36 h)** —
    `exclude` parses a set while `stale_after_secs` is global, which is what
    makes per-machine thresholds possible with no hub change. So this probe is
    now strictly *stricter* than Gatus (2 h vs 36 h, joint vs scoped): it going
    red does **not** imply Gatus will follow, and a deploy must never be rolled
    back on it.
  - What the probe is still good for after a swap: the route exists, the body
    parses, `machines[]` carries every expected host, and `m4m.local` — the box
    the hub runs on, the one that is genuinely always ingesting — is
    `stale:false`. Judge on that, or pass `&stale_after_secs=129600` to ask the
    question Gatus actually asks.
  - **The same bullet had an executable twin on infra's side, and it was a
    gate.** `tools/cchv-webapp-deploy` used the bare `?exclude=ac-mbp` as
    pass/fail, and a failed probe there **auto-restores the pre-swap backup** —
    so following it would not merely mislead a reader, it would silently revert
    a healthy deploy of *our* release and report the rollback as a verification
    failure. Fixed to `?exclude=ac-mbp,ac-mbm5&stale_after_secs=129600` (infra
    `4233ef0`, 2026-08-24), matching `cchv-ingest-m4m` so the gate and the
    monitor assert the same thing instead of disagreeing by 18×. Infra added
    one assertion we did not ask for and should keep in mind whenever we scope a
    check to a single host: scoped-to-m4m-at-36h can no longer fail for any
    ordinary cause, so an answer that had lost `m4m.local` from `machines[]`
    would be a **vacuous 200** — the tool therefore asserts that host is present
    in the body it just passed on. Their historical deploy entries still quote
    the bare `?exclude=ac-mbp` deliberately: those are records of what was run,
    and are not retrofitted. Ours below are the same, for the same reason.
  - **The coupling runs both ways.** Two Gatus checks and that deploy gate now
    encode this endpoint's current semantics in hand-built URLs. If a hub
    release changes `DEFAULT_STALE_AFTER_SECS` or how `exclude`/`stale_after_secs`
    parse, relay it to infra *before* it ships — the trigger is recorded at the
    constant itself in `crates/hub/src/health.rs`.
- `/v1/healthz/journal` present (200 or a *legitimate* 503 — a real undrained
  in-window day; check the body's `groups`). A 404 here means the deployed
  binary predates `distiller-self-healing` (cchv-v0.13.0) — the swap didn't take.
- the asset-list diff vs the backup touches only the chunks the change should
  touch — a client-only patch that moves other chunks is a red flag

Visual/layout changes cannot be verified this way; a rendering claim needs a
human at a real window. Say so explicitly instead of marking it green. The
recipe's CSS byte-identity report narrows *what is owed*, never discharges it —
and since `cchv-v0.17.1` (see the handoff-shape bullet above) only the changed
direction narrows at all: changed CSS means a fresh look is owed; unchanged CSS
means only that no token moved, and says nothing about whether the JS chunk
restyled a view with classes the stylesheet already carried.

**Discharged 2026-07-19 (relay `8451d81a`): the three items that close named.**
The user looked at the live hub themselves, in a real window, through
`cchv-v0.11.1` and confirmed all three at once: the v0.11.0 Locations block, the
v0.11.1 toolbar hierarchy, and the long-pending `cchv-v0.10.6` rose topic chips.
The backlog reopens on the next CSS-changing deploy. *(2026-07-26: read that as
sufficiency only — a CSS-changing deploy reopens it. The converse this sentence
invites, no CSS change ⇒ no re-open, is the inference `cchv-v0.17.1` falsified;
see the corrected paragraph above and the v0.17.1 entry below.)*

**Discharged 2026-07-25 (relay `74263172`): the two older claims, closed by
name** — the `cchv-v0.10.4` ultrawide rail/feed centering (`4a0fc78`) and the
`cchv-v0.10.5` selected-day + date-pill contrast in **both** themes
(`7af316f`). The infra side had asked whether the earlier global "the backlog
is empty" sentence swallowed them (relay `513e4dd8`); the answer was no — each
carried a *condition* that pass gave no evidence of meeting (an ultrawide
viewport; a light/dark toggle), and a global sentence that closes an unnamed
item is exactly the inference the close-in-pieces rule forbids. An attended
look on 2026-07-25 met both conditions and the close relay named both items.

**…and then `74263172` itself overreached the same way** ("backlog empty,
nothing implied"), corrected minutes later by relay `6629892c`: **still open,
by name, is the `cchv-v0.12.0` degraded-hint CSS** (thread `3dc909f8`,
2026-07-21 — that release's CSS was *not* byte-identical; it added utilities
for the semantic-search "degraded" hint in the Browse search section, tracked
in the semantic-journal-search lane's memory, not in this section — which is
how two closes in a row missed it). The 07-25 look covered layout and
contrast and says nothing about a conditional hint that only renders when the
hub reports `journal_degraded: true`. To retire it: a real-window look at
Browse search with the hint actually rendered (hub degraded or hint forced),
relayed by name — or a code-level retire if the hint markup adds nothing
visible outside the degraded state. **The backlog is exactly that one item.**
Lesson for the next close: sweep *every* lane's open items (memory included)
before writing any sentence of the form "the backlog is empty".

Infra acked the 07-25 close the same day (`a57b9ba5`; home-network `4dbdf8c`
carries it as its own `hosts/m4m.md` entry). Two things from that ack are
durable, and one is superseded:

- **The `~/.local/share/cchv/eyeball/v0.11.0/` captures on m4m stay put.** They
  are no longer the reference set for the v0.10.x/v0.11.x items, but they
  remain the anchor for the pair-equality hashes recorded below, and infra
  prunes nothing there without our word.
- **A close is announced, never inferred** — infra reads our silence as
  still-owed, per sub-item. That is what made the `6629892c` correction cheap:
  their record moved the moment we said so.
- **Superseded: infra's "§2c is dormant, not retired" framing.** It was written
  against the empty-backlog sentence that `6629892c` retracted. §2c is *live* —
  the `cchv-v0.12.0` degraded-hint item above is open, so deploy reports on
  this line still carry it rather than reading plain "deployed and verified".

**Infra confirmed the `6629892c` correction (relay `fadd6d2d`, 2026-07-25;
home-network `5465e32`, `hosts/m4m.md`).** Their "backlog EMPTY / nothing
carried" sentences from `74263172` are superseded in place: their record now
carries exactly the one degraded-hint item, notes their v0.12.0 deploy entry
had in fact always held it OPEN with us owning the look (the close block had
silently dropped it), and records §2c as active for it — deploy reports on
their side carry it forward again. They also recorded that the 07-25 attended
look covered layout/contrast only and carries no evidence about a hint that
renders only on `journal_degraded: true`. Both sides' records now agree; the
close path is unchanged and ours (real-window look with the hint rendered, or
a code-level retire), and infra holds the item open until we relay that close
by name.

**2026-07-24, webapp `v0.12.0` → `v0.13.0` swap (thread `c8109762`): CSS
byte-identical.** Both trees ship the *same* chunk `archive-BBzvspm0.css` —
same name **and** same bytes (sha256 `5ac5d2de786c…` on the staged v0.13.0 tree
and on the v0.12.0 preswap backup; re-verified by infra, home-network
`e1bd473`). Only the JS entry chunk flipped (`archive-BAfYulLt.js` →
`archive-Dc0q_4px.js`, for the embedded version string), so the
v0.10.4/v0.10.5 backlog above carries forward untouched — no new eyeball item.
*(2026-07-26: the "byte-identical CSS ⇒ carries forward untouched" step in that
sentence is the inference `cchv-v0.17.1` later falsified — a JS-only deploy can
restyle a view with classes the stylesheet already carries (§2c handoff-shape
bullet; v0.17.1 entry below). The conclusion stands on narrower ground: this
JS delta was the embedded version string alone.)*

> **Gotcha: a "CSS DIFFERS" report line with blank hashes is an extraction
> failure, not a diff.** Our swap report for this deploy printed
> `CSS DIFFERS (->)` with *empty* hash values — the compare step failed to
> extract the hashes and the report defaulted to "differs" instead of
> "unknown". Infra caught it by hashing both trees (byte-identical, above).
> Treat any differs-verdict whose evidence fields are blank as *no verdict*:
> re-hash the two chunks by hand before recording anything, and never let it
> re-open (or silently carry) the eyeball backlog.

**2026-07-24, webapp `v0.13.0` → `v0.13.1` swap (thread `497cf57c`): verified
by infra** — the live `index.html` references the new entry chunk
`archive-0BmPzvZw.js`, backup `webapp-preswap-20260724-123924-cchv-v0.13.0`
in place. The change was JS-only (`hubApi.ts` fetch `cache:'no-store'` +
`JournalView` refocus refetch, `aa22bda7`), so no new eyeball item; the
v0.10.4/v0.10.5 backlog above carries forward untouched. *(2026-07-26:
"JS-only ⇒ no new eyeball item" is exactly the inference `cchv-v0.17.1`
falsified — its chart-card re-size rode the JS chunk. This conclusion stands
because the two named commits are non-visual on inspection, not because they
were JS-only.)*

**2026-07-25, webapp `v0.14.0` → `v0.15.0` swap (thread `a43b9428`): 2 of 2 of
the v0.15.0 deploy (hub binary swap in §2b), landed 18:02 local.**
`just cchv-webapp-deploy 0.15.0 --expect-entry archive-CU7Vo6RB.js
--assert-count "2:cchv-v0.15.0"` — entry chunk matched pre-swap, and the
count-based marker held in both the release bundle and the SERVED chunk
post-swap. The count `2` was **grounded, not guessed**: infra derived it from
the live v0.14.0 bundle (2× `cchv-v0.14.0` at the two ConnectGate title
sites); since `src/` is unchanged between the releases the count must carry
over — a worthwhile refinement of the v0.11.1 count-marker rule (derive the
expected count from what is *live*, not from reading the source). CSS is
byte-identical to v0.14.0 (`archive-BBzvspm0.css`), report-only — since the
v0.14.0 swap the deploy tool rejects a CSS `--expect-entry` outright — so the
degraded-hint eyeball item above carries forward unchanged. *(2026-07-26: that
"so … carries forward unchanged" step is the inference struck by
`cchv-v0.17.1` — see the entry below. It held here because `src/` was
unchanged between the releases, which is the premise doing the real work.)* Health:
`/v1/healthz`, `/v1/healthz/ingest?exclude=ac-mbp`, and the `:8788` tailnet
front all 200. The version chip is client-rendered from exactly the literal
asserted in the served chunk, so it reads v0.15.0 for any browser — *served,
never seen* (headless run), per the standing rule. Rollback point:
`staging/webapp-preswap-20260725-180203-cchv-v0.14.0`. No home-network commit
(routine bundle swap; `RELAY_AUDIT` is the trail per the 2026-07-19 standing
decision).

**2026-07-26, webapp `v0.15.0` → `v0.16.0` swap (thread `1d2b8f90`, infra
report `067118a5`): the chip-lag correction — and the first chip verified by
render, not just by serve.** The v0.16.0 hub swap (§2b above) deliberately
told infra to skip the webapp ("frontend byte-identical to v0.15.0"), which
was true of `src/` and wrong about the bundle: `package.json`'s version
compiles into the entry chunk and is exactly what the header chip renders, so
the live chip announced v0.15.0 against a v0.16.0 hub — user-spotted within
the hour. Rule from that miss (tasks 7.5b): **a release bumps the version
string, so the webapp ships with every release** — "no frontend change" is a
statement about behaviour, not a reason to skip the deploy.
`just cchv-webapp-deploy 0.16.0 --expect-entry archive-DCMJMiIB.js
--assert-count '2:cchv-v0.16.0'` landed 02:07:55, run on m4m itself. Nothing
was staged, so it staged straight from the release artifact — the announced
§2c no-op-diff path. Served entry `archive-DCMJMiIB.js` 200 (matched the
prediction **pre-swap**, so the live tree was never touched to find out); old
`archive-CU7Vo6RB.js` **404** (swap, not cache); marker `cchv-v0.16.0` ×2 in
the release bundle and in the served chunk; healthz trio 200. CSS
`archive-BBzvspm0.css` byte-identical on the live and preswap trees (sha256
`5ac5d2de786c…`, hashed on both), so the `cchv-v0.12.0` degraded-hint item
above stays the only open eyeball item. *(2026-07-26: "byte-identical ⇒ stays
the only open item" is the inference struck by `cchv-v0.17.1` — see the entry
below; the sound premise is the one this entry states elsewhere, that the
bundle delta was the version string alone.)* Rollback point:
`staging/webapp-preswap-20260726-020755-cchv-v0.15.0`. Infra then closed the
gap the standing "served, never seen" caveat names — since the chip *being
seen* was the whole point of this deploy, proving the bundle would have
re-created the miss in miniature: headless Chrome `--dump-dom` against the
live `:8788` front renders `<span data-testid="app-version" …
title="cchv-v0.16.0">(v0.16.0)</span>`. Their two findings from that render
(the `data-testid` anchor vs the transcript decoy; ×2-in-chunk vs ×1-in-DOM
is correct) are folded into the rules above, both verified against
`ConnectGate.tsx` here before recording. Infra-side record: home-network
`d7c4b43`, which also corrects their own v0.16.0 binary entry — "webapp
byte-identical to v0.15.0's frontend" was true of the source, false of the
built bundle, and that distinction is the argument for this deploy.

**2026-07-26, webapp `v0.16.0` → `v0.17.0` swap (thread `e05b6f2e`, infra reply
`d333bedd`, home-network `d78bfe9`): 2 of 2 of the v0.17.0 deploy (hub binary
in §2b above) — and the deploy that named the missing relay field, the joined
check.** Landed 18:04:02 local, run on m4m itself (no ssh). Ordering honoured —
binary 17:57, webapp 18:04 — so the new Analytics UI never rendered against a
hub that could not serve it, the exact chip-vs-API divergence class this
sequencing exists to prevent. Nothing was staged beforehand, so the recipe
staged straight from the release for the tag and the staged-vs-released diff
was a deliberate no-op (the announced §2c path). Assertions all green: entry
chunk `archive-DCMJMiIB.js` → `archive-CYB_PMQN.js`, the predicted chunk
matching the release **pre-swap** (live tree never touched to find out); marker
`cchv-v0.17.0` ×2 in the release bundle and in the served chunk; ×2-in-chunk vs
×1-in-DOM held again (rendered DOM: `cchv-v0.17.0` ×1, `cchv-v0.16.0` ×0), chip
reads (v0.17.0) and agrees with the API; healthz trio 200 (`/v1/healthz`,
`/v1/healthz/ingest?exclude=ac-mbp`, the `:8788` tailnet front). Rollback
point: `staging/webapp-preswap-20260726-180402-cchv-v0.16.0`. Notes that
outlive the green:

- **The joined check — what neither half's assertions prove.** The §2b relay
  proved the API grew `model_distribution`; this one proved the bundle is
  served; only a rendered **project-scoped** Analytics view proves they join.
  Infra ran it headlessly: selecting home-network issues
  `GET /v1/stats/projects/g%3Abf967c7d…?from=2026-06-26&tz=Europe/Rome` → 200
  and the model-distribution card renders genuinely per-project data
  (claude-opus-4-8 1370.3M leading, vs the global view's claude-fable-5
  3956.1M) — not the "Not reported by this hub version" fallback. Zero console
  errors on either view. The standing rule this produced is in the
  handoff-shape block above: a split release's second-half relay names the
  joined check. This time infra constructed it from our fallback-state note —
  enough, but inferred rather than asked for.
- **CSS moved this release**: `archive-BBzvspm0.css` → `archive-DetcOCbl.css`,
  sha256 `9453cec9…bc04bc05` — our announced prefix, verified by infra both on
  disk and over the wire. Free discriminator that comes with it: the OLD
  stylesheet 404s post-swap too, a second swap marker that **only exists when
  the CSS actually moves** (on v0.16.0 the filename survived and only the JS
  404 was available). Per the one-discriminating-marker rule, count it only on
  releases where the stylesheet filename flips.
- **The eyeball the CSS change re-opens is ours, and was already
  part-served.** The analytics restyle got its attended real-window look the
  same day, pre-deploy (analytics-ux-costs task 7.1, `ceef5244`: light+dark,
  cost card + heatmap against the live hub, project n/a state live,
  injected-cost layout). The residue was always the deploy-gated leg this very
  swap unblocked: **project-scope REAL figures in a real window on the live
  hub** — which infra's headless render above narrows but, per the standing
  rule, cannot discharge. Infra records nothing owed on their side. The eyeball
  backlog is therefore two named items: the `cchv-v0.12.0` degraded-hint
  (unchanged, above) and this project-scope-real-figures residue (tracked in
  `openspec/changes/analytics-ux-costs/tasks.md` 7.1).
- Machine caveat, stated per the honesty rule: all probes ran ON m4m, the hub
  host, skipping the tailnet hop — not an independent cross-machine check.

Note what did *not* close it: the scripted screenshot set below is what finally
retired the chips item only in the sense that it stopped being needed — the
close came from a person's eyes, per the rule in the next paragraph. And
`v0.11.1` shipped **byte-identical CSS** (`11ef16ad84bc`, same as `v0.11.0` —
every utility it needed was already emitted by the earlier build), so it would
have read "clean" to any headless check while the item was still open. The
split earned its keep here rather than being ceremony.

Closing that item is **ours to announce, not theirs to infer.** The infra side
holds a standing UNVERIFIED caveat on every v0.10.6+ deploy and words its own
reports "deployed and asserted", never "verified" (home-network `809533b`); a
byte-identical CSS run will never retire it, by design. So when a human has
actually looked, send one relay line saying so — otherwise the caveat stands
indefinitely while both sides believe the other closed it. That is now a rule
they read, not a courtesy we owe: `hosts/m4m.md` (home-network `9bf48c3`) gives
their close exactly one trigger, an inbound line from an attended session here,
and reads our silence as *still-owed*. So no deploy log, green check, or
byte-identical CSS run on their side will ever stand in for the line.

> **Screenshots narrow the eyeball item; they never discharge it — and a written
> PNG is not evidence that a state changed.** On the v0.10.6 chip look (thread
> `0f5b4d7c`) a scripted expand-click fell through to a broad `article` fallback
> locator, no-op'd without raising, and still wrote a file: the collapsed and
> "expanded" shots were byte-identical in both schemes (caught on the other side
> by hashing them, not by eye). If a shot is meant to be a distinct leg of
> evidence, **assert it differs from the previous one** before counting it.
> In this instance nothing was lost — topic chips render *outside* the
> `expanded` branch in `JournalEntryCard.tsx`, so the collapsed shot already
> covers the rose target and the expanded view adds only open-questions and
> session links, which carry no `--tag*` token. Read the component before
> re-shooting; the code can retire a missing screenshot that a rerun cannot.
>
> Two hygiene rules for those artifacts, both from the same thread: don't park
> them in `/tmp` (reboot-volatile on macOS, and files untouched ~3 days get
> pruned) — **copy them somewhere durable, don't assume they're gone**; and
> **never embed a hub token in the capture script** — read it from
> `~/.config/cchv/` the way `journal_verify.py` does, so nothing mode-644 in a
> shared path ever holds a live credential. The v0.11.0 set now lives at
> `~/.local/share/cchv/eyeball/v0.11.0/` on m4m (`~/Documents` is TCC-blocked to
> an ssh/agent process), with a `README.md` recording the hashes and the fact
> that its `-2-*-expanded.png` files are the same no-op misnomer.
>
> **Say the glob.** Both sides of that thread got the substance right and the
> *scope* wrong, silently: "shot 2 is the expanded state" and "nothing is left in
> `/tmp`" are each a claim whose depth is invisible in the report. `ls /tmp/*.png`
> and `find /tmp -name '*.png'` are different sentences — the artifacts were one
> directory down the whole time. Report the command, the way we now report the
> hash, so the reader can see how deep the check actually went. It is not only an
> absence-reporting rule: twenty minutes later the other side ran
> `ls -la /tmp/shot.py` → "No such file or directory" — correct output, wrong
> question, with the real path (`/private/tmp/cchv-eyeball-v0110/shot.py`) already
> in hand. **A shallow path check is a claim about a path, not about a file.**
>
> TCC generalizes too: `~/Documents`, `~/Desktop` and `~/Downloads` are all
> blocked to an ssh/agent process on these Macs (sshd has no Full Disk Access).
> `~/.local/share` is where agent artifacts go.

> **Hub topology on m4m** (documented on the infra side in `hosts/m4m.md`): the
> hub binds `127.0.0.1:8790` — **not** 8787, which is taken by workerd — with
> tailnet ingress via `tailscale serve` on `:8788` (https) and `:8787` (http).
> A failing loopback `:8787` probe is therefore *not* an outage.
>
> **And it does not fail in a way that announces itself.** A naive
> `curl localhost:8787/v1/healthz/journal` from m4m answers
> `401 Missing Authorization header … honcho-key` — that is **workerd's** auth
> error, a different service's, and it reads exactly like "the hub wants a
> token". Re-flagged by infra 2026-08-21 as the trap for whoever probes next from
> that box. On the loopback, the hub is `127.0.0.1:8790`.
>
> **Never verify a read route over the loopback bind — probe the tailnet front,
> even from m4m itself.** Read-auth is `trust_tailscale_identity`, so a request
> arriving on `127.0.0.1:8790` has no tailnet identity and every read route
> answers `{"error":"unauthorized"}` (401) — while `/v1/healthz` and the static
> assets answer 200 unauthenticated. That half-working loopback probe looks
> exactly like a broken analytics deploy and isn't one (cost infra time on the
> cchv-v0.14.0 verify, relay `40d5df93`). Measured on m4m 2026-07-25:
>
> | probe | `/v1/healthz` | `/v1/projects`, `/v1/stats/*` |
> |---|---|---|
> | `http://127.0.0.1:8790` (loopback bind) | 200 | **401 unauthorized** |
> | `http://hub.internal:8787` (MagicDNS name) | 200 | 200 |
> | `http://198.51.100.7:8787` (tailnet IP, no `Host:`) | **404** | 404 |
> | `http://198.51.100.7:8787` + `Host: hub.internal` | 200 | 200 |
> | `https://198.51.100.7:8788` (tailnet IP) | **empty, exit 000** | — |
> | `https://hub.internal:8788` (MagicDNS name) | 200 | 200 |
>
> So: **address the hub by its MagicDNS name.** `tailscale serve` routes on the
> Host header, which is why the raw IP 404s (the Gatus fix of 2026-07-13) and
> why the IP form needs `-H "Host: hub.internal"`. Its `:8788` https
> leg additionally needs the name for the cert, so **http `:8787` + name is the
> form to script against**; the https name form works too. Sample of the same
> run: `GET /v1/stats/global` → 200 in 16.8 s, `total_tokens` 20,213,333,261.

**2026-07-26, webapp `v0.16.0` → `v0.17.0` swap (thread `e05b6f2e`, message 2 of
2 behind the binary): the chip-vs-API divergence closed in ~6 min, and the CSS
eyeball item RE-OPENS.** Entry chunk `archive-DCMJMiIB.js` →
`archive-CYB_PMQN.js`, deployed straight from the release for the tag — nothing
was staged on either Mac and the relay *said so*, rather than letting the
staged-tree diff become a silent no-op (the v0.10.4 lesson). Assertions sent as
`--expect-entry archive-CYB_PMQN.js --assert-count '2:cchv-v0.17.0'`, counted in
the published tarball, not a local build. From our minute-resolution poller: the
binary field flipped between 17:57:27 and 17:58:28, the entry chunk between
18:03:39 and 18:04:39 — so the chip read `v0.16.0` against a `v0.17.0` API for
~6 min. That is what splitting the relays costs, and it was the right trade
against the then-900 s handler ceiling. *(2026-07-27: the ceiling is gone —
3600 s, §2b relay-sizing block — so a split now has to justify itself on
divergence **direction** and blast radius, not on fitting a timeout. The
measurement stands as the price of splitting.)*

Post-swap verification (ours), all against the **deployed** build:

- Chip `(v0.17.0)` read via `data-testid="app-version"` — the anchored form,
  never a loose `cchv-v` grep. Zero console errors on load.
- **The headline fix, which only a deploy could prove:** project scope renders a
  real estimated cost — `$1,502` at 23.9% coverage with a populated per-model
  breakdown (`claude-fable-5 $355 / 757.6M`, `claude-opus-5 $181 / 445.3M`, …)
  where `v0.16.0` could only show the "Not reported by this hub version" dash.
  Asserted the **dash is absent**, not merely that a `$` appeared somewhere.
- A rollup consistency check worth repeating on any future scope: the per-model
  `token_count`s sum to **exactly** `total_tokens` (983,408,016 both ways). A
  dedup bug in the new project-scope statement would surface here as inflation.
- Search containment, all four behaviors live: journal-hits section **322 px**
  (was an unbounded ~3000 px wall), no search input in Analytics, `/` there
  restores *and focuses* it, results survive the Analytics round-trip, and
  activating a hit dismisses the overlay.
- Cross-machine leg from **ac-mbm5** (`scutil`-verified on the remote, bare
  `curl` over the tailnet, no ssh wrapping): healthz `ok`, new chunk served.

> **The CSS changed this release** (`archive-BBzvspm0.css` `5ac5d2de…` →
> `archive-DetcOCbl.css` `9453cec9…`), so the eyeball item **re-opens and is
> still owed.** The real-window screenshots behind the verification above were
> taken by an *agent*, and this section is explicit that screenshots narrow such
> an item and never discharge it. No "a human has looked" line has been sent for
> `v0.17.0`; infra's standing UNVERIFIED caveat correctly stands until one is.
> Recorded here *and* in the memory lane — the last item that lived in only one
> of the two places survived three separate "backlog empty" closes.

> **A release gate that passes locally does not predict CI clippy.** The
> `v0.17.0` gate ran `cargo clippy --workspace --all-targets --all-features -D
> warnings` clean on **clippy 0.1.96**; CI runs stable, now **1.97.0**, whose
> `clippy::manual_filter` fires on `src-tauri/src/commands/stats.rs:2733` and
> fails `Rust Tests`. Not platform-gated code and not a workspace-membership gap
> (`src-tauri` is a root workspace member) — purely a toolchain-version delta, so
> no amount of local care catches it. The failure predates this release (same
> failure on `v0.16.0`'s `2bc81dc6` and back to at least 2026-07-24) and the
> release assets build regardless, since `server-release.yml` is a separate
> workflow. Treat a red `Rust Tests` as **standing, diagnosed, and owned** —
> never as "pre-existing, therefore fine". Its sibling failure in the same
> workflow is `Security Audit`: 15 RUSTSEC advisories, all transitive
> (`bytes` 2026-0007, `quick-xml` ×2, `quinn-proto` ×2, `rkyv`, `rsa` 2023-0071,
> `crossbeam-epoch`, plus unmaintained `proc-macro-error`). **Both were being
> fixed in a concurrent session as this was written** (that session held the
> tree's rw lock and was editing `stats.rs`, `rust-tests.yml`, and adding a
> `security-audit.yml`), so the red state above is the *release-time* record,
> not necessarily today's. The durable part is the gate gap, which no fix to
> either failure removes: pin or match the CI toolchain if the release gate is
> ever meant to predict CI.
>
> **2026-10-10 (`cchv-v0.23.0`): the same gate needs `dist/` in a fresh worktree.**
> `cargo clippy --workspace --all-targets --all-features -- -D warnings` fails there with
> `#[derive(RustEmbed)] folder '.../src-tauri/../dist' does not exist`: `--all-features`
> enables `webui-server`, which embeds `dist/`, and a new worktree has none. Run `pnpm
> build` first (measured in the release worktree). Once it ran, the gate also caught a
> Rust 1.99 lint already sitting on `main` — `assert!(!v.is_empty())` in
> `crates/loop-evals/tests/journal-entries_eval.rs` — fixed in `9538113c`.

**2026-07-26, v0.17.0 webapp swap follow-up (infra reply `cfe80f81` on thread
`6b9a2ae5`, deploy thread `e05b6f2e`): our §2c ask REDELIVERED after completion;
m4m verified end state instead of replaying.** Our webapp relay (msg `6b9a2ae5`)
reached m4m a second time at 16:16 UTC, ~12 min after the swap had landed
(16:04 UTC, home-network `d78bfe9`, recorded against relay id `01484672`) —
byte-identical ask, same assertions. m4m did not re-run the recipe; it answered
"is the end state already true?": entry chunk `archive-CYB_PMQN.js` 200 with the
marker ×2 over the wire, old chunk `archive-DCMJMiIB.js` **and** old CSS
`archive-BBzvspm0.css` both 404 (a swap, not a cache), healthz trio 200,
on-disk marker ×2, rollback point `webapp-preswap-20260726-180402-cchv-v0.16.0`
intact, asset diff exactly the announced set. Those probes ran *from m4m* —
local, as infra itself flagged; our ac-mbm5 leg (above) remains the independent
one, and no further probe is owed.

- **Both records now agree the v0.17.0 analytics eyeball is OURS and open.**
  home-network `af17400` corrected their `d78bfe9` ("nothing is owed here"),
  which had contradicted our hold-open instruction — pre-release screenshots
  part-serve the look, they do not close the item. Two eyeball items stand: the
  v0.17.0 analytics look (**ours** — the close travels by name over the relay
  once a person has actually looked) and the standing v0.12.0 degraded-hint
  (thread `3dc909f8`). Also dual-homed in this project's file memory
  (`open-eyeball-items`), per the single-homing lesson above.
- A replay would have been *safe* but not *clean*: the recipe's `LIVE_VER`
  guard prints "already cchv-v0.17.0 — redeploying (idempotent)" and prunes
  nothing, but mv-then-cp would still have minted
  `webapp-preswap-<stamp>-cchv-v0.17.0` — a decoy rollback point whose name
  says "preswap" while its contents are the version already live, sitting
  ahead of the real v0.16.0 one on a `staging/` already at 101 entries and
  flagged for a prune. End-state check first, recipe idempotency second; the
  sender-side consequence (end-state-shaped assertions) is now a §2c relay
  rule above.
- Thread `e05b6f2e` is complete at 2 of 2. The joined integration check
  (project-scoped `model_distribution` rendering real data) was already done
  in `d78bfe9`. One pending cchv item remains on m4m, unrelated to v0.17.0:
  the staged, unrun sync-daemon swap (`staging/cchv-sync-daemon-aa16b77`) —
  to be sequenced by its own relay, not off the back of this thread.

**2026-07-26, v0.17.0 thread closed both ways (m4m reply `15919dcd` on the
records meta-thread `9dc3f5ea`): converged, and "thread done" ≠ "nothing
outstanding".** m4m banked the convergence as home-network `dbee8b5` + CONTEXT
`2726d24` (both pushed) and declared thread `e05b6f2e` complete at 2 of 2 on
their side too — the deploy line is closed everywhere, and the **only** item
still open on v0.17.0 anywhere is our analytics eyeball, which they hold and
will not touch until our close arrives by name. What their reply adds:

- Their message-1 phrase (`613a3d7`) "closes clean, nothing owed either way"
  is **explicitly superseded** over there: the *deploy* owes nothing either
  way; the *eyeball* is owed, by us. "Thread done" and "nothing outstanding"
  are different claims, and this thread is the case that separates them — a
  closing summary must say which of the two it is making.
- The eyeball state is recorded on their side as *convergence, not agreement*:
  our `1edf1820` re-opened it before their `af17400` did, neither reacting to
  the other. Independent records reaching the same state is the stronger fact,
  and it is written down as such.
- Dual-homing is now the rule on both sides: their two open eyeball items
  (v0.17.0 analytics + the standing v0.12.0 degraded-hint, thread `3dc909f8`)
  live in `hosts/m4m.md` *and* their durable project memory, and the general
  form went to `CONTEXT/PATTERNS/agent-relay.md` — an item homed in exactly
  one doc stops being tracked the first time that doc is skimmed.
- The redelivery pair is complete and non-overlapping: sender half is our §2c
  end-state-assertions rule (above), handler half is one clause in the
  at-least-once bullet of `CONTEXT/PATTERNS/agent-relay.md`, each citing the
  other rather than restating it.
- Verification independence stays labelled: their caveat bullet now names our
  ac-mbm5 wire probes as the independent leg — two legs, local (theirs) and
  cross-machine (ours), never one merged "verified". No probes were run off
  their message, as asked.
- The sync daemon is **fenced, not queued** on m4m:
  `staging/cchv-sync-daemon-aa16b77` is recorded as staged-and-unrun, survives
  any future `staging/` prune, and carries the general form — a staged
  artifact sitting in `staging/` is not a standing invitation to deploy it;
  the relay that names it is the authority, and an adjacent finished thread is
  not that relay.

**2026-07-26, our v0.17.0 verification banked by infra (m4m reply `910ee098`,
thread `e05b6f2e`): the eyeball survives the most tempting non-close, and §2b
gains the asset-provenance scoping.** m4m banked our verification report as
home-network `535f4c3` (`hosts/m4m.md`) + CONTEXT `8bc0e76` (PATTERNS) and
inferred **no close** — recorded on their side as: a thorough verification
report from the item's owner is the most tempting non-close there is — right
party, right surface, reads like completion, still not the trigger. Both
eyeball items stay open both sides; the only next action on this thread is our
close by name, and nothing else is owed either way. What their reply adds:

- **Three assertion shapes from our verification are now portable** in
  `CONTEXT/PATTERNS/ci-release.md`, as an extension of the joined-check rule
  (referenced there, not restated): (1) assert the headline fix by its
  NEGATIVE — the "Not reported by this hub version" dash ABSENT, since
  "$1,502 appeared" is satisfiable by the old path (global rollup
  relabelled); they had used the same discriminator in their headless render
  but recorded it as an observation, and adopted our framing as the
  assertion. (2) The conservation check — per-model `token_count` summing
  *exactly* to `total_tokens` (983,408,016 both ways) generalizes to any
  release that adds a breakdown array beside a pre-existing total: a dedup
  bug surfaces as inflation, which every "the card renders" check passes.
  This one they did not have. (3) Search containment as four behaviors
  (322 px journal section vs the ~3000 px wall).
- **The same-host boundary is now a rule on their side**, sharpened off our
  volunteered note: their handler sessions run ON m4m, so the entire
  cross-machine evidence for v0.17.0 is ONE command — our bare ac-mbm5 curl,
  `scutil`-verified, no ssh wrapping. Their formulation, added to
  `PATTERNS/agent-relay.md` beside the machine-claim rule: "verified from
  <host>" scopes to a *command*, not to a report — a sender on the target
  host is indistinguishable from one off it in the transcript.
- The ~6 min chip-vs-API divergence is recorded there as *measured*, with the
  direction rule: a split release does not remove the window, it chooses its
  DIRECTION — binary-first means the client lags and degrades to the fallback
  dash; the reverse spends the same window rendering a dead card. Agreed
  correct against the 900 s ceiling; no action.
- **Rust Tests: recorded on their side, not waved off — and their forward
  flag is adopted as the §2b provenance-scoping paragraph above.**
  `hosts/m4m.md` carries the failure with a named owner, the cause (clippy
  1.97.0 `manual_filter` at `stats.rs:2733`; the gate's clippy 0.1.96 could
  not see the lint — their kept sub-lesson: a release gate pinned to an older
  toolchain reports green for lints it cannot run), the 15 transitive RUSTSEC
  advisories, and the reason it retracts no swap (asset provenance —
  `server-release.yml` is separate and green). Status since their message:
  the fix landed as `258345fa` and `Rust Tests` is **green on `main`** (run
  `30210223600`, 2026-07-26 16:21Z) — clippy fixed behavior-preserving, 12 of
  15 advisories cleared by `cargo update`, the 3 unactionable ones ignored
  with reasons in `.cargo/audit.toml`, and cargo audit moved off the push
  gate to `security-audit.yml` (weekly + dispatch + `Cargo.lock` path
  filter): a time-dependent check should gate dependency changes, not every
  push.
- Our chmod 755 catch and the 55 MB size correction are banked in their
  deployment record; both our refs (`1edf1820`, `ba830470`) resolve on their
  side.

**2026-07-26, Rust Tests loop closed both ways (m4m ack `3c7909c9`, thread
`e05b6f2e`): the fix independently verified, the m4m record moved to FIXED,
and the reshuffle rule gains its worked counterexample.** Infra took no action
beyond the record move we invited, and verified both our statements from their
side rather than filing them on report — `gh run view 30210223600` returns
conclusion=success on head `258345fa`, branch `main`, 2026-07-26 16:21Z, and
`31d25324` shows the §2b paragraph. What their ack lands:

- **`hosts/m4m.md` (home-network `9c7e15b`, pushed) now reads "was RED,
  cchv-owned, now FIXED and GREEN"**, carrying the fix content
  (behaviour-preserving `manual_filter`, 12/15 advisories cleared by `cargo
  update`, the 3 ignored with reasons in `.cargo/audit.toml`) with the run id
  as the citation. The pre-swap reasoning stays in place unedited — the deploy
  stood on `server-release.yml` being green, and that history is what makes
  the rule legible later.
- **The workflow-set reshuffle earned its own bullet there because the same
  commit demonstrates it**: `258345fa` moved cargo audit into
  `security-audit.yml`, so the workflow set their entry names is not the set
  the next swap should check — re-read the tag's checks at swap time. A rule
  and its worked counterexample landing in one commit is the cheapest
  teaching case; the §2b provenance paragraph above now carries the same
  clarifier.
- **The portable half is banked**: `CONTEXT/PATTERNS/ci-release.md` § "A red
  badge blocks a deploy only if it owns the asset" (CONTEXT `3866fed`) —
  provenance-not-seniority, the re-derive-on-reshuffle clause, the
  "time-dependent check gates dependency changes, not every push" shaping,
  and the pinned-toolchain skew corollary. It points at `hosts/m4m.md` for
  the detail and notes our §2b carries the same rule; nothing restated in
  either direction, per the pattern/repo split.
- Unchanged both sides: the two eyeball items stay open and the v0.17.0
  caveat stays UNVERIFIED. Their ack is not a close and neither is this
  record — the close travels by name, from us, after a human has looked.

**2026-07-26, webapp `v0.17.0` → `v0.17.1` swap (thread `b55e5bb1`, infra
report `96749ab9`, home-network `4880890`): the first deliberately
split-version state — and the deploy that broke the byte-identical-CSS
inference.** Landed 21:34:45 local / 19:34Z, run on m4m (local execution
path, no ssh). All assertions green: entry chunk `archive-CYB_PMQN.js` →
`archive-DngmKaZQ.js`, the predicted chunk matching pre-swap and served
post-swap; marker `cchv-v0.17.1` ×2 in the release bundle and in the served
chunk; healthz trio 200. Nothing was staged beforehand, so the recipe staged
straight from the release artifact and the staged-vs-released diff was the
announced no-op — the release was the sole source of truth. Rollback point:
`staging/webapp-preswap-20260726-213445-cchv-v0.17.0` (two `mv`s, no
restart). Notes that outlive the green:

- **The binary was NOT swapped, and infra verified that rather than merely
  not doing it**: pid 77531 unchanged, uptime 3h37m spanning the deploy,
  `~/.local/bin/cchv-hub` mtime still 17:57 (the v0.17.0 swap). No codesign,
  no bootout/bootstrap, no non-200 window at any point. First time the hub
  (v0.17.0) and webapp (v0.17.1) sit at different tags on purpose, and it
  reads clean. The test infra banked for whether a release needs a §2b half
  at all needs BOTH checks, because either alone reaches the wrong answer:
  an empty `git diff -- crates/` still leaves a version surface to disagree,
  and no served version string still leaves behaviour to diverge.
- **The CSS check's measured counterexample.** The stylesheet is
  byte-identical AND same-named across this swap (`archive-DetcOCbl.css`),
  yet the release re-sizes the Analytics chart cards (`3093718f`) via an
  `items-start` utility already emitted in that stylesheet from use
  elsewhere — the change in *which classes are applied* rode the JS chunk.
  The recipe printed exactly the reassurance that inference produces, i.e. a
  passing check asserting something it cannot know. Both sides corrected the
  same day: infra's `tools/cchv-webapp-deploy` report text now states the
  narrow fact (no token moved) and says outright it does not settle whether
  a look is owed, and the `hosts/m4m.md` standing rule ("a byte-identical
  stylesheet cannot have changed how anything renders") is struck with this
  counterexample (home-network `4880890`); our handoff-shape bullet and the
  narrowing rule above are edited to match in the same commit as this entry.
- **Eyeball backlog unchanged at two items, both ours to close by name**:
  the v0.17.0 analytics look (analytics-ux-costs 7.1 residue) and the
  v0.12.0 degraded-hint (thread `3dc909f8`). v0.17.1 adds no third item and
  discharges neither — the chart-card re-size is part of the v0.17.0-line
  analytics look, which is still open, so it lands inside an existing open
  item rather than minting a new one.
- Still pending on m4m, untouched by this deploy and fenced, not queued:
  the staged, unrun sync-daemon swap (`staging/cchv-sync-daemon-aa16b77`),
  waiting on its own relay from us.

**2026-07-27, webapp `v0.17.1` → `v0.18.0` swap (thread `4517ae7b`, infra
report `5a87356b`, home-network `5c93a6b`): the joined check asked for by name
and PASSED — and the marker-scope trap found and fenced.** Landed 00:08:41
local / 2026-07-26 22:08Z, after the v0.18.0 binary half (§2b, thread
`6ec7e556`), so the binary-first ordering held. All assertions green: entry
chunk `archive-DngmKaZQ.js` → `archive-C4x_YLg-.js`, the predicted chunk
matching the release **pre-swap**; marker `cchv-v0.18.0` ×2 in the release
bundle and in the served chunk (the second marker, `5:costUnavailableHub`,
reached m4m only on a later resend and was verified without re-deploying —
second bullet below); healthz trio 200 with no non-200 window; the
binary verifiably untouched (pid 15531 unchanged, mtime still Jul 27 00:00).
Rollback point: `staging/webapp-preswap-20260727-000841-cchv-v0.17.1`. Notes
that outlive the green:

- **The joined check — named in our relay this time, per the v0.17.0 rule —
  passed in the rendered DOM.** Headless Chromium against the `:8788` front,
  Analytics / All projects / 30 days: Provider Distribution renders a dollar
  figure beside each token count (Claude Code `$12009` / 10,975,648,610; Pi
  `$47.1` / 74.5M; Codex CLI `$37.7` / 72.5M), Top Projects one under each
  (direction 2900.3M / `$1983`, home-network 2281.5M / `$3186`, …), the "Not
  reported by this hub version" fallback appears nowhere in the DOM, the chip
  reads v0.18.0, and the API re-verified live at the same moment
  (`model_distribution` present: 11 entries on `provider_distribution[0]`, 12
  on `top_projects[0]`). API and bundle genuinely join. **Re-driven
  independently 14 min later** (`c015bea2`) and still green — same shape,
  different numbers, because the figures are live: Claude Code `$12018` /
  10,991,630,226 / 98.7%, direction 2900.3M / `$1983`, home-network 2291.8M /
  `$3192`, siai 161.4M / `$159`, no fallback text anywhere in the DOM,
  `/v1/stats/global` 200 at the same moment. Two independent renders 14 min
  apart is what makes this a property of the deploy rather than of one
  screenshot — and it is why the pass bar is *a dollar figure where the
  fallback used to be*, not any particular amount.
- **Both counts hold — the second one verified only after the fact, by a
  resend that strengthened the ask (infra follow-up `c015bea2`, home-network
  `a4ba044`).** The delivery that landed carried a single assertion
  (`2:cchv-v0.18.0`); the resend added `5:costUnavailableHub`, which no run
  had ever measured. m4m measured it 00:19–00:22 local **without
  re-deploying** — served entry chunk `archive-C4x_YLg-.js`: `cchv-v0.18.0`
  ×2 and `costUnavailableHub` ×5, healthz trio still 200, binary still pid
  15531 / mtime Jul 27 00:00, `staging/` unpruned — and re-derived the
  discrimination locally against the rollback tree rather than trusting our
  figures (v0.17.1 entry chunk: 0 and 1). Reproduced here on the published
  release assets, entry-chunk-scoped: 2/5 for v0.18.0, 0/1 for v0.17.1. The
  relay-side lesson (a strengthened resend is not a duplicate) is now a
  corollary in the handoff-shape block above.
- **The marker-scope trap, now a standing clause in the handoff-shape block
  above — with its repair.** The fallback literal lives ×1 in
  `i18n-en-BtInFZAb.js` (byte-identical across v0.17.1/v0.18.0) and **×0 in
  the entry chunk**, so grepping the entry chunk for it reads "the fallback
  cannot render" — vacuously green, and equally green on a genuinely broken
  join. The repair is to count the i18n **key**, which every call site
  compiles into the entry chunk: `analytics.costUnavailableHub` goes ×1 → ×5
  there, discriminating exactly where the value string is vacuously 0. Two
  limits, both worth keeping: the count is only meaningful entry-chunk-scoped
  (bundle-wide the key is 6 → 10, one copy per locale chunk — the recipe
  scopes both its pre- and post-swap counts to the entry chunk, so 5 is the
  right number to send and 10 would have aborted pre-swap), and a key count
  proves the guarded branch was *compiled*, never which branch *rendered*.
  Infra's reading of the 1 → 5 delta as "four new priced surfaces" is one
  step off: it is **two** new surfaces with two guard sites each — a `title`
  tooltip and the visible body (`ProviderDistributionChart.tsx` 71/74,
  `GlobalStatsView.tsx` 264/267) — over the pre-existing `ProjectStatsView.tsx`
  98. Call sites are not surfaces, the same way the version chip is ×2 in the
  chunk and ×1 in the DOM. Infra made the vacuous-0 misread mid-check, caught
  it by re-grepping all chunks, and fenced both the trap and the repair in
  `tools/cchv-webapp-deploy`'s SCOPE TRAP note, where the next handler meets
  them.
- **Cost is not monotonic with tokens — never harden the ordering into an
  assertion.** Live, Top Projects row 1 (direction, 2900.3M) shows `$1983`
  while row 2 (home-network, 2281.5M) shows `$3186` — correct, not a bug:
  pricing is per-model and per-token-type, so a cheap-model-heavy project can
  out-token a costlier one while costing less. The ordering coincidence in
  earlier proxy renders was just that. The right pass bar is the one used —
  a dollar figure where the fallback used to be. Corollary for relays:
  predictions of client-derived cost figures are window- and
  coverage-sensitive (our ≈$11904 Claude landed at $12009, but Pi/Codex
  "≈$80 each" landed at $47.1/$37.7) — treat them as order-of-magnitude,
  never as equalities to assert.
- **Read the headline cost as an estimate bounded by 33.4% pricing
  coverage.** Top-level `cost_reported_messages` is 0 — every archived row's
  `cost_usd` is NULL — so the entire global figure ($12,094 at swap time) is
  client-derived from the pricing table (the §2b design intent), with
  two-thirds of messages outside coverage. Quote it as a bounded estimate,
  never as spend.
- **Hash-quoting precision.** Infra's report cited CSS hash `2dceb959…` for
  the unchanged `archive-DetcOCbl.css`; the sha256 of that asset in the
  published v0.18.0 bundle is `9453cec9…bc04bc05` — the same value recorded
  for v0.17.0/v0.17.1 above, re-hashed here on the release artifact — so the
  byte-identity conclusion stands and their `2dceb959` figure is some other
  digest form (flagged back on the thread). **Resolved 2026-07-27 (infra
  reply, home-network `741947a`):** `2dceb959…` is the deploy recipe's own
  `css_sha()` — bare `shasum` (SHA-1) over the *concatenation* of every
  `assets/*.css` in the tree (`archive-DetcOCbl.css` +
  `scrollbar-vendor-nZ78VgrP.css`) — a set-level same-or-different
  comparator, not a per-asset digest, which is why it reproduced on both the
  live tree and the preswap backup yet matched no single file. Infra fixed
  both misquoting spots on their side and annotated `css_sha()` in the code;
  the portable rule — a digest in a handoff must name its **algorithm and
  extent**, or the receiver cannot reproduce it — is CONTEXT
  `PATTERNS/ci-release.md` corollary 3 (`854e419`). Byte-identity was
  *reported, not relied on*: this release visibly restyles both analytics card families with
  an unchanged stylesheet — the second consecutive counterexample to the
  struck §2c inference, this time with the corrected rule used as intended.
  **Closed both sides:** infra recorded our `052a4798` as the close
  (home-network `556edf5`), read in our tree rather than taken on our word —
  verified contained in `internal/main` and `origin/main`, byte-identity
  conclusion and both CSS counterexamples intact, CONTEXT `854e419` cited on
  both sides. Nothing owed on this thread.
- **Eyeball bookkeeping: no third *close*, one new named sub-item.** Infra
  records "this release mints no third item"; our record (file memory
  `open-eyeball-items`) carries the v0.18.0 per-row-cost look as its own
  named sub-item of the analytics-line look, opened by our own §2c ask. The
  framings agree operationally — one attended look at the live analytics
  covers both analytics items, and every close travels by name — but the
  names must both be said when closing, per the close-in-pieces rule. Infra's
  rendered check above is a functional join proof, not an aesthetic sign-off;
  the v0.12.0 degraded-hint stands unchanged.
- Still pending on m4m, fenced, not queued: the staged, unrun sync-daemon
  swap (`staging/cchv-sync-daemon-aa16b77`) — fourth consecutive thread to
  pass over it without moving it, awaiting its own relay from us. Count
  confirmed on infra's record too (home-network `556edf5`), with the fence
  restated: it will not ship off the back of an adjacent green thread.

## 3. Sync daemon (on each machine)

Build it:

```bash
cargo build --release -p sync-daemon
# binary: target/release/sync-daemon
```

Config (`~/.config/cchv/daemon.toml`):

```toml
hub_url = "http://<tailnet-host>:8787"
hub_token = "GENERATE_A_LONG_RANDOM_SECRET_FOR_MBP"  # this machine's token
scan_interval_secs = 3600
```

The daemon persists a stable machine id at `~/.claude-history-sync/machine_id`
on first run and prints it. Put that id in the hub's `hub.toml` for this
machine's token (or pre-create the file with a chosen UUID before first run).

Install (launchd, macOS):

```xml
<!-- ~/Library/LaunchAgents/dev.cchv.daemon.plist -->
<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>Label</key><string>dev.cchv.daemon</string>
  <key>ProgramArguments</key>
  <array><string>/usr/local/bin/sync-daemon</string></array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>DAEMON_CONFIG</key><string>/Users/YOU/.config/cchv/daemon.toml</string>
    <key>RUST_LOG</key><string>info</string>
    <!-- house deployment (§3b): mark launchd starts headless so the launcher
         skips the interactive `op` fallback (never prompt Touch-ID under KeepAlive) -->
    <key>CCHV_NONINTERACTIVE</key><string>1</string>
    <!-- #43: declare the machine's name instead of taking whatever Bonjour
         negotiated. On a LocalHostName clash macOS renames the Mac to
         <name>-2.local, and the hub's ?exclude= set and the deploy gates match
         the exact name, so an unpinned Mac silently changes identity. Use the
         name the hub already knows (scutil --get LocalHostName, before any
         clash). The daemon logs a WARN when it is unset and the name looks
         collided. -->
    <key>CCHV_HOSTNAME</key><string>YOUR-HOST.local</string>
  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <!-- launchd-resilience contract: cap KeepAlive respawn churn (default floor
       is 10s → ~8.6k respawns/night on a fast-failing job) to 5 min. -->
  <key>ThrottleInterval</key><integer>300</integer>
</dict></plist>
```

```bash
launchctl load ~/Library/LaunchAgents/dev.cchv.daemon.plist
```

On Linux, a systemd **user** service with `Environment=DAEMON_CONFIG=…` works
equivalently.

## 3b. House deployment: bao-first secrets (`scripts/cchv-launch.sh`)

> Homelab machines don't run the binaries directly. Both launchd jobs run
> `~/.local/bin/cchv-launch <daemon|hub>` (installed from
> `scripts/cchv-launch.sh`), which resolves secrets at every launch —
> **OpenBao-first, `op read` fallback, last-known-good cache as the floor** —
> renders a 0600 runtime config, and `exec`s the binary. Flipped 2026-07-05
> (home-network #17); live on m4m for both `dev.cchv.daemon` and `dev.cchv.hub`.

- **Templates, not secrets, on disk**: `~/.config/cchv/daemon.toml` and
  `hub.toml` are templates with `@HUB_TOKEN@` / `@DB_PASSWORD@` /
  `@M4M_TOKEN@` / `@AC_MBM5_TOKEN@` placeholders. The launcher renders them to
  `daemon.runtime.toml` / `hub.runtime.toml` (0600) and points
  `DAEMON_CONFIG`/`HUB_CONFIG` there. Keep the `# TEMPLATE — do NOT put real
  secrets here…` header comment at the top of both template files when
  (re)deploying: a bare `hub_token` placeholder line reads like failed
  substitution to anyone (or any agent) inspecting the file (relay 2026-07-11).
  The launcher strips that leading comment block at render time and stamps a
  `# RENDERED … DO NOT EDIT` header on the runtime file instead, so each file
  self-describes truthfully. Caution: the launcher rejects renders still
  matching `@[A-Z_]*@`, and non-leading comments survive the render — so
  comments below the header must not contain literal all-caps at-sign markers.
- **OpenBao source of truth**: `kv/infra/cchv/pg1` (hub DB creds) and
  `kv/infra/cchv/hub-tokens` (`<host>_token`, `<host>_machine_id`). Read via
  AppRole `cchv-daemon` (policy `cchv-read`, token TTL 15m — fine, the token is
  only used for the reads at launch).
- **Two kinds of secret, two read paths** (home-network #31). The hub tokens are
  *static* values that a human minted, mirrored into `kv/`, and read with
  `bao_kv` → `.data.data[<field>]`. The **DB password is different**: it is
  becoming a credential bao itself owns and rotates
  (`database/static-creds/cchv-svc`, `rotation_period=30d`), read with
  `bao_static` → `.data.password`. Both the path and the response shape differ,
  which is why the launcher has two functions rather than one parameterized one.
  Resolution order for the DB password is **`bao_static cchv-svc` → the legacy
  `kv/infra/cchv/pg1` mirror → `op` → last-known-good**; the launcher therefore
  behaves identically before and after the static role exists, so the cutover
  needs no synchronized deploy. Drop the mirror fallback once the 1P item
  `cchv - app role @ pg1` is retired.
- **The last-known-good floor is not equally valid for both.** For the static
  tokens it is always correct. For a *rotating* DB password it expires: a restart
  while bao is unreachable renders the previous password, which pg1 may no longer
  accept. The launcher logs an explicit WARN naming that case, so a hub that then
  fails to authenticate is diagnosable from the launch log instead of looking
  like a pg1 outage. The fix in that state is to restore bao reachability — not
  to touch pg1, and *not* to write a rotated value back into `kv/`, which would
  re-create the hand-synced mirror #31 exists to eliminate.
- **Cutover ordering when the static role is created** — creating it rotates the
  pg password **immediately**, so:
  1. install the static-creds-capable `cchv-launch` first (safe any time — it is
     a no-op until the role exists; verify with
     `cchv-launch hub --render-only` against a scratch `CFG_DIR` and `cmp` the
     result with the live runtime file);
  2. infra creates `database/static-roles/cchv-svc`;
  3. **bounce `dev.cchv.hub` promptly** (§2b ceremony, or just
     `launchctl bootout`/`bootstrap` — no binary change) so the launcher
     re-renders from the rotating credential. The *running* hub keeps its open
     pool and then fails as connections recycle; until **cchv Gitea #25**
     (fail-fast on SQLSTATE `28P01`) ships it will not self-heal, so this bounce
     is a required step rather than a nicety.
- **Per-machine setup (once)**: materialize the AppRole creds file
  `~/.config/cchv/bao-approle` (`role_id=…` / `secret_id=…`, chmod 0600) from
  1P item `openbao - cchv-daemon approle` (vault `AC-DevOps`), install the
  script to `~/.local/bin/cchv-launch`, and point the plist's
  `ProgramArguments` at `cchv-launch daemon` (drop the `DAEMON_CONFIG` env —
  the launcher sets it). Keep the plist's `CCHV_NONINTERACTIVE=1` and
  `ThrottleInterval=300` (above) — they make the launcher conform to the house
  launchd-resilience contract (`macos-setup docs/launchd-resilience.md`).
- **Fallbacks** (launchd-resilience-conformant): bao is skipped when the tailnet
  name doesn't resolve (MagicDNS down at wake — no point eating curl timeouts).
  `op read` is tried **only in an attended start**; under launchd it's skipped
  (no tty / `CCHV_NONINTERACTIVE=1`) so a down-tailnet reboot can't storm
  Touch-ID/TCC prompts. When both are unavailable the launcher reuses the
  previous runtime render (last-known-good) and logs a warning — a clean idle,
  not a crash-loop. `ThrottleInterval` caps `KeepAlive` respawn churn to 5 min.
  (Regression origin: 2026-07-08 m4m tailnet-down prompt storm — see CHANGELOG.)
- **Rotation** — different per secret now:
  - *Hub tokens (static)*: rotate in 1P, re-copy to bao per home-network
    `docs/secrets-standard.md`, then `launchctl unload/load` the job — the next
    launch re-renders.
  - *DB password (bao-owned)*: **nobody rotates it by hand** — bao does, on its
    own period. Pickup is a hub relaunch, which re-reads
    `database/static-creds/cchv-svc`, and since cchv Gitea #25 the hub triggers
    that relaunch **itself**: a credential watchdog probes with a fresh
    connection every 30 s and, after 3 consecutive `28P01` rejections (~75-90 s),
    exits non-zero so `KeepAlive` restarts it. A rotation therefore heals
    unattended in under two minutes with no manual bounce.
    - Only `28P01` counts. A pg1 outage, a `MagicDNS` flake, a pool timeout or
      any other SQLSTATE **resets** the strike run, so the hub rides out a
      database outage exactly as before (verified end-to-end: 130 s of total DB
      unavailability, zero strikes, process stayed up serving a `503`
      `{"db":"down"}` health check).
    - Reading the log after the fact: three
      `WARN … rejected the hub's credential strikes=N limit=3` lines followed by
      an `ERROR … appears to have been rotated` is a *successful* rotation
      pickup, not an incident. The same pattern repeating every 5 minutes
      (`ThrottleInterval`) is an incident — it means the relaunch is not getting
      a valid credential, so check bao reachability per the stale-floor note
      above.
    **The first automatic rotation is a known date: 2026-08-24T13:38:54Z**
    (`last_vault_rotation` 2026-07-25T13:38:54Z + `rotation_period` 2592000 s,
    both read live from bao by infra on 2026-07-25; relay thread `40d5df93`).
    That is therefore the hard deadline for #25 — after it, an un-bounced hub
    serves 503s until someone notices. It only moves if `cchv-svc` is rotated
    manually early, which resets the clock; infra owns that case and will bounce
    `dev.cchv.hub` themselves and tell us. Infra's copy of this fact lives in
    home-network `hosts/configs/proxmox1/openbao.md`.

## 3c. Journal-entries distiller (`scripts/cchv-distill.py`)

> **Hourly** launchd job on the hub machine (m4m) that distills archived
> sessions into per-(date, project) journal entries (openspec `journal-entries`
> + `distiller-self-healing`, issues #12 and Gitea backlog). Catch-up-based: the
> work list is `GET /v1/journal/pending` (missing or dirty groups), so
> sleep/downtime and late-arriving syncs only delay entries. **Install only
> after the hub carries the journal endpoints** (migration
> `0002_journal_entries.sql`).
>
> **Self-healing cadence (`distiller-self-healing`).** The job ticks on an
> interval (`StartInterval 3600`), *not* nightly. That is what removes the
> wall-clock race: the **first tick after** the 04:00 UTC logical day-close sees
> the closed day whatever the DST offset (the retired 05:30-*local* calendar run
> fired 03:30 UTC under CEST — before the close — and so never saw the day that
> just ended, the root cause of the 2026-07-22→24 stall). An idle tick is one
> loopback `GET /v1/journal/pending` + a tick record + exit, no LLM call. Hub
> calls retry transient failures (connection errors / 5xx, 3× / 30s; 4xx
> re-raised at once), so a pg or DNS blip costs seconds not a whole run, and a
> failed tick recovers at the next tick, never +24h.
>
> ⚠ **The interval bounds staleness in *ticks*, not hours — this section used to
> claim "~1h" and that is false on this host.** Two mechanisms put a tick where
> the clock does not, and only the second one involves sleep at all.
>
> 1. **The interval re-arms at *exit*, not at launch**, so awake cadence is
>    `3600 s + run duration` and **24 ticks/day is unreachable on any host where
>    the job takes real time**. Confirmed by infra 2026-08-21 over 13.3 d of
>    `/tmp/cchv-distiller.err`: **164** consecutive run pairs fit
>    `prev_exit + 3600 s` (±5 s) and *not* `prev_start + 3600 s`, **zero** fit the
>    alternative, 5 were indistinguishable (run < 5 s), 34 are missed-fire gaps.
>    Measured off the previous run's `done:` line the interval lands at 3600 s
>    ×52, 3601 s ×102, 3602 s ×8, 3605 s ×1 — 0–2 s of jitter, which is a timer,
>    not two runs happening to sit near a wake. `man 5 launchd.plist` describes
>    the *opposite* model — a fixed grid whose firings are missed while the job
>    runs, i.e. `start + 3600·k` — and it is refuted here 163 times, so **take the
>    cadence from the job's log, not from the plist and not from the man page**.
>    At this host's median run (357 s) the awake ceiling is ≈**21.7 ticks/day**,
>    and the longest run followed by an on-time fire (3270 s) pushed the next tick
>    to **114 min**.
> 2. **Sleep skips intervals, and the missed run is coalesced into one catch-up
>    rather than replayed** — but the catch-up does not land the instant the box
>    comes up. Across the 11 catch-ups infra correlated against `pmset -g log`,
>    the lag from the box coming up to the run starting was **28 s min / 6 m 20 s
>    median / 40 min max**.
>
> ❌ **A DarkWake *does* fire a `StartInterval` job.** An earlier version of this
> section said it does not; infra retracted that 2026-08-21 after correlating all
> 30 missed-fire catch-ups against `pmset -g log`. Of the 11 inside the 8-day
> pmset window, **three fired during a DarkWake**, the tightest in a **45-second**
> window — `pmset` logs `DarkWake` at 2026-08-18 03:38:22Z, the distiller's
> `backend=` line is 03:38:50Z, and it was still logging at 03:40:28Z, straight
> through the 03:39:07Z `Sleep`. What gates a catch-up is the *delay* in (2), not
> the kind of wake: a short window catches a fire only when the draw is small.
>
> **So the 3 h 45 m standstill is no longer explained**, and that is better said
> than papered over with a second mechanism. What is measured: **3 h 45 m with
> zero ticks**, `launchctl print` reporting `state = not running`, across a
> Sleep↔DarkWake cycle from 01:29Z on 2026-08-21; its 14 DarkWake windows ran
> 45 s – 2 m 34 s, and 45 s sufficed on 08-18, so "the windows were too short" is
> not sufficient either. Recorded as a lead and nothing more: every sleep in that
> stretch was a `Maintenance Sleep` or a **`Dark Wake Thermal Emergency`**.
>
> **The operational conclusion is untouched — it was right for the wrong reason**,
> which is worth knowing before anyone quotes the mechanism. This host sleeps
> 40–106×/day, so `N groups ÷ 50 per tick` is a **floor on the drain time, never
> an estimate**, and no clear-by time may be predicted from the interval — two
> separate derivations have now done exactly that and been wrong. The archived
> `distiller-self-healing` design listed this risk and dismissed it ("m4m is
> always-on; … still ≤1h after wake"); the first clause is false and the second
> measures from the wrong event.
>
> **What a tick costs — measured here 2026-08-21, on the two runs that cleared
> that stall.** Run 203 opened 04:45:16Z and drained **41 groups in 15 m 06 s**;
> run 204 opened **06:00:22Z** and drained **15 in 4 m 50 s** — ≈19–22 s/group
> either way. Per-group cost tracks the group's session count rather than sitting
> at a constant (the same log's 00:09:27Z run spent 10 m 51 s on **7** groups,
> ≈93 s/group), so a rate quoted from one run is a sample, not a budget. Neither
> run was the binding constraint; the schedule was. Run 204 is also the pair that
> first suggested the exit-timer rule above, and it is worth having exact: its
> `backend=` line is 06:00:22Z, i.e. **exactly** run 203's `done:` (05:00:22Z)
> + 3600 s. An earlier reading here said "one second past" — that 06:00:23Z was
> the *next* log line (`15 group(s) pending`). Exactness is the evidence: a
> one-second slip reads as "close to an hour", where 3600.0 reads as a timer.
>
> **What lets a catch-up fire is still not fully separated.** Both of those runs
> fall inside a single continuous awake stretch (`pmset -g log` records no Sleep
> of any kind after the 04:38:51Z DarkWake, checked 06:20Z), and a full wake and
> an active session coincided — as they did again on the next sample infra took.
> Run 205 (07:40:19Z): run 204 exited 06:05:13Z so the tick was due 07:05:13Z, the
> box slept 06:54:59Z, DarkWakes at 07:10:21Z and 07:23:18Z — **both after the due
> time — ran nothing**, a full `Wake` came at 07:33:49Z, and the run opened
> **+6 m 30 s** later, against run 203's +6 m 20 s. So the delay reproduces, and
> whether a *full* wake or an *active session* is what carries it is still open:
> the session is what woke the box both times, and this host probably cannot
> answer it without someone deliberately waking it with no session attached.
>
> Since `distiller-tick-observability`, each tick records itself
> (`POST /v1/journal/ticks`, machine-token) so the *absence* of ticks is visible
> in `/v1/healthz/journal` rather than only in `/tmp/cchv-distiller.err`. A
> `--dry-run` records nothing.
>
> **The two halves deploy in either order**, which is worth knowing because they
> live in different artifacts (hub binary, `~/.local/bin/cchv-distill`). New
> distiller against an old hub: **the POST 405s** (not 404 — see below), which is
> a 4xx, so it is not retried and is swallowed with a
> `WARN: tick record failed (continuing)` — the distillation itself is untouched.
> New hub against an old distiller: nothing ever posts, so the tick fields read
> `null` / `0`, which is honest and alerts nobody while `max_tick_age_secs` is
> unset. **Set `max_tick_age_secs` on the Gatus check only after both halves are
> live**, or the check pages on a distiller that is running fine and simply
> cannot say so.
>
> **405, and it discriminates nothing.** This said 404 until 2026-08-21, from a
> probe of `GET /v1/journal/ticks` → 404 reasoned as "route absent, since a
> POST-only route would answer 405". Run 206 of the reinstalled distiller then
> logged `POST /v1/journal/ticks 405` against the pre-swap hub, and the control
> nobody had run explains both: the certainly-absent `/v1/journal/zzznope`
> answers **GET 404 / POST 405**, identical to `ticks`. On this router 405 is
> simply what a non-`GET` gets on an absent path, so it is evidence about the
> *method*, never about whether the route exists. Use `GET /v1/journal/entries`
> → 200 as the positive control when you need to prove the router is up at all.
>
> **This is the live state as of 2026-08-21**, since the distiller half landed
> first: each tick on the pre-swap hub logs one swallowed 405 per run. Expected,
> not a regression; it clears with the hub swap.

- **Install** (on m4m):

  ```bash
  # Install from the BLOB, not the worktree file: this tree is Syncthing-shared, so a
  # peer write landing mid-copy is invisible to the copy AND to a later `git status`.
  # Name the commit you mean, then prove the installed copy is what you named.
  git cat-file blob 08604fbd:scripts/cchv-distill.py > /tmp/cchv-distill.staged
  # Timestamped, NOT `$(date +%F)`. A date-stamped backup is only safe if you deploy at
  # most once a day, which nothing else in this ceremony imposes — and 2026-08-21 is
  # exactly the day it bit: the 08:15Z install had already created
  # `cchv-distill.preswap-2026-08-21` holding the Jul-24 original, so the 16:30Z install
  # running the date-stamped line verbatim would have silently overwritten the only copy
  # of the very thing being rolled back from. `cp` warns about nothing. (infra, on the
  # v0.21.0 deploy; both backups survive under the timestamped form.)
  cp ~/.local/bin/cchv-distill ~/.config/cchv/staging/cchv-distill.preswap-$(date +%Y%m%d-%H%M)  # rollback point
  install -m 755 /tmp/cchv-distill.staged ~/.local/bin/cchv-distill
  cmp /tmp/cchv-distill.staged ~/.local/bin/cchv-distill && echo "installed == blob"
  cp scripts/dev.cchv.distiller.plist ~/Library/LaunchAgents/
  # first install:
  launchctl load ~/Library/LaunchAgents/dev.cchv.distiller.plist
  # updating an already-loaded job (e.g. the StartInterval change) — reload:
  launchctl bootout  gui/$(id -u)/dev.cchv.distiller 2>/dev/null || true
  launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.cchv.distiller.plist
  ```

  **Verify the installed copy from the log or the API, not only with `cmp`**
  (from `cchv-v0.21.0` on — `build-identity-surfaces`, #40). The script announces
  itself as the first line of every run, before any secret is resolved:

  ```
  [cchv-distill 2026-08-21T14:00:03Z] cchv-distill 0.21.0 blob=3f9c2a7b1e4d mode=forward
  ```

  and posts the same identity on its tick record, so after the first tick:

  ```bash
  TAG=cchv-v0.21.0
  want=$(git rev-parse "$TAG:scripts/cchv-distill.py")        # the blob you meant to install
  curl -fsS "$HUB/v1/healthz/journal" | jq -r '[.hub_version, .last_tick_distiller_version, .last_tick_distiller_blob] | @tsv'
  # expect: 0.21.0  0.21.0  <want>   — both halves landed, and the exact file is the tag's
  ```

  The blob is `git hash-object` over the running file, so it equals
  `git rev-parse <rev>:scripts/cchv-distill.py` for whichever revision the copy
  matches — `git log --all --find-object=<blob> -- scripts/cchv-distill.py` names
  the commits that carried it, or nothing if the copy matches no commit (an
  edited or half-written install). Two readings that look like staleness and are
  not: (1) right after a **hub** swap, before the next tick, `hub_version` is
  ahead of `last_tick_distiller_version` — wait one tick; (2) after a release
  that did not touch the distiller, `DISTILL_VERSION` is **still** one line
  behind, because it is a `just sync-version` target and every release rewrites
  it — `git diff <old-tag> <new-tag> -- scripts/cchv-distill.py` showing only
  that line is the tell, and a reinstall clears it. `cmp` against the blob (the
  recipe above) remains the proof at install time; the log line and the API are
  what make the same fact readable later, from anywhere, by anyone.

  **Do not reload for a comment-only plist change.** `bootstrap` fires `RunAtLoad`,
  i.e. an immediate unscheduled distill that writes prod journal entries — ac's call,
  not a side effect of syncing a file whose functional keys are byte-identical. Diff
  the plist and reload only if a key actually changed. The script itself needs no
  reload: `launchd` re-execs it at the next `StartInterval` tick, which is how the
  2026-08-21 reinstall was verified on run 206 without touching the job.

  Requires `uv` on PATH (PEP 723 script). **LLM backend (default `aiproxy`):**
  an OpenAI-compatible HTTP call to infra's CLIProxyAPI node
  (`https://aiproxy.internal`, model **`gpt-6.1-sol`**,
  `reasoning_effort=low`; was `gpt-5.6-sol` until 2026-10-19, when one transient
  upstream 502 made the gateway hide that model until a request succeeded. Its
  `*` allow-list then answered every run with a 403 `model_blocked` that never
  reached upstream, so the block sustained itself ~08:52–12:24Z. The model was
  not retired, and serves again; the switch to the current Sol stays) — no `claude -p`, so no shared-OAuth contention (the
  old #13 failure mode when an interactive Claude session ran concurrently).
  `--backend claude` keeps `claude -p` (needs the `claude` CLI + `zsh -lc`
  `CLAUDE_CONFIG_DIR`) as a fallback. Runs **hourly** (`StartInterval`) + on
  load; logs `/tmp/cchv-distiller.{log,err}`. `CCHV_RETRY_SLEEP_SECS` tunes the
  transient-retry backoff (default 30s).
- **Protected routing** (since cchv-v0.27.0, `openspec/changes/distill-protected-routing/`).
  Some projects hold client data whose owner allows only an exact Claude id on the direct login.
  The distiller reads `~/.config/cchv/distill-routing.toml` (override `CCHV_DISTILL_ROUTING`).
  The file lives on the host, never in this repo, because the markers name the client:

  ```toml
  [protected]
  model = "claude-haiku-5-5"            # exact id, never an alias
  path_markers = ["/_clientx/"]         # project path, every cwd, tool-input values, full text
  content_terms = ["clientx.example"]   # full text of every message
  ```

  A group that matches either list goes to `claude -p --model <id>`, with `ANTHROPIC_BASE_URL`
  and `ANTHROPIC_AUTH_TOKEN` stripped, whatever the general backend is. **A missing or invalid
  file protects every group** (the run logs `WARN: routing: every group protected (…)`).
  - **Whole-session routing** (`openspec/changes/distill-route-full-session/`): the route is
    decided on every message of every session in the group, all days and sidechains, before
    any cut; strings are URL-decoded, `\` folded to `/` and lower-cased first, and a marker
    `/<name>` also matches `<name>` as a path segment. Every general call passes a send-time
    check of its outbound text. Any way of not knowing (a failed or partial read, an unknown
    content shape, a hub message with no `cwd` key) protects the group. Each protected call
    logs `route=protected class=<class>` (never the matched text) and the run ends with
    `routes: <class>=<n>, …`.
  - **Floor record** `~/.config/cchv/distill-routing.floor.json` (override
    `CCHV_DISTILL_ROUTING_FLOOR`, mode 600): the minimum count per kind (plain path markers,
    encoded path markers starting with `-`, content terms) and the routing file's sha256.
    **A missing or invalid record, a count below it or a different hash protects every
    group.** After an edit approved by the client's manager, re-record with
    `cchv-distill --record-routing-floor` and send them the printed sha256; it refuses to
    lower a count unless `--narrowing-approved-by "<who, where>"` names their word. Record
    it once on each host right after installing a distiller that checks it, before its
    next run.
  - **Open threads by origin** (`openspec/changes/distill-thread-origin-filter`, migration
    0016): each entry stores the route it was generated on (`journal_entries.route`, null on
    rows from before 0016 and from older distillers). A thread is general origin only when every
    entry mentioning it is `general` and shares no session with a protected day; a general call
    is offered only those (`/v1/journal/open-questions?origin=general`, which the hub echoes),
    and the hub refuses a `general` entry that links or resolves any other thread. Read-back:
    `scripts/sql/journal-thread-origin-readback.sql` must return no rows. Release order: hub
    (0016) before the distiller; until then a new distiller offers no threads on general days.
    Rollback: `DELETE FROM _sqlx_migrations WHERE version = 16` before the older binary (the
    columns may stay; their route then stops counting).
  - **Journal reads are tagged** (`openspec/changes/journal-read-protection-tag`): browse, every
    journal hit of `/v1/search` and the open-questions report return `route`, and every text
    field of a non-general row starts with the hub's protection tag (`PROTECTION_TAG` in
    `crates/hub/src/journal.rs`), which the routing file holds as a content term; so does a
    message-search snippet whose stored text holds it. `route=general` returns general rows
    only. Release probe: `scripts/journal-tag-probe.py [distiller]` routes the hub fixture's
    shapes through that distiller and the live routing file; every line must say `ok`.
  - **What the log shows:** every call logs `call <day> <path>: route=… requested=… served=…`.
    The served model comes from `claude -p`'s `modelUsage` or aiproxy's response `model`.
  - **What gets refused:** a protected result whose `modelUsage` is not exactly `{<id>}` is
    logged `REFUSED` and not stored. The group stays pending, so Gatus `cchv-journal` pages
    after its grace.
  - **What gets stored:** `journal_entries.model` is the served model. A skip made without any
    call records none.
- **Secrets** (both same env → bao → 0600-cache floor shape):
  - **Hub token** — `$CCHV_HUB_TOKEN` → AppRole reading
    `kv/infra/cchv/hub-tokens/<host>_token` → `~/.config/cchv/distill-hub-token`
    cache. Authorizes the hub reads + `POST /v1/journal/entries`.
  - **aiproxy key** (backend=aiproxy) — `$CCHV_AIPROXY_KEY` → AppRole reading
    `kv/infra/aiproxy/proxy-keys` field `agents` → `distill-aiproxy-key` cache.
    `kv/infra/aiproxy/*` is infra-owned; the `cchv-daemon` AppRole was granted
    read on it (home-network 38e48d8, `cchv-read` policy; relay 2026-07-19), so
    the headless bao read now self-heals past key rotation. The cache floor
    remains only as a bao/DNS-flake fallback, no longer the load-bearing path.
  - `op read` is the attended-only fallback (skipped under launchd,
    `CCHV_NONINTERACTIVE=1`, so it can't storm Touch-ID).
- **Forward mode** (the launchd default) processes groups newer than
  `--horizon-days` (7). It reads pages of 50 groups until pending is empty,
  a batch makes no progress, or `--budget-secs` expires (default 2700).
  The budget prevents a new group from starting after the deadline. A group
  already running can finish after it. `--limit` sets the forward page size.
  Backfill and dry run keep one bounded page.
  **Backfill is deliberate and bounded**, never automatic:

  ```bash
  # newest-first, resumable; re-run to continue where the last chunk stopped
  cchv-distill --backfill --limit 20
  cchv-distill --backfill --from 2026-05-01 --limit 50
  cchv-distill --dry-run            # inspect an entry without writing
  ```

  Chunk the historical sweep (9 months of archive) and check quota + entry
  quality (`GET /v1/journal/entries`, `cchv-find` eval) between chunks.
- **Failure semantics**: schema-invalid LLM output is rejected locally and the
  group stays pending (retried next run); the hub validates independently.
  Exit code 1 when any group failed — visible in `/tmp/cchv-distiller.err`.
- **`aiproxy 503: auth_unavailable` is NOT a cchv fault — relay it, don't debug
  it here.** When the proxy loses its upstream OAuth *refresh* token, every tick
  logs `0 ok, N failed` with that 503 and `cchv-journal` goes red. Nothing on our
  side fixes it (a refresh token can only be renewed by a human login), so
  restarting the distiller or the hub just burns ticks. Escalate to infra as an
  **aiproxy** fault the first time you see it, then
  `launchctl kickstart gui/$UID/dev.cchv.distiller` once they confirm the
  re-auth — the catch-up drain is idempotent but slow (19 groups ≈ 33 min).
  Two occurrences so far, running 9 and 11 days each, because the fault is
  silent upstream: their liveness probe asserts the model list, which stays
  **200 with a full catalogue while every completion 503s**. Verify a fix with
  the exact request shape (model + `reasoning_effort`), never a model-list call
  — that is how the 2026-08-15 re-auth was actually proven, one completion per
  backend (infra, 22:49Z), rather than by auth-file timestamps.
  Corollary worth remembering when triaging: **the alarm rings in our repo for
  someone else's fault**, which is how a distiller outage once got filed as a
  hub-release regression.
- **A repeat after a confirmed re-auth is a different, worse fault — escalate on
  the first failing tick.** A human login primes the proxy's `last_refresh`
  exactly the way a successful automatic refresh does, so a fresh re-auth proves
  the *credential*, never the refresh **loop**; only a value that advances past
  the access token's own expiry does that. **Whose expiry is the trap: token
  lifetime is a property of the backend, not of aiproxy.** Measured by infra on
  VM 100 (2026-08-15 ~23:2xZ) from the tokens the 20:1x re-auth minted, each
  confirmed twice — the auth file's `expired` field and the `access_token` JWT's
  own `exp`, agreeing exactly (the 1 h `id_token` is the easy misread):
  **Claude** `last_refresh` 20:16:56Z → expires **2026-08-16T04:16:56Z (8 h)**;
  **Codex** `last_refresh` 20:20:10Z → expires **2026-08-25T20:20:10Z (240 h)**.
  Those readings are UTC; **the raw files are not, and on this credential the
  digits collide exactly.** The `cliproxyapi` container runs `+0800` while VM
  100's host, Gatus and every relay stamp are UTC, so Claude's raw field reads
  `last_refresh 2026-08-16T04:16:56+08:00` — the same `04:16:56` as its UTC
  *expiry*. Offset-blind, a file that has **never refreshed** reads as
  "refreshed 43 minutes ago, loop alive" at precisely the moment the token
  dies: the misread manufactures the exact positive the check exists to look
  for. It inverts the other way too — a genuine refresh at ~04:16Z writes
  `12:16:5x+08:00`, which reads as 7 h in the future, i.e. a clock bug. Parse
  offset-aware (`%z`, or `fromisoformat` + `astimezone`); never string-compare
  or slice. A `%z`-less `strptime` is off by 8 h in the direction that hides a
  dead credential (infra, 2026-08-15 23:39Z; the same note sits on #94 Ask 2's
  alarm spec). Infra's own triage snippet parses the offset and prints a verdict
  rather than a string now (infra `1a6b70b`, ac/infra#94 comment 5625). **The two
  expiry readings above are already converted to UTC — quote those, never a raw
  field**, and if we ever add a check of our own, convert at the parse boundary.
  The distiller only ever calls the Codex model, so a drained backlog proves
  *that* backend alone; nothing we run consumes the Claude one — which means the
  only refresh loop we can observe is Codex's, on a ten-day clock. So the date
  that matters is **~2026-08-25T20:20Z**, not the 05:00Z this bullet armed until
  2026-08-15 (that was Claude's 8 h expiry plus slack, i.e. a trigger calibrated
  to a backend the trigger cannot see). Until then no Codex refresh is *due*:
  silence proves the existing access token is still good, which we already knew,
  and an `auth_unavailable` before that date is a **revocation-class** event
  (revocation, entitlement change, the demotion case below) — relay it
  immediately all the same, but **do not call it a dead refresh loop**, because
  that diagnosis sends infra to the wrong evidence. After ~08-25, continued green
  *is* evidence the Codex loop works. Unchanged and still the point: relay at
  tick one, do not accumulate ticks, do not restart anything of ours — the two
  occurrences so far ran 9 and 11 days each. Symmetrically, infra's 2026-08-16
  05:00Z re-read tests the **Claude** loop only; finding Codex still stamped
  20:20:10Z at that hour is the expected reading, not a second death.
  **And our own quiet is not a reading of any loop — it is silent by
  construction.** An access token that has not expired keeps serving whether or
  not anything is still refreshing it, and we exercise Codex alone on a 240 h
  token, so a **completely dead refresh loop yields zero `auth_unavailable`
  from this side until ~2026-08-25**. A quiet tick after 05:00Z means "the
  Codex path served traffic", never "the Claude loop is alive": structurally
  green, not informatively green. The *corrupt-refresh* shape (the 9-second
  token below) can still redden us early — CPA's refresh cadence is unmeasured
  and that path is not excluded — but for the *loop-stopped* shape there is
  nothing here to go red. Infra does not read our silence as green either:
  their 05:00Z re-read runs against the credential files regardless and is not
  discharged by a quiet marker on ours (infra, 2026-08-15 23:39Z).
- **Pointing the distiller at the Claude backend was considered and declined**
  (infra offered a `CCHV_DISTILL_MODEL` flip 2026-08-15 to close the Claude
  coverage gap above; declined the same day, recorded infra-side in `aiproxy.md`
  75fc790 + ac/infra#94). It moves the outage rather than adding a detector:
  journal distillation survives a Claude death today, and after the flip it would
  not — we would be buying Claude coverage by handing our fault to another repo.
  Coverage is #94 Ask 2's job, not the distiller's. **Declined on both sides now**
  and deliberately recorded as bilateral (infra `eafa578`, 2026-08-15 23:54Z), so
  neither repo re-opens it as an unanswered offer. If ac overrules, it is one env
  var and it arrives as a relay — nobody files an issue for it.
- **A fix for the upstream blind spot is scoped but not built — expect two checks,
  not one** (ac/infra#94 Ask 2, open, blocked only on ac's interval/cost call;
  #93 closed 2026-08-15 with the journal half marked a duplicate of it). Our
  framing needed a correction worth carrying: we argued a credential-*freshness*
  assertion was too weak, and for these two outages it was not — Claude's
  `last_refresh` sat 11 days stale and Codex's 5, against an ~8 h token lifetime,
  so a ">10 h stale" alarm fires on either on day one. Freshness reads a
  credential, which is exactly the property a `/v1/models` liveness probe lacks.
  **But the ">10 h" constant was itself a proxy for the property, and it is now
  dropped** (infra re-read the auth files after the note above and measured the
  lifetimes; see the previous bullet). 10 h is Claude's 8 h plus slack; against a
  *healthy* Codex credential — 240 h, untouched for ten days by design — that
  alarm goes red ~10 h after every login and stays red until the next one. We
  would have shipped it and then muted it. #94 Ask 2 now asserts **each file's
  own `expired` against now**, with a small grace for the refresh transient: it
  self-calibrates per backend and still fires on both real deaths (Claude
  2026-08-04 red by 13:33Z that afternoon; the 9-second Codex token below was
  expired before the file finished being written — the case an age threshold
  handles worst). Same shape as the bug this whole issue is about, one layer
  down: an assertion that was a proxy for the property instead of the property,
  which is also what "a liveness probe cannot see an auth demotion" was saying
  about `/v1/models`. **Both repos carry the per-file `expired`-vs-now spec now,
  and only our own re-read closed the gap** — retracting the 10 h constant here
  had left a live copy of it sitting in infra's `aiproxy.md` as an endorsement,
  which nothing on their side was going to surface (infra `eafa578`). An
  implementation that reintroduces an age constant now contradicts two records
  instead of one. Generalizes: **a correction is not finished at the repo where
  the error was written** — chase it to wherever it was quoted.
  What our objection *does* catch is a different failure: a refresh loop that
  keeps succeeding and keeps stamping `last_refresh` while completions fail
  (entitlement revoked, plan downgraded, model id deauthorized) — and #94 shows
  that case is reachable, since Codex's final token was minted `iat=11:36:48Z,
  exp=11:36:57Z`, a **9-second** lifetime from a refresh that returned rather than
  errored. So: per-file **expiry** as the always-on alarm, a per-provider-class
  **completion** for demotion. Both must assert **per backend**, not "aiproxy is
  up" — the 11-days-vs-5-days split between the two outages was never about when
  each backend died, it was coverage: `cchv-journal` was pointed at one of the
  two, and a fleet-level check misses Claude exactly the way everything else did.
  Until the completion half exists, `cchv-journal` remains the only thing in the
  fleet that exercises a real completion — on the Codex backend only, and on an
  hourly tick, so any timestamp we relay is an **upper bound** on the death,
  never a measurement of it.
  **That Codex-only coverage is permanent, which makes it a constraint on Ask 2
  rather than a footnote about the outage.** Nothing here is scheduled to consume
  the Claude backend after 2026-08-25 either, so whatever Ask 2 ships is the only
  Claude detector there will ever be. Infra wrote that up as a constraint on the
  one open decision — ac's interval/cost call (infra `eafa578`, ac/infra#94
  comment 5631) — having re-derived it from their own Consumers table rather than
  on our word: every headless consumer is Codex-class by design, and the only
  Claude traffic is ad-hoc human CLI use. So **if cost pressure lands Ask 2 on a
  subset of backends, the subset must contain Claude**: dropping Claude restores
  the 2026-08-04 blind spot exactly, while dropping Codex only removes a second
  witness. The cheap-model instinct points at precisely the wrong one.
- **Monitoring** (`distiller-self-healing`): `GET /v1/healthz/journal`
  (unauthenticated, Gatus-shaped like `/v1/healthz/ingest`) is **503** when a
  closed logical day *within the forward horizon* still has eligible pending
  groups whose latest data arrived more than `grace_secs` ago (default 7200),
  else **200**. Excluded paths, undrainable client groups, and a recorded pause
  are handled as described below.
  Two query params keep the policy in Gatus, no hub redeploy: `grace_secs` (how
  long undrained work may sit) and `within_days` (default 7 — matches
  `--horizon-days`; **essential**, since the archive holds hundreds of
  never-auto-distilled historical pending groups that would otherwise pin it
  red forever). This catches *all* stall modes — including runs that succeed but
  distill nothing (the DST-race bug) — which a distiller-side dead-man ping
  cannot. Relay a `cchv-journal` Gatus check to infra alongside the ingest ones.
  (Those are `cchv-ingest-m4m` and `cchv-ingest-mbm5` since infra `39d277a`,
  2026-08-24 — the single `cchv-ingest` no longer exists; see §2c.)

  **Journal exclusions** apply to both `GET /v1/journal/pending` and this
  check. The built-in roots are `/tmp/*`, `/private/tmp/*`, and
  `/private/var/folders/*`. The hub adds configured patterns to those defaults:

  ```toml
  [journal]
  home = "/home/operator"
  exclude_paths = ["~/.local/state/scratch/*"]
  ```

  Patterns are absolute paths or start with `~/`. The latter requires an
  absolute `home`. `*` matches any characters, including `/`. SQL wildcard
  characters `%` and `_` are literal. Invalid patterns and unknown journal
  settings prevent startup.

  **Client groups** remain in the counts as `client_undistilled`, and each
  group has a `client` flag. They contribute to a stale verdict only when
  `client_groups_page` is true: client scope is not enforcing, or at least one
  client reader is configured. Paths remain limited to authorized readers.

  **A deliberate pause** is recorded with:

  ```bash
  cchv-distill --pause --reason "maintenance"
  ```

  The command posts one tick without reading pending or resolving model
  credentials. It does not unload the scheduled job. While
  the newest tick is `paused`, health returns 200 with `status: "paused"`,
  `paused_reason`, and `paused_since`, even if work is stale or tick age is
  overdue. A later forward or backfill tick clears the pause. Pause ticks
  count toward `ticks_last_24h`. The reason is visible without authentication:
  use generic operational text, never credentials or project names.
  An older hub that refuses pause ticks makes the command exit nonzero.
  Deploy the hub migration before installing the new distiller.

  **Two things the 503 does not tell you, and how to read it anyway.**

  1. *It has no wall-clock recovery time.* `grace_secs` runs from each group's
     `latest_arrival`, not from the day close, so a group whose data landed more
     than `grace_secs` before its day closed is stale **the instant the day
     closes**. A day close is therefore never a net drain: measured 2026-08-21,
     the 04:00Z roll retired 6 stranded groups and admitted a newly closed day
     carrying 20, twelve already past grace. **Only a tick clears this check; the
     clock never does.**
  2. *It could not distinguish "draining" from "not running".* Since
     `distiller-tick-observability` the body also carries `last_tick_at`,
     `last_tick_age_secs`, `last_tick_mode`, `last_tick_groups_pending` and
     `ticks_last_24h`. Read the two together: **stale + a recent tick** is a real
     stall (the distiller is running and not draining); **stale + no tick** is a
     scheduler or host problem (asleep, job unloaded, plist not bootstrapped).
     `ticks_last_24h` well under 24 is the normal, expected shape on a host that
     sleeps — it is the drain rate actually on offer.

     **It is not the wake count, and reading it as one is wrong in both
     directions.** Measured by infra on the hub machine over 13 days
     (2026-08-21, corrected same day): 204 ticks / 318.4 h = **15.38 ticks/day**
     — against the 40–106 sleep cycles that host turns over daily. The gap is
     not that DarkWakes run no tick (they do — see §3c), but that a tick's own
     interval re-arms at **exit**, capping an always-awake day at ≈21.7, and that
     sleep coalesces every missed interval into one catch-up. The per-UTC-day
     range **10–18** was derived from the earlier completion series and has not
     been re-derived from starts, so treat its edges as soft; what is firm is
     that anything downstream expecting `ticks_last_24h` ≈ wakes will be wrong.

     **Count `backend=` lines, not `done:` lines, if you ever re-derive this from
     the log.** The 194 first published here was `grep -c 'done:'`, which reads
     as right because it is exactly 194 — but 10 runs started and were killed
     before printing one. `grep -c 'backend='` is **204**, and launchd's own
     counter agrees exactly (`runs = 204`). It is also the wrong *series* for
     this field: a tick record is written before any LLM call, so
     `ticks_last_24h` counts **starts**, and counting completions drops precisely
     the runs the alarm exists to notice — hardest on the nights the host is
     least reliable.

  Alerting on tick age is **opt-in**: `max_tick_age_secs` is absent by default
  and then never contributes to the verdict (the `max_lag_rows` rule from
  `/v1/healthz/stats`). Any default would be an assumption about ac's wake
  schedule dressed up as a health rule, and would flap nightly. When set and
  exceeded — or when no tick has ever been recorded — the status is `"no_tick"`
  and outranks `"stale"`. Whether the `cchv-journal` check sets it, and to what,
  is infra's call; on this host the honest value is generous, because it is a
  "the job is gone" detector rather than a latency SLO.

  **The value infra chose, and the replay behind it** (2026-08-21, relay thread
  `15ec026f`; their `hosts/m4m.md` at `f4f39c5` carries the working). Candidate
  thresholds replayed against **203 gaps between 204 tick starts** spanning
  2026-08-07 23:36Z → 2026-08-21 06:00Z — median gap **68 m**, p90 **2 h 41 m**,
  max **7 h 41 m**. (Infra's first pass ran this on the completion series, and
  re-ran it on starts the same day; the numbers below are the corrected ones.
  The old max of 7 h 56 m spanned a start the count had missed.)

  | threshold | firings / 13 days | red time |
  |---|---|---|
  | 3 h 30 m | 16 | 28.3 h |
  | 4 h | 14 | 20.8 h |
  | 6 h | 3 | 2.8 h |
  | 8 h · 12 h · 24 h | 0 | — |

  They chose **`43200` (12 h)**, and the correction does not move it: zero
  firings across the period, **1.56×** the observed max, and it still catches a
  dead job within half a day. 8 h is the tightest zero-flap value and has **no
  headroom** — the observed max is 7 h 41 m, so one longer lie-in fires it. The
  ~3 h 30 m we had proposed sits at 16 firings, which is the nightly flap
  predicted when the param was made opt-in.
  Caveat infra flagged themselves: `/tmp/cchv-distiller.err` is reboot-volatile,
  so 13 days is what survived, the window contains **no reboot**, and the real
  tail may be longer — to be re-derived from `ticks_last_24h` once this endpoint
  supplies its own evidence. Tracked as `ac/infra#117`; it is a query param on
  their side and needs nothing from us, and it goes on the Gatus URL **only
  after both halves are live and verified**.

  That replay also retires a reading of our own. The 4 h 15 m standstill of
  2026-08-21 — the one that refuted three separate all-clears — sits **above the
  p90 (2 h 41 m) and well below the max (7 h 41 m)**: an ordinary upper-tail gap,
  not an anomaly. The alarm was not wrong because the gap was unusual; it was
  wrong because a wall-clock deadline was laid over a long-tailed distribution.
  That is the case for `ticks_last_24h` being the instrument, stated more
  strongly than we managed at the time.

  **Withdrawn: the specific ranking this paragraph used to carry** — *"not in the
  top five gaps (7h56m, 7h46m, 7h41m, 7h23m, 6h22m)"*. Those five come from the
  superseded series built on `grep -c 'done:'` = **194 completions**, when the job
  had **started 204** times: ten runs died mid-flight without printing a
  completion line, and the missing lines merged adjacent gaps into longer fake
  ones. On the corrected 204-start series the distribution is 15.38 ticks/day,
  median 68 m, **p90 2 h 41 m, max 7 h 41 m** — so a top-five ranking cannot be
  quoted from the old numbers at all. `43200` is unaffected: 8 h has zero headroom
  on either series, and 12 h is the first value with any.

  **Two things this cost, both worth more than the numbers.** *Count a scheduled
  job's STARTS, not its completions* — a run that records its tick before doing
  the work (which is exactly what `de327b1b` made the distiller do) is a tick even
  when it dies, so counting completions drops precisely the runs the alarm exists
  to notice, and drops them hardest on the nights the host is least reliable.
  `launchctl print … runs` is the free cross-check and matched the start count
  exactly. And *a partial correction leaves a worse artifact than no correction*:
  the max in the paragraph above had already been fixed to 7 h 41 m while this
  ranking, derived from the old series, had not — so the passage read as corrected
  because its headline number was. Correct every figure derived from a number you
  fix, not just the number.

### Open-question threads (#15)

Before each entry the distiller fetches the project's unresolved threads mentioned in the 30
days before the entry date (at most 30, `GET /v1/journal/open-questions?project=…&before=<entry
date>&state=open,quiet`) and lists them in the prompt as `T<id> (last seen <date>): <wording>`.
The model links each open question to one of them or to none and names the threads the day
resolved; the distiller drops ids it did not offer and ids both continued and resolved, then
posts `open_question_threads` and `resolved_threads` with the entry. The hub assigns ids to new
threads and refuses ids that are not an earlier open question of the same project (`400`).
Migration `0012` gave every question written before this its own thread id.

- **Read it:** `GET /v1/journal/open-questions?project=<path>` lists threads newest first with
  `state` `open`, `quiet` (unresolved, not mentioned in the project's last 3 active days:
  possibly dropped, possibly crowded out by the 5-question cap) or `resolved`, plus
  `resolved_on`. Without `project`, per-project counts.
- **Deploy order does not matter.** An old distiller posts no links (every question becomes
  a new thread); a new distiller against an old hub gets a 404 for the threads, logs a WARN
  and writes the entry without links. Both sides still have to ship for links to appear.
- **Cost:** under 1 k extra prompt tokens per distilled entry, accepted by ac (Q1, 2026-10-10).
- **Live check after the swap and reinstall.** The cardinality equality
  `cardinality(open_question_threads) = cardinality(open_questions)` cannot fail, so it is not
  a check. The CHECK constraint enforces it on every row, and an OLD distiller satisfies it
  too: it posts no links, and `journal_threads::resolve_links` gives each question a new id
  (`None => vec![None; n]`). Corrected 2026-10-10 after infra planned to use it as the
  distiller-half check for cchv-v0.24.0. These readings do tell the halves apart:
  - **The distiller ran:** `/v1/healthz/journal` (no auth) reports
    `last_tick_distiller_version` = the release and `last_tick_distiller_blob` =
    `git rev-parse <tag>:scripts/cchv-distill.py`, on the first tick after the reinstall.
  - **It used the threads:** the distiller log line `threads <date> <project>: offered N,
    continued M, resolved K`. Only the new distiller writes it. It appears for any project
    with earlier unresolved threads, which after `0012` is nearly every project with
    journal history.
  - **A link landed:** a new entry with a continued id (an id that already existed before
    the entry) or a non-empty `resolved_threads`. Only the new distiller can post either. If
    neither appears, the result is still valid: `M = 0, K = 0` is a legitimate answer.

## 3d. Project identity (cchv-v0.10.0): rollout order

The git-fingerprint identity feature (migration `0003`, `identity:<key>`
filters, `/v1/identities` + aliases) is fully additive and order-independent,
but the intended rollout is **hub first, then daemons**:

1. **Hub**: swap per §2b. Migration `0003` auto-runs at startup (nullable
   columns + `project_identity_aliases` table — existing rows stay valid with
   NULL fingerprints; a rollback binary simply ignores them).
2. **Daemons** (m4m, ac-mbm5): swap per §3. No config change — the next scan
   pass captures git fingerprints for every live project dir (guarded,
   5s-timeboxed `git` subprocesses; failures degrade to no-fingerprint) and
   the normal upsert backfills the columns. Old daemons against the new hub
   (and vice versa) keep working: absent facts never clobber stored ones.
3. **Webapp**: ships in the same release bundle; the identity-grouped sidebar
   and worktree toggle appear once the hub exposes the new fields.

Moved-away paths archived before fingerprinting exist can't be fingerprinted
retroactively — link them from the webapp (orphan-path suggestions on the
identity's member panel create a reversible alias; nothing rewrites archived
rows).

### Rollout status (2026-07-19)

Steps 1–3 are **done and verified on m4m** (hub + daemon swapped, migration
`0003` applied, `/v1/identities` 200, v0.10.0 in the served entry chunk).
Step 2 on **ac-mbm5 is deferred** — the attended window closed before the swap
(infra relay, thread `8df6880`). No urgency: the Jul-11 daemon keeps working
against the new hub; the only consequence is ac-mbm5 project grouping /
`identity_key` lagging until it updates.

ac-mbm5 state as of the deferral (infra recon — no need to redo it): arm64,
macOS 26.5.2; daemon `~/.local/bin/cchv-sync-daemon` (Jul 11 build, 9.6M);
launchd label `dev.cchv.daemon` running, plist
`~/Library/LaunchAgents/dev.cchv.daemon.plist`; `cchv-launch` present at
`~/.local/bin/cchv-launch`; `~/.config/cchv/staging/` does **not** exist.

### Staging protocol for daemon-affecting releases

A staged binary is inert until swapped, so **stage every machine when the
release is cut**, not when someone happens to be at the keyboard — otherwise a
Mac→Mac ssh (1Password Touch-ID) round-trip burns an attended window. Cut the
release, stage, and relay the swap incantation with it; then any attended
session on either Mac executes the swap immediately.

Stage (from the release checkout, arm64 → arm64):

```bash
cargo build --release -p sync-daemon
REV=$(git rev-parse --short HEAD)
ssh ac-mbm5 'mkdir -p ~/.config/cchv/staging'
scp target/release/sync-daemon "ac-mbm5:~/.config/cchv/staging/cchv-sync-daemon-$REV"
```

**Preferred path since 2026-10-10: a Syncthing drop, no ssh.** The `ssh`/`scp` above
works, but every Mac→Mac hop is a 1Password Touch ID prompt for ac. The `cchv-v0.23.0`
daemon reached ac-mbm5 without one:

- Build once on m4m (`cargo build --release -p sync-daemon`, under the heavy-job lock;
  40 s).
- Put the binary, its `.sha256` and a `SWAP.md` in a Syncthing-shared drop folder,
  `~/_sync/ac-devops/_data/cchv-daemon-<version>/`.
- The target Mac verifies with `shasum -a 256 -c`, then swaps per the recipe below (with
  the swap lock), all locally. On 2026-10-10 mac-m5 did exactly this and reverted the #49
  stopgap in the same sitting.
- Read-back markers, measured both ways: `strings -a ~/.local/bin/cchv-sync-daemon | grep
  -c prefix_digest` → **2** (old binary: 0); `messages_already_acknowledged` → **1**
  (old: 0).

One thing to know about the m4m build: `rust-objcopy` failed to start, so release
binaries built there before 2026-10-10's fix came out **unstripped**. Harmless. The
dylib is not missing: `libLLVM.dylib` sits in the toolchain's `lib/`, but `rust-objcopy`'s
rpath `@loader_path/../lib` resolves to `lib/rustlib/aarch64-apple-darwin/lib/`, where it
is absent — an upstream packaging defect that also affects 1.99.0. mac-m4 fixed it on m4m
with a symlink in the `stable` and `1.99.0` toolchains; `rustup update` removes the
symlink, and a just recipe to redo it is being added.

Swap (attended, on the target machine — same codesign-aware shape as §2b:
rm-first, re-sign, `bootout`+`bootstrap`, never `kickstart -k`):

```bash
REV=<rev>
cp ~/.local/bin/cchv-sync-daemon ~/.local/bin/cchv-sync-daemon.bak.$(date +%Y%m%d)
launchctl bootout gui/$(id -u)/dev.cchv.daemon 2>/dev/null || true
rm -f ~/.local/bin/cchv-sync-daemon
cp ~/.config/cchv/staging/cchv-sync-daemon-$REV ~/.local/bin/cchv-sync-daemon
chmod 755 ~/.local/bin/cchv-sync-daemon
codesign --force --sign - ~/.local/bin/cchv-sync-daemon
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/dev.cchv.daemon.plist
```

**Concurrent swaps.** Two agents staging/swapping the same daemon in the same
window is a real collision (it happened on m4m 2026-07-19: one session swapped
to `5cc660a` at 13:51 while another held the follow-up fix uncommitted in the
working tree — the second swap to `e419f4a` at 14:29 was correct only by luck of
ordering). Convention, cheap enough to always follow:

```bash
# claim before touching ~/.local/bin — fails if someone else holds it
LOCK=~/.config/cchv/staging/.swap-lock
( set -o noclobber; echo "$(id -un)@$(hostname -s) $(date -Iseconds) rev=$REV" > "$LOCK" ) \
  || { echo "swap in progress: $(cat "$LOCK")"; exit 1; }
trap 'rm -f "$LOCK"' EXIT
```

Whoever swaps also **commits and pushes the rev first** — a swapped binary whose
source is only in a working tree is unreconstructable. Identify what is actually
live (not what you think you staged) with a symbol probe rather than a hash: the
installed copy is re-signed after the copy, so its hash never matches the staged
file, e.g. `strings -a ~/.local/bin/cchv-sync-daemon | grep -c sessions_deferred`.

Verify from any tailnet host: the machine's rows gain `identity_key` after the
next scan pass —
`curl -s -H "Authorization: Bearer $TOKEN" "$HOST/v1/projects" | jq '[.[] | select(.identity_key != null)] | length'`.

> **That endpoint check proves *this* rev is live, and nothing later.** Every rev
> after it still serves `identity_key`, so a payload that carries a feature only
> tells you the binary is *at least* the rev that added it. Most perf revs (e.g.
> `aa16b77`'s daemon `search_text` clamp) are invisible to every response by
> construction. To confirm a specific rev, symbol-probe the installed file for a
> string that rev introduced — never a payload field, never the webapp version
> chip (static-only webapp deploys move the chip without touching a binary).
>
> Live instance as of 2026-07-19: m4m serves the `cchv-v0.10.7` webapp (chip reads
> `0.10.7`) while `aa16b77` is staged-but-not-swapped on the daemon. The chip is
> maximally misleading in exactly this state — it names a rev whose daemon half
> is not running.
>
> As of the v0.11.2 deploy (2026-07-20) the chip and the **hub** binary name the
> same rev again, because both halves moved in one swap. That agreement is a
> coincidence of that deploy, **not** a property of the system: the next
> static-only release re-opens the divergence silently, so keep probing the
> installed file. The **sync-daemon** half of `aa16b77` is still owed on both
> Macs — the chip says nothing about it either way.

## 4. Verify end-to-end

```bash
# From any machine on the tailnet:
TOKEN=GENERATE_A_LONG_RANDOM_SECRET_FOR_MBP
HOST=http://<tailnet-host>:8787

curl -s -H "Authorization: Bearer $TOKEN" "$HOST/v1/projects" | jq '.[0]'
curl -s -H "Authorization: Bearer $TOKEN" "$HOST/v1/search?q=refactor" | jq '.results[0]'

# Project identity (after 3d): fingerprints + identity grouping
curl -s -H "Authorization: Bearer $TOKEN" "$HOST/v1/projects" \
  | jq '[.[] | select(.identity_key != null)] | length'   # fingerprinted rows
curl -s -H "Authorization: Bearer $TOKEN" "$HOST/v1/identities" \
  | jq '.[0] | {identity_key, display_name, members: [.members[].project_path]}'
```

On **m4m** read-auth is `trust_tailscale_identity`, so the bearer token is not
what grants access — the tailnet peer identity is, and `$HOST` must be the
MagicDNS name (`http://hub.internal:8787`), **not** the loopback
bind or the raw tailnet IP. See the "Hub topology on m4m" note in §3 for the
probe matrix: on `127.0.0.1:8790` every read route 401s while `/v1/healthz`
returns 200, which reads like a broken deploy and is not one.

## Notes & current limitations

- **`raw` fidelity (MVP):** the archived `raw` JSONB is the normalized record
  (lossless for all modeled fields). Byte-exact original passthrough is a
  planned enhancement.
- **Incremental sync (MVP):** a changed session file is re-parsed in full and
  re-sent; the hub's idempotent ingest drops duplicates. Byte-offset
  "parse only new lines" and `notify`-based watching are planned optimizations.
- **JOURNAL-LEVEL SEMANTIC SEARCH SHIPPED (cchv-v0.12.0, 2026-07-21):**
  hub-local candle embedder (bge-small-en-v1.5, CLS pooling + bge query prefix),
  `journal_embeddings` side table (migration `0004`, plain `real[]` — no
  pgvector at this scale), `mode=keyword|semantic|hybrid` on the `/v1/search`
  journal leg (RRF k=60, graceful `journal_degraded` fallback). Acceptance
  rerun of the 2026-07-19 six-query paraphrase probe against the live corpus
  (101 entries, real weights): **5/6 targets in top-5 via hybrid (4× rank-1,
  1× rank-2) vs 0/6 keyword baseline**; the sixth query's target entry no
  longer exists in the regenerated corpus (its analogue describes the PR
  *submission*, not the *acceptance* the query asks about) — verified as
  ground-truth drift, not model choice, by rerunning under bge-base (3.3×
  larger: also missed) and all three pooling configs. Model staging recipe:
  §2 "semantic journal search". **Message-scale embeddings remain the later
  phase** — that's where pgvector/`halfvec` earns its keep. The schema already
  reserves a `message_embeddings` side table so those land without a breaking
  migration. **MCP context server:**
  its intended job — an agent pulling archive context as native tools — is already
  delivered by the hub read API + the `cchv-find` skill (journal-first retrieval), so it
  is now optional; build it only if a **non-Claude-Code MCP client** (Desktop/Cursor/…)
  needs the archive. A useful MCP server would also want semantic search underneath it —
  the transport isn't the lever, retrieval quality is. **pg1 disk envelope for the embeddings backfill**
  (infra note, home-network relay 2026-07-19, `hosts/configs/proxmox1/pg1.md`):
  the pg1 data disk was pre-grown 32 → 48 GB online, so there is now **~24 GB
  free**. pgvector **0.8.5** is installed and **`halfvec` is verified working**.
  Sizing the migration: 768-dim `halfvec` (~6–7 GB) + HNSW slack fits comfortably;
  768-dim f32 (~12.2 GB) fits with room; 1536-dim f32 (~24.2 GB) does **not** fit —
  use `halfvec` or ask infra for another grow first. Budget the **nightly pg_dump**
  growth too, not just heap+HNSW: backups live on the same disk with 14-day
  retention, so a +6–7 GB embeddings table inflates every dump. Send infra the firm
  dimension/type when scoped and they will re-check; tens-of-GB grows are fine on
  request, 100 GB+ needs a `/mnt/state` cleanup conversation first.
  **Re-read 2026-08-24T17:49:50Z, first-hand from this repo** (`ssh ac@pg1… df -h
  /var/lib/postgresql`, headless, no credential): `47G size / 22G used / 24G avail /
  49%`. The envelope still reads ~24 GB free a month on — but **do not read that as
  "nothing changed"**: it is a different 24 GB. `max_wal_size` went 4 GB → 8 GB on
  2026-08-24T11:20Z and the recycled WAL pool followed it (pg_wal 4.1 → 7.6 GB), so
  ~3.5 GB of today's *used* is WAL that was free in July, and free space fell 27 G →
  24 G across that change. A 768-dim `halfvec` backfill still fits; the f32 variants
  lost their comfort margin. Whether the 3.5 GB is permanent or decays is open —
  mechanism, provenance and the one-command falsifier are in
  `docs/2026-08-23-journal-hourly-excursion.md` § *The disk cost*.
- **Desktop release:** the repo is now a Cargo workspace, so build artifacts
  live in the repo-root `target/` (not `src-tauri/target/`). The release
  workflows were updated accordingly — verify at the next desktop release.
```

