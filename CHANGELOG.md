# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.45.4] - 2026-12-03

### Fixed
- **Journal health no longer goes red every day at the 04:00Z close (cchv#122).** The grace clock of a pending group now starts at its arrival or at the close of its day, whichever is later. A group that landed before its day closed was stale the second the day closed, so `/v1/healthz/journal` answered 503 until the next tick drained it. A distiller that is really stuck still pages `grace_secs` after the close, and `no_tick` covers one that does not run.

## [0.45.3] - 2026-12-01

### Fixed
- **`assign-strong` false positives (security, cchv#119).** A Rust type path after a secret key (`crate::…`, or a digit-free `Foo::bar`), a backslash-escaped `\$VAR` reference at the start of a value (a dollar in the middle of a real password stays a finding), a bare value ending at a literal `\n`, `\r` or `\t` escape that is followed by the end or the next `KEY=` (inside a password the escape is part of it), an `op://` 1Password reference, and a value starting `SENTINEL-` or `CANARY-` are no longer counted as strong secrets. Each shape has a test with a real strong value beside it. This keeps the `findings-volume` check meaningful.

## [0.45.2] - 2026-12-01

### Added
- **Idle heartbeat (cchv#118).** A sync pass that delivered no session now sends one empty ingest batch, so an idle machine's `last_seen` keeps moving and `/v1/healthz/ingest` reads "daemon alive" instead of stale forever. No hub change; the hub already accepted the empty batch. Set an idle machine's `stale_after_secs` to about 10800.

## [0.45.1] - 2026-11-30

### Fixed
- **Journal-health review (security, cchv#114; no P0/P1).**
  - A recorded pause expires: older than `max_pause_secs` (default 7 days, query-overridable) `/v1/healthz/journal` answers 503 `pause_expired`, so a pause can no longer keep the dead-job check green for good (M1).
  - The pause reason is served only to a read principal. `POST /v1/journal/ticks` refuses a reason with control, zero-width or bidirectional characters or anything the credential detector flags (400, which also fixes a NUL answering 500), and a `distiller_version` that is not semver-shaped (M2).
  - An unauthenticated caller gets the verdict, the tick fields and the aggregate counts (`pending_groups`, `client_undistilled`) but no group list, and its `within_days` is clamped to 31. A reader's list leaves out client groups it may not fully see (M3).
  - A failing group is tried once per drain run, not once per page (M6). The other items are tracked in cchv#115.

## [0.45.0] - 2026-11-30

### Added
- **`/v1/healthz/journal` means broken** (OpenSpec `journal-health-means-broken`). A paused distiller is no longer stale: `POST /v1/journal/ticks` accepts `mode = "paused"` with a `reason` (`cchv-distill --pause --reason TEXT`), and while the newest tick is `paused` the check answers 200 with `status: "paused"`, the reason and since when; the next `forward` or `backfill` tick clears it. Throwaway paths (`[journal] exclude_paths`, defaults cover the OS temp roots) cost no model call and never page. Client-class groups count toward `stale` only while some principal can read them, and are reported apart as `client_undistilled`. A forward run drains to empty within `--budget-secs` (default 2700) instead of one batch of 50. Migration `0019_distiller_tick_reason.sql` adds a nullable `reason` column.

### Fixed
- The distiller's `claude -p` runs without claude.ai connectors, on both routes.

## [0.44.3] - 2026-11-29

### Added
- **`hub findings dry-run|redact --literal-fingerprint`** reads exact values from stdin (never argv) and finds or redacts every occurrence in `raw`, `content` and `search_text` (rule `literal`, 16-byte minimum). It cleans a revoked secret that no detector shape matches (the old mail MCP token, a messaging token value). Not part of ingest or `messages_by_rule_all`. A test pins that `CLAUDE_CODE_MESSAGING_TOKEN` is matched by name by `assign`. (OpenSpec `literal-fingerprint-redaction`, ac/security a1115-08)

### Fixed
- **sync-daemon no longer re-sends a whole Codex / Copilot session when a tool result lands late (#49)** — those parsers merge a tool result into the earlier message that made the call, which changed an already-acknowledged message key and broke the prefix digest on every pass. Their last 64 messages are now kept out of the digest. A digest miss is also logged (provider, message count, first differing 64-message chunk; no content) and counted in `SyncStats.digest_misses`.
- **Unauthenticated health routes can no longer panic or 500.** `grace_secs`, `stale_after_secs` and the findings `since` are capped at ten years and `within_days` at 3650; a value near `i64::MAX` used to panic chrono's `Duration` or raise a database interval error.
- **`userinfo` repeats**: the scan is linear in the number of URLs (it was quadratic), a secret that is a prefix of another leaves no tail, a short one-class word (`postgres`) is replaced only where it is the password, and `type`, `cwd` and id fields are never rewritten by a bare repeat (security P3 R2, test-audit findings).
- **Distiller** (OpenSpec `distill-hardening`): `claude -p` runs with no tools (`--tools ""`), the direct route strips every endpoint, proxy and login-override variable, and one failing group no longer aborts the run or logs its project path.

## [0.44.2] - 2026-11-13

### Fixed
- **`userinfo` rule, security review `c1afb74` (rows 1-6).** Words like `changeme` and shapes like `R7k*Q2m9Z4v8` are no longer skipped as placeholders (only markers, `$` variables, `*` masks and short display masks are). The authority is parsed up to its last `@`, so a raw `@` in the password is redacted whole. A token in the user position (`https://<token>@host`, `https://:<token>@host`) is flagged. Exact repeats of a detected secret are replaced across the message's text. A query or fragment ends the authority. Tests pin each case and a hostile-input timing bound.

## [0.44.1] - 2026-11-13

### Added
- **`userinfo` credential rule** — the password part of a URL's userinfo (`scheme://user:secret@host`) is now a finding, covering git credential-store lines and database or proxy URLs that no key name, prefix or bearer word gives away. Placeholders, templates, display masks (`ab12...cd34`) and example words are skipped. In redact mode only the secret becomes `[REDACTED:userinfo]`. Flag-only until security adds it to `[redaction] redact`; `hub findings redact --rule userinfo` rewrites existing rows. `messages_by_rule_all` on `/v1/healthz/findings` gains a `userinfo` key. (OpenSpec `userinfo-credential-rule`)

### Fixed
- The distiller's `claude -p` runs without claude.ai connectors (`ENABLE_CLAUDEAI_MCP_SERVERS=false`, plus the no-connectors settings file when present).

## [0.44.0] - 2026-11-03

### Added
- **Browser login with persistent sessions** and a failed-credential limit on `/v1/login` (release A of `hub-read-needs-credential`): auth counts at `/v1/healthz/auth`, token checks, cookie login, and login wording and focus per the frontend review.

## [Unreleased]

### Added
- **`GET /v1/healthz/ingest` gains an `exclude` query param** — a comma-separated hostname list dropped from the stale/503 alert verdict (each excluded machine still reports its real `stale` flag plus `excluded:true`). Matching is case-insensitive and mDNS-`.local`-suffix tolerant, so `exclude=ac-mbp` matches the archive's stored `ac-mbp.local`. Lets monitoring mask a decommissioning machine's expected-dead daemon (e.g. `ac-mbp`) without blinding the check to a real dead daemon on a live machine, and keeps the policy in the poller's check config so changing the set needs no hub redeploy.
- **Cross-machine history archive (MVP)** — a Cargo workspace alongside the desktop app that extracts every machine's AI coding history into a central, searchable Postgres archive, directly solving Claude Code's 30-day local-history deletion. See [`docs/archive/deployment.md`](docs/archive/deployment.md).
  - `crates/history-core` — the desktop app's tauri-free parsers/models (incl. the Claude Code loader) extracted into a shared library, reused by both the app and the daemon.
  - `crates/hub` — an axum + sqlx service, the only component with DB credentials: bearer-authenticated `/v1/ingest` (idempotent upserts), `/v1/search` (Postgres full-text search), and browse endpoints. Migrations in `migrations/`; schema is pgvector-ready (a future `message_embeddings` side table) and stores both normalized and raw-fidelity records.
  - `crates/sync-daemon` — a per-machine push daemon: backfill + incremental sync, crash-safe checkpoints, at-least-once delivery, stable machine identity, and **cumulative (never-delete) semantics** so a deleted local file never removes archived rows.
  - `crates/protocol` — the daemon↔hub wire contract.

### Changed
- The repository is now a Cargo workspace; build artifacts move to the repo-root `target/`. CI (`rust-tests.yml`) and the release workflows (`server-release.yml`, `updater-release.yml`) were updated for the new target location, and a Postgres-backed `archive-tests.yml` runs the archive crates. The desktop app is behavior-neutral (its parsing now lives in `history-core`).

## [1.18.0] - 2026-06-30

Feature and fix release: search/sidebar usability improvements plus a significant startup-performance fix.

### Added
- **Global search results now show which conversation each match belongs to**, so you can tell apart matches that share the same text across sessions. (#426)
- **Collapsible provider-filter panel in the sidebar**, reclaiming vertical space for the session list on narrow sidebars; the collapsed header still surfaces the active filter summary and count. (#431)

### Changed
- **Project identity prefers the verifiable on-disk folder name over a stale `cwd`** embedded in old transcripts, so projects that moved or were recorded by a subagent group correctly. Existing projects may show a corrected display name after the first scan. (#419)

### Performance
- **Startup no longer stalls for tens of seconds.** Provider scanners now run concurrently instead of sequentially, so a locked SQLite database (from a tool running alongside the viewer) no longer stacks its timeout against the others — the worst case drops from a sum of timeouts to a single overlapped wait. (#436, #434)

### Fixed
- **Exporting a subagent session now includes its messages** instead of producing an empty file. The sidechain filter is only applied to parent-session exports now. (#435, #433)
- **OpenCode global sessions are split by directory** into separate virtual projects, and sessions with an empty `directory` value now load correctly (scan and load hash the same raw value). (#432)
- **OpenCode session cache is bounded** (LRU, 10k entries) to prevent unbounded memory growth from the file watcher. (#428)
- **Cline-family truncation is char-safe** and Roo/Kilo summary labels render correctly. (#425)

## [1.17.1] - 2026-06-23

Patch release fixing conversation loading for several assistants added in 1.17.0.

### Fixed
- **Kilo Code conversations now load.** The task index is read from VS Code's `globalState` (the global `state.vscdb`, keyed by extension id) where Kilo actually stores it — previously only the on-disk index files (`state/taskHistory.json` / `tasks/_index.json`) that Kilo never writes were checked, so Kilo always showed zero sessions. (#422)
- **Roo Code projects now group by workspace.** Roo (and Kilo) name the working-directory field `workspace`, not Cline's `cwdOnTaskInitialization`, so every conversation previously collapsed into a single "unknown" project. (#422)
- **Zed tool results render as readable text** instead of raw tagged JSON. Zed stores a tool result's content as `Vec<LanguageModelToolResultContent>` (e.g. `[{"Text":"…"}]`); it is now unwrapped to its text (images become an `[image]` placeholder) rather than shown verbatim. (#423)
- **Zed is now detected on Linux and Windows.** The threads database is read from Zed's real per-OS location — lowercase `~/.local/share/zed` on Linux and `%LOCALAPPDATA%\Zed` on Windows (it was looking under `Zed` / `%APPDATA%`). macOS was already correct. (#424)
- **Zed no longer errors on older thread databases.** Project/session queries adapt to the columns actually present (`folder_paths` / `created_at` are absent on older schemas), so threads from older Zed versions load instead of failing the whole provider. (#424)

## [1.17.0] - 2026-06-22

### Added
- **Eleven new read-only providers**, expanding coverage from 14 to ~25 AI coding assistants:
  - **Continue.dev** (`~/.continue/sessions/*.json`, grouped by `workspaceDirectory`; honors `CONTINUE_GLOBAL_DIR`) and its fork **PearAI** (`~/.pearai/sessions`), sharing a parameterized Continue-family core. (#416)
  - **Kilo Code** — folded into the Cline-family reader (`kilocode.kilo-code` globalStorage; per-task files byte-identical to Cline/Roo). (#416)
  - **Goose** (`<data-dir>/goose/sessions/sessions.db`, SQLite), **Crush** (per-project `./.crush/crush.db`, discovered by scanning common code roots), and **llm** (Simon Willison's `io.datasette.llm/logs.db`, with token counts). (#416)
  - **Amazon Q Developer CLI** (`amazon-q/data.sqlite3` `conversations`), sharing `ConversationState` parsing with the Kiro CLI provider. (#417)
  - **Open Interpreter** (`~/.openinterpreter/sessions/**` — Codex-format rollouts, reusing the Codex parser; `INTERPRETER_HOME` override). (#418)
  - **Qwen Code** (`~/.qwen/projects/<cwd>/chats/*.jsonl`). (#418)
  - **Zed** (Agent Panel threads in `…/Zed/threads/threads.db` — SQLite + Zstd-compressed JSON). (#418)
  - **OpenHands** (classic `~/.openhands/sessions/<id>/events/*.json`). (#418)
  - **Trae** (per-workspace `state.vscdb` icube chat — reverse-engineered, provisional). (#418)

### Fixed
- Kiro CLI database path on Windows now resolves via `data_local_dir()` (`%LOCALAPPDATA%`) instead of the incorrect `AppData\Roaming`. (#417)

## [1.16.0] - 2026-06-21

### Added
- **GitHub Copilot providers** — read-only browsing of GitHub Copilot CLI (`~/.copilot/session-state/<id>/events.jsonl`, tool calls paired via `toolCallId`, resume via `copilot --resume=<id>`), Copilot Desktop (same on-disk format, differentiated via `workspace.yaml::client_name`), and VS Code Copilot Chat (`workspaceStorage/.../chatSessions/*.jsonl` replayed as a `kind:0` snapshot + `kind:1`/`kind:2` patch log; detects Code/Insiders/VSCodium). All three participate in WSL scanning and global search. (#415, rebase of #350)
- **Headless session export** — new `--export <session-id|/abs/path.jsonl> [--format html|json] [--output <file>]` flag renders a report and exits without launching the GUI, for SSH/CI use. HTML output is a Rust port of the in-app exporter (markdown via `comrak`); session ids resolve under `~/.claude/projects` (unambiguous prefix accepted) and the file is written atomically. (#413)
- **Most Used Skills / Most Used Subagents analytics** — tool-usage stats now break Claude `Skill` and `Agent` calls out into dedicated sections keyed by `input.skill` / `input.subagent_type`, at both project and global scope; sections are hidden when empty so non-Claude providers are unaffected. (#414)
- **One-click Full Backup** — an Archive Manager "Full Backup" card copies every session from all Claude Code projects into per-project archives in a single action (with an "Include subagent transcripts" toggle), so history survives Claude Code's automatic cleanup. (#411)

### Fixed
- The font-size setting now applies to the whole app, not just the left panel: ~256 hardcoded `text-[Npx]` classes (and the `prose-xs` markdown variant) were made reactive to the setting, so the message viewer, analytics, session board, and settings dialogs scale together. Pixel-exact at the default scale. (#412)
- Session delete now falls back to a permanent delete when the system trash is unavailable (Windows Recycle Bin disabled, network drives, locked files) instead of surfacing an opaque failure; the delete-confirmation copy reflects this across all 5 locales. (#410)
- Codex session delete removes the orphaned `threads` row left in `state_5.sqlite` by a prior native rename — best-effort, never blocking the delete. (#409)

### New Contributors
- @theontho (#350 → #415)

## [1.15.0] - 2026-06-21

### Added
- **Three new read-only providers**: **Cursor Agent** (`~/.cursor/projects/.../agent-transcripts`, distinct from the Cursor IDE source) (#304, #397), **Kimi CLI** (`~/.kimi` sessions, `kimi -r` resume) (#349), and **Kiro CLI** (SQLite-backed `kiro-cli/data.sqlite3`) (#324).
- **Codex native rename & delete**: rename writes `threads.title` in `state_5.sqlite` (the resume-picker-visible name) while the rollout transcript stays immutable; honors `CODEX_HOME` for both `sessions` and `archived_sessions`; a new in-app delete confirmation dialog replaces the OS-native prompt. (#373)

### Changed
- Codex project-list scans now mmap + memchr-scan only the `session_meta` line instead of fully parsing every rollout, and each provider scans independently so a slow provider no longer blocks fast ones from appearing. (#370)
- In-session search indexing moved to a Web Worker (FlexSearch) so indexing a large session no longer blocks the UI. (#352)
- Claude project name and the `claude --resume` working directory are now resolved from session JSONL metadata instead of the lossy storage-dir encoding. `CACHE_VERSION` bumped to 10 (one-time transparent re-scan on first launch). (#369)

### Fixed
- Removed blank gaps in the virtualized message history and stopped the first rows rendering under the sticky header, while preserving the subagent-crash (#334) and sidechain (#389) handling. (#371)
- Kimi watcher auto-refresh on macOS: canonicalize the event path before base-path matching (`/var` → `/private/var` symlink). (#407)
- Cursor scan no longer panics on multibyte/percent workspace-folder names. (#398)
- Claude native rename uses the correct event format and preserves the first user prompt on title reset. (#368)
- Improved long project-path labels in the project tree. (#354)

### Internal
- Added a frontend CI gate (tsc / eslint / vitest / i18n) on pull requests. (#406)

## [1.14.1] - 2026-06-20

### Fixed
- Global search now matches tool-result content, not just message text. (#394)
- Recognize the `/branch` custom title as a session-rename source. (#395)
- Detect and parse Gemini CLI `.jsonl` sessions. (#348)
- Show the conversation when navigating from a global-search hit. (#390)
- Project-list scrollbar now reaches the bottom (`min-h-0`). (#101)

## [1.14.0] - 2026-06-17

### Added
- **CodeBuddy Code provider** — browse CodeBuddy conversation history alongside the other assistants. (#353)
- **WebUI account login** for `--serve` mode: optional Argon2id account auth + server-side sessions + CSRF, a read-only mode, and base-path support for reverse-proxy hosting. (#384)
- Render advisor tool results instead of the unknown-type fallback. (#380, #386)

### Changed
- Role and content-type message filters now persist across session switches and app restarts. (#363)

### Fixed
- Estimate full height for subagent rows to prevent the React #185 crash when opening large subagent sessions. (#334)
- Map subagent clicks via `meta.json` `toolUseId` for multi-subagent sessions. (#288)
- Include custom Claude directories in the global stats summary. (#362)
- Accept sessions under a symlinked `~/.claude` allowlist root. (#355)
- Configure ibus/fcitx IME env on Linux startup so CJK input works in the search box. (#360)
- Stop a WebUI watcher refresh loop. (#367)
- WSL chat history no longer ignored in project list / global search for Claude-only users. (#347)
- Use the OverlayScrollbars `initialized` event instead of polling. (#351)

## [1.13.0] - 2026-05-25

### Added
- **macOS Custom Overlay Title Bar**: Draggable header with `data-tauri-drag-region`; eliminates the legacy macOS title bar so the app uses screen space more consistently. Linux/Windows behavior unchanged. (#337)
- **Session Source Filter**: Reads the top-level `entrypoint` field (`cli`, `claude-vscode`, `claude-desktop`) in Claude Code JSONL records and exposes a filter to separate sessions by where they were created. Cache version bumped to invalidate stale snapshots. (#330)
- **Codex Resume Command**: Right-click "Copy Resume Command" now supports Codex sessions and prefixes the copied command with `cd '<cwd>' && ` so paste-and-run lands in the session's original directory. SessionId is regex-validated before shell interpolation. (#302)

### Changed
- Sidebar resizable panel `maxWidth` raised from 480 → 800 to fit long project names; deep-path slug parsing delegates to the existing filesystem-check decoder. (#329)
- macOS updater falls back to a native OS-level relaunch (`open -n`) when Tauri v2's `relaunch()` throws on macOS; Windows uses PowerShell `Wait-Process` + `Start-Process` (avoids `cmd /C "start"` `%` corruption); Linux uses `setsid`. All paths use parent-PID polling instead of fixed sleeps. (#325, closes #287)

### Fixed
- **Pricing accuracy**:
  - `claude-opus-4-7` was billed at deprecated Opus 4 rates ($15/$75) via `includes()` match-order — added explicit entry at correct rates ($5/$25/$6.25/$0.50). Prevents 3× overcharge. (#335)
  - Added `gpt-5.4`/`gpt-5.5` pricing rows and refactored Codex token extraction to return `(input, output, cached)` so `non_cached_input = delta_input − delta_cached` splits the two billing tiers correctly. (#336)
- WSL settings no longer crash when partial settings omit `excludedDistros`; defaults-first spread keeps the toggle working. (#309)
- Session delete failures now surface the backend error in the toast description with the session id, so reporters can diagnose. (#310)
- WebUI mode: `get_session_subagents` registered on the Axum router; closes a Tauri↔Axum parity gap (#294). (#311)
- ForgeCode: stricter virtual-path allowlist, env-guarded `FORGE_CONFIG` tests, archive/rename dialog polish. (#312)
- Antigravity stats correctness: 7 follow-ups across stats aggregation, symlink guards on rpc-cache reads, filesystem-only brain session inclusion, refusing to guess root when marker absent, date-filtered tool usage, rpc-cache fallback for usage records, canonicalised `session_path` validation. (#313, #314, #315, #316, #317, #318, #320)
- Codex session summary picker now skips the auto-injected `<environment_context>` so the displayed summary reflects the actual first user message. (#322)
- Global stats aggregate `token_distribution.reasoning` correctly across providers. (#323)

### Internal
- Tauri 2.10.1 → 2.11.2 (+ plugin patches); JS/Rust version alignment preserved.
- `tauriConfig.test.ts` realigned for the new "empty window[0].title, productName as CFBundleName" design.
- Codex `and_then(|v| v.as_u64())` → `and_then(Value::as_u64)` for Rust 1.95 `clippy::redundant-closure-for-method-calls`.

### New Contributors
- @ypoet (#302)
- @xxmy7 (#335, #336)
- @SoraDaibu (#325)
- @ggvswild (#330)
- @mohammedi-haroune (#337)

## [1.12.0] - 2026-05-07

### Added
- **Antigravity Provider**: Sessions loaded through the standard provider pipeline with full project/session views, token stats, analytics, and global search — no separate UI mode (#291)
- **ForgeCode Provider**: SQLite-backed reader for `~/.forge/.forge.db` with multi-provider plumbing for scan, sessions, messages, search, stats, and archive (#295)
- **External Session Launching**: New `--session <uuid-or-prefix>` CLI flag (#261), with single-instance enforcement plus macOS Apple Events for re-invocation (#274), Stage B prefix resolvers and a session picker modal for ambiguous input (#270, #272)
- **Show Sub-agent Messages Toggle**: Header settings dropdown now exposes the existing `excludeSidechain` filter so users can collapse sub-agent clutter without DevTools (#299, addresses #282)
- **Symlink Following at Depth 1**: `scan_projects` follows directory symlinks one level deep with deduplication and tests (#277, #281)

### Changed
- Render context menus in a portal so they anchor precisely to the cursor (#268)
- Clamp context menus to panel bounds and close on outside scroll (#278)
- Apply custom Claude directory selection instantly without restart (#255)
- Bump session list fixed row height to fit 2-line wrapped names (#298)
- Multi-pass scroll to correct TOC click landing position (#303)
- Unified argv parser shared between desktop and `cchv-server` (#271)

### Fixed
- Resolve infinite loading and rendering issues for sub-agent sessions (#258, #264)
- Fall back to estimated cost when `costUSD` is absent in message metadata (#301)
- Boot correctly for setups without `~/.claude` (other-provider-only configurations) (#300)
- Bound graceful shutdown so `cchv-server` exits on Ctrl+C (#297)
- Preserve bubble timestamps in search results (#273)
- Dedupe token usage across split assistant turn rows (#283, #289)

### Internal
- Align `@tauri-apps/api`, `plugin-dialog`, `plugin-updater` JS packages with their Rust crates (`tauri-action` enforces version match)
- Replace `sort_by` + `Reverse` comparator with idiomatic `sort_by_key` (#275)

### New Contributors
- @BenCello (#277)
- @djdarcy (#261)
- @greenbritainclub-ux (#268)
- @isimple4 (#273)

## [1.11.0] - 2026-04-12

### Added
- **Auto-refresh Sessions**: Session list auto-refreshes when underlying files change; auto-scroll to bottom on new messages (#242)
- **Project Panel Search & Horizontal Scrollbar**: Search box plus horizontal scrollbar for long project names (#248)
- **Session Right-click Context Menu**: Copy session ID, resume command, file path; delete session; show JSONL file; native rename with search integration (#251)
- **Sub-agent Conversation History**: View sub-agent (sidechain) conversation history (#252)
- **Custom Claude Config Directories**: Support directories outside `~/.claude` for users with non-default configurations (#254)

### Fixed
- WSL scan toggle not working (#247)
- Docker proxy support and missing runtime libraries for `webui-server` mode (#243)

### New Contributors
- @freekingxx (#243)

## [1.10.0] - 2026-04-10

### Added
- **Monthly Calendar Heatmap**: Activity heatmap split into monthly calendar blocks for clearer visualization (#231)
- **Delete Session**: Move sessions to trash from context menu (#229)
- **Show JSONL File**: Open JSONL file in system file explorer from session context menu (#228)
- **Copy Path**: Copy project path from project context menu (#224)
- **Date Filter for Global Stats**: DatePickerHeader added to GlobalStatsView for date range filtering (#225)
- **Windows Portable Build**: Portable `.zip` distribution added to release artifacts alongside `.exe` installer (#232)
- **OpenCode Step Renderer**: Render OpenCode step-finish events as meaningful step cards (#223)
- **Per-tool Unified Cards**: Split UnifiedToolExecutionRenderer into dedicated cards (Bash, Read, Edit, Glob, Grep, Write, WebFetch, WebSearch, Agent)

### Fixed
- Session ID, resume command, and file path copy failures (#244)
- Codex messages shown twice due to missing deduplication (#227)
- Windows absolute path validation in revealInFinder (#230)
- Docker runtime and remote build issues (libgtk-3-0, corepack, MSRV) (#230)

## [1.6.0] - 2026-03-08

### Added
- **WebUI Server Mode**: Run as a standalone web server with `--serve` flag for remote/headless access
  - Bearer token authentication for secure access
  - SSE real-time file watcher for live session updates
  - Single-binary deployment with embedded frontend via rust-embed
  - Docker and docker-compose support
  - Homebrew formula (`cchv-server`) with auto-update CI
  - Comprehensive server guides (EN + KO)
- **Screenshot Capture**: Long screenshot with range selection, preview modal, and explorer-style multi-selection
- **Archive Management**: Create, browse, rename, delete, and export session archives
  - Name-based archive IDs (e.g., `My-Project_3f8a1b2c`) replacing UUID-only format
  - Per-session and per-subagent inline export buttons
  - Automatic legacy UUID directory migration
- **Accessibility**: Keyboard navigation, screen reader support, and readability improvements across the app
- **Mobile UI**: Comprehensive 390px viewport support with bottom tab bar and responsive layouts
- **External Links**: All links now open in the system default browser instead of WebView (#165)
- **Platform Detection**: `PlatformCapabilities` context for centralized Tauri/WebUI runtime detection

### Changed
- Split `App.tsx` into modular architecture (`AppLayout`, `useAppInitialization`, `useAppKeyboard`)
- Extract shared `Markdown` component with unified remark/rehype config
- Decompose `SessionItem` into sub-components (`SessionHeader`, `SessionMeta`, `SessionNameEditor`)
- Split `useAnalytics` hook into focused modules (`useAnalyticsAutoLoad`, `useAnalyticsComputed`, `useAnalyticsNavigation`)
- Split Vite bundle chunks to eliminate 1.28MB index warning
- Remove markdown export format from archive, keep JSON only

### Fixed
- Multi-byte string panic when slicing token preview in Rust backend
- Focus ring outlines removed from all UI components
- ANSI text rendering applied to all terminal output paths
- Consistent markdown rendering across all content renderers
- Updater UX improved with manual restart fallback state
- Capture font readiness wait with proper timeout
- Mobile renderer layout overflow and navigation dedup for 390px viewport
- 43 security review findings addressed for WebUI server mode
- SHA256 checksum verification added to install script

### Security
- WebUI server mode includes Bearer token authentication
- `rehypeSanitize` added to markdown rendering pipeline
- Archive ID validation hardened against path traversal

## [1.5.3] - 2026-02-22

### Added
- Deep linking from Token Stats view to detailed session conversation
- Brushing UI refinement with single-select brushing and translucent pixel view

### Changed
- Comprehensive type safety improvements with proper type guards for `ClaudeMessage` union type
- Extracted `toolIconUtils.ts` and refactored `toolSummaries.ts` for reduced complexity
- Memoized tool frequency calculations to prevent unnecessary re-renders

### Fixed
- React "Rule of Hooks" violation in `App.tsx`
- Production build failures caused by missing Aptabase environment variables
- Infinite loading when switching sessions from Board view via optimistic store updates

## [1.5.2] - 2026-02-21

### Added

- Update Notes in Modal: Auto-update modal now shows release name and release notes from updater metadata.
- One-click Issue Report from Update Failure: Failure state now opens the feedback modal with updater diagnostics prefilled for faster bug reporting.

### Changed

- Updater Stage UX: Download, install, and restart stages are separated and reflected in UI states for clearer progress feedback.

### Fixed

- Updater Error Mapping: Distinguishes install-stage and restart-stage failures to avoid misleading `Download failed` messages after successful payload download.
- Release Workflow Auth: Split GitHub token usage between main repository and tap repository access in updater release workflow.

## [1.0.0-beta.4] - 2025-12-21

### Added

- Global Aggregated Dashboard: View aggregated statistics across all projects in a single dashboard
- Accurate Session Time Calculation: Session duration now calculated precisely from message timestamps
- Accurate Pricing Information: Token usage cost calculation with accurate pricing model
- Linux Build Support: Added comprehensive Linux build support with cross-platform automation
- Unit Tests: Added Vitest unit tests for tauri.conf.json validation and importability
- Update Check Caching: Added update check result caching utility and force update check feature

### Changed

- Default Language: Changed default language from Korean to English for better international accessibility
- Search Performance: Optimized search performance for large JSONL files with improved indexing
- JSONL Loading Optimization: Analyzed and optimized batch size for better loading performance
- Build System: Enhanced build system with multi-package-manager support

### Fixed

- Complete i18n Coverage: Removed all hardcoded Korean text that was ignoring language settings
- Auto Language Detection: App automatically detects and displays in user's system language on first launch
- Security Patches: Applied critical security patches and code quality improvements

## [1.0.0-beta.3] - 2025-07-03

### Added
- Multi-language support: 5 languages (Korean, English, Japanese, Simplified/Traditional Chinese)
- Feedback system: Category-based feedback submission with GitHub integration
- Language selection menu: Real-time language switching in settings

### Changed
- File reading performance improvements with file size estimation
- Library consolidation: Unified syntax highlighting library
- README simplified: 46% reduction focused on core features

## [1.0.0-beta.2] - 2025-07-02

### Added
- Analytics Dashboard: Usage patterns, token usage, activity heatmap
- Auto-update system: Priority-based update notifications
- Thinking content display: Formatted Claude thinking process

### Changed
- Pagination: Fast initial loading with 100-message batches
- HeadlessUI replaced with Radix UI
- Lucide React icon library adopted

## [1.0.0-beta.1] - 2025-06-30

### Added
- Project/session browser: Hierarchical tree structure for Claude Code conversations
- Full-text search across all conversation history
- Syntax highlighting for all programming languages
- Token usage statistics: Per-project, per-session analysis and visualization
- Dark mode support: Dark, light, and system mode
- Virtual scrolling for large message lists
- Image rendering support
- Diff viewer for file changes
