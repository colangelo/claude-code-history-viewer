"""Tests for the journal distiller's day windowing.

Run: `just distill-test` (or
`uv run --with pytest --with requests pytest scripts/test_cchv_distill.py -q`).

Everything here is offline: the hub is a stub, and no LLM is reachable. What is
under test is which *window* the distiller asks for and what it does when that
window turns out to be empty — the two halves of #35 that live in this script
rather than in the hub.
"""

from __future__ import annotations

import hashlib
import importlib.util
import json
import re
import sys
from datetime import datetime, timezone
from pathlib import Path

import pytest

REPO = Path(__file__).resolve().parent.parent


def _load():
    """Import `cchv-distill.py`, whose hyphen makes it unimportable by name."""
    spec = importlib.util.spec_from_file_location(
        "cchv_distill", REPO / "scripts" / "cchv-distill.py"
    )
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    # Register BEFORE exec: `@dataclass` resolves its class's module out of
    # `sys.modules`, so a module executed while absent from it dies with an
    # opaque `'NoneType' object has no attribute '__dict__'`.
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


d = _load()


@pytest.fixture(autouse=True)
def _no_real_claude(monkeypatch):
    """No test may start a real `claude -p`: a routing slip would send a model call.

    Tests that exercise the subprocess path patch `subprocess.run` themselves,
    which replaces this guard for that test.
    """
    real = d.subprocess.run

    def guard(cmd, *a, **k):
        if cmd and cmd[0] == "claude":
            raise AssertionError("a test reached a real claude -p")
        return real(cmd, *a, **k)

    monkeypatch.setattr(d.subprocess, "run", guard)


def test_day_start_hour_matches_the_hub() -> None:
    """The hub groups the sessions; this script windows their messages.

    If the two constants drift, every group is distilled from a window that is
    not the window it was grouped by — and nothing fails, it just quietly
    summarizes the wrong hours. So the constant is asserted against its source
    rather than commented next to it.
    """
    src = (REPO / "crates" / "hub" / "src" / "journal.rs").read_text()
    m = re.search(r"pub\(crate\) const DAY_START_HOUR: i32 = (\d+);", src)
    assert m, "DAY_START_HOUR not found in journal.rs — did it move or get renamed?"
    assert d.DAY_START_HOUR == int(m.group(1))


def test_journal_today_folds_the_way_the_hub_does() -> None:
    """The forward horizon is measured from the logical day, not the calendar.

    Between midnight and the fold hour these differ, and that is exactly when
    the nightly tick runs.
    """
    def at(stamp: str) -> datetime:
        return datetime.fromisoformat(stamp).replace(tzinfo=timezone.utc)

    assert d.journal_today(at("2026-08-21T00:46:00")).isoformat() == "2026-08-20"
    assert d.journal_today(at("2026-08-21T03:59:59")).isoformat() == "2026-08-20"
    assert d.journal_today(at("2026-08-21T04:00:00")).isoformat() == "2026-08-21"
    assert d.journal_today(at("2026-08-21T23:30:00")).isoformat() == "2026-08-21"


def test_forward_horizon_anchor_matches_the_hub() -> None:
    """The tick's window and the health check's window must be the same window.

    `/v1/healthz/journal` pages when in-horizon groups sit undrained. If its
    anchor and this script's anchor disagree, it pages for groups the tick will
    never pick up — silently, since both halves still "work". So the hub's
    anchor is asserted against its source, like `DAY_START_HOUR` above.
    """
    src = (REPO / "crates" / "hub" / "src" / "health.rs").read_text()
    m = re.search(
        r"fn horizon_from\([^)]*\) -> NaiveDate \{(.*?)\n\}", src, re.DOTALL
    )
    assert m, "horizon_from not found in health.rs — did it move or get renamed?"
    body = " ".join(m.group(1).split())
    assert body == (
        "(now - chrono::Duration::hours(i64::from(day_start_hour))).date_naive() "
        "- chrono::Duration::days(i64::from(within_days))"
    ), (
        "the hub's journal-health horizon anchor changed. If it no longer folds "
        "by DAY_START_HOUR before subtracting the window, it disagrees with "
        f"journal_today() here and the check pages for undoable work. Body: {body!r}"
    )


def test_day_window_is_half_open_and_shifted() -> None:
    assert d.day_window("2026-08-19") == (
        "2026-08-19T04:00:00Z",
        "2026-08-20T04:00:00Z",
    )


class StubHub:
    """Records the query params of every message fetch, returns one message."""

    def __init__(self, text: str = "hello") -> None:
        self.calls: list[tuple[int, tuple[str, str] | None]] = []
        self.text = text

    def session_messages(self, session_id: int, window=None):
        self.calls.append((session_id, window))
        if not self.text:
            return []
        return [
            {
                "role": "user",
                "is_sidechain": False,
                # The hub always returns the key (#84 C3); null is "no signal".
                "cwd": None,
                "content": [{"type": "text", "text": self.text}],
            }
        ]


def test_build_transcript_requests_only_the_group_day() -> None:
    """The bug in one assertion.

    Unwindowed, a session running from the 19th into the 20th delivered all of
    its messages to the 19th's distillation, and the 60/40 head-tail truncation
    guaranteed the 20th survived into the prompt.
    """
    hub = StubHub()
    text = d.build_transcript(hub, [11, 22], "2026-08-19")

    assert [sid for sid, _ in hub.calls] == [11, 22]
    for _, window in hub.calls:
        assert window == ("2026-08-19T04:00:00Z", "2026-08-20T04:00:00Z")
    assert "hello" in text


def test_empty_day_yields_a_skip_and_no_llm_call() -> None:
    """A group whose window holds nothing usable must not reach the model.

    Group membership counts every message; the transcript drops sidechains. A
    day that is all sidechain therefore groups but does not summarize.
    """

    class ExplodingLLM:
        model = "should-not-be-called"

        def __getattr__(self, name):  # pragma: no cover - only on failure
            raise AssertionError(f"the LLM was consulted ({name}) for an empty day")

    posted: list[dict] = []

    class PostingHub(StubHub):
        def post_entry(self, payload):
            posted.append(payload)

    hub = PostingHub(text="")
    llm = ExplodingLLM()
    group = {
        "entry_date": "2026-08-19",
        "project_path": "/w/p",
        "session_ids": [11],
        "as_of": None,
    }
    assert d.process_group(hub, group, llm, dry_run=False) is True
    assert len(posted) == 1
    assert posted[0]["status"] == "skip"


def test_session_messages_pages_on_the_windowed_total() -> None:
    """The paging loop must terminate on the filtered count, not the session's.

    `X-Total-Count` is windowed when a bound is sent (the hub guarantees it), so
    a loop reading the session total would page past the end of the window.
    """

    class Resp:
        def __init__(self, page, total):
            self._page = page
            self.headers = {"X-Total-Count": str(total)}

        def json(self):
            return self._page

    seen: list[dict] = []

    class FakeHub(d.Hub):
        def get(self, path, **params):
            seen.append(params)
            offset = params["offset"]
            # 3 messages in the window; the session holds many more.
            page = [{"i": i} for i in range(offset, min(offset + 500, 3))]
            return Resp(page, 3)

    hub = FakeHub(url="http://stub", token="t")
    msgs = hub.session_messages(7, window=("A", "B"))
    assert len(msgs) == 3
    assert len(seen) == 1, "one page covers the window; it must not keep asking"
    assert seen[0]["from"] == "A" and seen[0]["to"] == "B"


def test_a_failed_tick_record_never_costs_the_run() -> None:
    """The tick record is telemetry about the work, not the work.

    A tick that reached the hub, got a work list, and then failed to record
    itself must still distill. Losing one datapoint in a health endpoint is
    strictly better than losing an hour — and on a sleeping host, a wake — of
    journal entries.
    """
    import requests

    class BrokenHub(d.Hub):
        def __post_init__(self) -> None:
            pass

        def post_tick(self, mode, groups_pending):  # exercise the real body
            self.session = _RaisingSession()
            return d.Hub.post_tick(self, mode, groups_pending)

    class _RaisingSession:
        def post(self, *a, **k):
            raise requests.ConnectionError("hub down")

    hub = BrokenHub(url="http://stub", token="t")
    # No exception escapes: the caller in main() is not guarded, by design.
    hub.post_tick("forward", 3)


def test_tick_record_states_its_mode_and_work_list_size() -> None:
    """An idle tick is recorded too — it is the one whose absence must show.

    `groups_pending` is captured before any LLM call, so it describes the work
    list the tick picked up, not the work it finished.
    """
    sent: list[dict] = []

    class Resp:
        status_code = 200
        text = "{}"

    class RecordingSession:
        headers: dict = {}

        def post(self, url, json, timeout):
            sent.append({"url": url, "body": json})
            return Resp()

    class FakeHub(d.Hub):
        def __post_init__(self) -> None:
            self.session = RecordingSession()

    hub = FakeHub(url="http://stub", token="t")
    hub.post_tick("forward", 0)
    hub.post_tick("backfill", 12)
    hub.post_tick("paused", 0, reason="maintenance")

    assert [s["url"] for s in sent] == ["http://stub/v1/journal/ticks"] * 3
    # #40: the record also says WHICH distiller copy ticked — the release its
    # script was cut at and the blob id of the file that ran — so the hub can
    # report it and a reader need not ssh in and `cmp`.
    blob = d.script_blob_id()
    assert sent[0]["body"] == {
        "mode": "forward",
        "groups_pending": 0,
        "distiller_version": d.DISTILL_VERSION,
        "distiller_blob": blob,
    }
    assert sent[1]["body"] == {
        "mode": "backfill",
        "groups_pending": 12,
        "distiller_version": d.DISTILL_VERSION,
        "distiller_blob": blob,
    }
    assert sent[2]["body"] == {
        "mode": "paused",
        "groups_pending": 0,
        "reason": "maintenance",
        "distiller_version": d.DISTILL_VERSION,
        "distiller_blob": blob,
    }


def test_dry_run_records_no_tick() -> None:
    """`--dry-run` writes nothing, and a dry run drains nothing.

    Pinned by reading `main()`: the call is guarded, and the guard is the whole
    reason a dry run cannot inflate the liveness signal.
    """
    src = (REPO / "scripts" / "cchv-distill.py").read_text(encoding="utf-8")
    guard = re.search(
        r"if not args\.dry_run:\s*\n\s*hub\.post_tick\(", src
    )
    assert guard, (
        "main() must guard the tick record with `if not args.dry_run:` — "
        "without it a --dry-run reports a tick that drained nothing"
    )


# ---------------------------------------------------------------------------
# identity (#40): an installed script is a COPY, and a copy that says nothing
# about itself let a Jul-24 build run for hours behind a green main.
# ---------------------------------------------------------------------------


def test_script_blob_id_is_the_git_blob_id() -> None:
    """`script_blob_id()` must equal `git hash-object` on the same file.

    That equality is the whole value: the logged id can be compared against
    `git rev-parse <rev>:scripts/cchv-distill.py` by anyone with the repo,
    without touching the host. sha256 would be just as exact and comparable to
    nothing git prints.
    """
    import subprocess

    path = REPO / "scripts" / "cchv-distill.py"
    expected = subprocess.run(
        ["git", "hash-object", str(path)], capture_output=True, text=True, check=True
    ).stdout.strip()
    got = d.script_blob_id()
    assert re.fullmatch(r"[0-9a-f]{40}", got), got
    assert got == expected


def test_distill_version_is_the_release_version() -> None:
    """`DISTILL_VERSION` is a `just sync-version` target, not a hand-bumped
    constant: it must equal package.json's version or the release recipe has
    drifted (this is the check that fails BEFORE the release does)."""
    import json as _json

    pkg = _json.loads((REPO / "package.json").read_text(encoding="utf-8"))
    assert d.DISTILL_VERSION == pkg["version"]
    # The marker sync-version.cjs anchors on. Reformat it and the sync silently
    # stops — so the marker itself is pinned here.
    src = (REPO / "scripts" / "cchv-distill.py").read_text(encoding="utf-8")
    assert re.search(
        r'^DISTILL_VERSION = "\d+\.\d+\.\d+"  # sync-version$', src, re.M
    ), "DISTILL_VERSION line must keep the exact `# sync-version` marker form"


def test_first_log_line_names_the_running_copy(monkeypatch, capsys) -> None:
    """Before any hub call, in any mode, the log names version + blob + mode.

    Pinned on --dry-run specifically: a run that dies on secrets resolution
    must still have said who it was, so the line comes before resolve_token().
    """
    # Make every later step fail fast and loudly if reached, so the assertion
    # is about ORDER: identity first, secrets second.
    def boom(*a, **k):
        raise RuntimeError("reached secrets before announcing identity")

    monkeypatch.setattr(d, "resolve_token", boom)
    monkeypatch.setattr(d, "resolve_aiproxy_key", boom)
    monkeypatch.setattr(sys, "argv", ["cchv-distill", "--dry-run", "--backend", "claude"])
    with pytest.raises(RuntimeError):
        d.main()
    lines = [l for l in capsys.readouterr().err.splitlines() if "[cchv-distill " in l]
    assert lines, "nothing logged"
    first = lines[0]
    blob12 = d.script_blob_id()[:12]
    assert f"cchv-distill {d.DISTILL_VERSION} blob={blob12} mode=dry-run" in first, first


if __name__ == "__main__":  # pragma: no cover
    raise SystemExit(pytest.main([__file__, "-q"]))


# --- open-question threads (#15) ------------------------------------------------


def test_prompt_offers_threads_as_data_with_their_numbers() -> None:
    threads = [{"thread_id": 12, "question": "why is\n  X slow", "last_seen": "2026-10-08"}]
    prompt = d.build_prompt("2026-10-10", "/w/p", "TRANSCRIPT", threads)
    assert "<open_threads>\nT12 (last seen 2026-10-08): why is X slow\n</open_threads>" in prompt
    assert '"continues"' in prompt and '"resolved"' in prompt
    # The transcript still comes first, the schema after the threads.
    assert prompt.index("TRANSCRIPT") < prompt.index("<open_threads>") < prompt.index('"status"')


def test_prompt_without_threads_says_so() -> None:
    prompt = d.build_prompt("2026-10-10", "/w/p", "TRANSCRIPT", [])
    assert "<open_threads>" not in prompt
    assert d.NO_THREADS_TEXT in prompt


def test_thread_links_turn_model_slips_into_new_threads() -> None:
    entry = {
        "open_questions": [
            "plain string",
            {"q": "continues 12", "continues": "T12"},
            {"q": "not offered", "continues": 99},
            {"q": "also resolved", "continues": 13},
            {"question": "alt key", "continues": 14},
        ],
        "resolved": [13, "15", True],
    }
    questions, links, resolved = d.thread_links(entry, {12, 13, 14, 15})
    assert questions == ["plain string", "continues 12", "not offered", "also resolved", "alt key"]
    assert links == [None, 12, None, None, 14]
    assert resolved == [15]  # 13 was both continued and resolved; True is no id


def test_validate_accepts_both_question_shapes_and_rejects_others() -> None:
    base = {"status": "entry", "headline": "h", "summary": "s", "topics": ["a", "b", "c"]}
    assert d.validate({**base, "open_questions": ["x", {"q": "y", "continues": None}]}) is None
    assert d.validate({**base, "open_questions": [{"continues": 3}]}) is not None
    assert d.validate({**base, "open_questions": [], "resolved": "12"}) is not None


def test_process_group_posts_links_for_offered_threads(monkeypatch) -> None:
    seen: dict = {}

    def fake_generate(llm, entry_date, project, transcript, threads, route=None):
        seen["threads"] = threads
        return {
            "status": "entry",
            "headline": "h",
            "summary": "s",
            "topics": ["a", "b", "c"],
            "open_questions": [{"q": "again", "continues": 12}, {"q": "new", "continues": None}],
            "resolved": [13],
        }, "m", None

    monkeypatch.setattr(d, "generate", fake_generate)
    posted: list[dict] = []

    class ThreadHub(StubHub):
        def open_threads(self, project_path, before, **kw):
            assert (project_path, before) == ("/w/p", "2026-10-10")
            return [{"thread_id": 12, "question": "q12"}, {"thread_id": 13, "question": "q13"}]

        def post_entry(self, payload):
            posted.append(payload)

    class Model:
        model = "m"
        routing = d.Routing(model="m")  # no markers, no terms: routes general

    group = {"entry_date": "2026-10-10", "project_path": "/w/p", "session_ids": [11], "as_of": None}
    assert d.process_group(ThreadHub(), group, Model(), dry_run=False) is True
    assert [t["thread_id"] for t in seen["threads"]] == [12, 13]
    assert posted[0]["open_questions"] == ["again", "new"]
    assert posted[0]["open_question_threads"] == [12, None]
    assert posted[0]["resolved_threads"] == [13]


def test_open_threads_failure_never_costs_the_entry(monkeypatch) -> None:
    hub = d.Hub(url="http://127.0.0.1:9", token="t")

    def boom(*a, **k):
        raise d.requests.HTTPError("404 Not Found")

    monkeypatch.setattr(hub, "get", boom)
    assert hub.open_threads("/w/p", "2026-10-10") == []


# --- protected routing (openspec/changes/distill-protected-routing) ------------
#
# Markers and terms below are made up: the real ones live in the routing file
# outside the repo, so a client name never enters this public fork.

ENTRY_JSON = '{"status": "entry", "headline": "h", "summary": "s", "topics": ["a", "b", "c"]}'


def _routing(tmp_path, body: str):
    f = tmp_path / "distill-routing.toml"
    f.write_text(body)
    return d.load_routing(f)


ROUTING_TOML = """
[protected]
model = "claude-haiku-5-5"
path_markers = ["/_clientx/", "/Clientx-Ops"]
content_terms = ["clientx.example", "BuildThing"]
"""


def test_routing_file_is_read(tmp_path) -> None:
    r = _routing(tmp_path, ROUTING_TOML)
    assert not r.protect_all
    assert r.model == "claude-haiku-5-5"


def test_path_marker_protects_on_any_host_case_insensitively(tmp_path) -> None:
    r = _routing(tmp_path, ROUTING_TOML)
    assert r.is_protected("/Users/ac/_sync/dev/_clientx/repo", "hello")
    assert r.is_protected("/home/agent/_CLIENTX/repo", "hello")
    assert r.is_protected("/Users/ac/x/clientx-ops/tool", "hello")
    assert not r.is_protected("/Users/ac/_sync/dev/other", "hello")


def test_content_term_protects_a_group_outside_the_markers(tmp_path) -> None:
    r = _routing(tmp_path, ROUTING_TOML)
    assert r.is_protected("/Users/ac/_sync/dev/other", "see https://CLIENTX.example/x")
    assert r.is_protected("/Users/ac/_sync/dev/other", "the buildthing job")


@pytest.mark.parametrize("body", [None, "not = [valid", "[protected]\npath_markers = []\n"])
def test_missing_or_invalid_routing_protects_everything(tmp_path, body) -> None:
    f = tmp_path / "distill-routing.toml"
    if body is not None:
        f.write_text(body)
    r = d.load_routing(f)
    assert r.protect_all and r.reason
    assert r.model == d.FALLBACK_PROTECTED_MODEL
    assert r.is_protected("/anything", "anything")


def _llm(routing, backend="aiproxy", model="gpt-6.1-sol"):
    return d.LLM(backend=backend, model=model, effort="low", routing=routing)


def test_protected_group_goes_to_claude_with_the_exact_id(tmp_path, monkeypatch) -> None:
    calls = []
    monkeypatch.setattr(d, "_aiproxy_generate", lambda *a: pytest.fail("GPT was called"))
    monkeypatch.setattr(
        d, "_claude_generate",
        lambda model, prompt, direct=False: calls.append((model, direct)) or (ENTRY_JSON, {"claude-haiku-5-5"}),
    )
    llm = _llm(_routing(tmp_path, ROUTING_TOML))
    entry, served, _ = d.generate(llm, "2026-10-20", "/Users/ac/_sync/dev/_clientx/r", "hi", [])
    assert calls == [("claude-haiku-5-5", True)]
    assert entry["status"] == "entry" and served == "claude-haiku-5-5"


def test_general_group_goes_to_the_general_backend(tmp_path, monkeypatch) -> None:
    monkeypatch.setattr(d, "_claude_generate", lambda *a, **k: pytest.fail("claude was called"))
    monkeypatch.setattr(d, "_aiproxy_generate", lambda llm, prompt: (ENTRY_JSON, "gpt-6.1-sol"))
    llm = _llm(_routing(tmp_path, ROUTING_TOML))
    _, served, _ = d.generate(llm, "2026-10-20", "/Users/ac/_sync/dev/other", "hi", [])
    assert served == "gpt-6.1-sol"


def test_threads_count_toward_the_content_match(tmp_path, monkeypatch) -> None:
    monkeypatch.setattr(d, "_aiproxy_generate", lambda *a: pytest.fail("GPT was called"))
    monkeypatch.setattr(d, "_claude_generate", lambda m, p, direct=False: (ENTRY_JSON, {m}))
    llm = _llm(_routing(tmp_path, ROUTING_TOML))
    threads = [{"thread_id": 1, "question": "ask BuildThing about the mirror"}]
    _, served, _ = d.generate(llm, "2026-10-20", "/w/other", "hi", threads)
    assert served == "claude-haiku-5-5"


@pytest.mark.parametrize("usage", [set(), {"claude-haiku-5-5", "gpt-6.1-sol"}, {"claude-fable-5-dd-x"}])
def test_guard_refuses_a_protected_result_from_any_other_model(tmp_path, monkeypatch, usage) -> None:
    monkeypatch.setattr(d, "_claude_generate", lambda m, p, direct=False: (ENTRY_JSON, usage))
    llm = _llm(_routing(tmp_path, ROUTING_TOML))
    with pytest.raises(d.Refused):
        d.generate(llm, "2026-10-20", "/x/_clientx/r", "hi", [])


def test_a_refused_group_is_not_posted(tmp_path, monkeypatch) -> None:
    monkeypatch.setattr(d, "_claude_generate", lambda m, p, direct=False: (ENTRY_JSON, {"other"}))
    posted: list[dict] = []

    class PostingHub(StubHub):
        def open_threads(self, project_path, before, **kw):
            return []

        def post_entry(self, payload):
            posted.append(payload)

    group = {"entry_date": "2026-10-20", "project_path": "/x/_clientx/r", "session_ids": [11], "as_of": None}
    with pytest.raises(d.Refused):
        d.process_group(PostingHub(), group, _llm(_routing(tmp_path, ROUTING_TOML)), dry_run=False)
    assert posted == []


def test_stored_model_is_the_serving_model(tmp_path, monkeypatch) -> None:
    monkeypatch.setattr(d, "_aiproxy_generate", lambda llm, prompt: (ENTRY_JSON, "gpt-6.1-sol-2026"))
    posted: list[dict] = []

    class PostingHub(StubHub):
        def open_threads(self, project_path, before, **kw):
            return []

        def post_entry(self, payload):
            posted.append(payload)

    group = {"entry_date": "2026-10-20", "project_path": "/w/other", "session_ids": [11], "as_of": None}
    assert d.process_group(PostingHub(), group, _llm(_routing(tmp_path, ROUTING_TOML)), dry_run=False)
    assert posted[0]["model"] == "gpt-6.1-sol-2026"


def test_direct_claude_call_strips_proxy_env_and_reports_model_usage(monkeypatch) -> None:
    monkeypatch.setenv("ANTHROPIC_BASE_URL", "https://proxy.invalid")
    monkeypatch.setenv("ANTHROPIC_AUTH_TOKEN", "x")
    seen = {}

    def fake_run(cmd, **kw):
        seen["cmd"], seen["env"] = cmd, kw.get("env")
        out = d.json.dumps({"result": "ok", "modelUsage": {"claude-haiku-5-5": {}}})
        return d.subprocess.CompletedProcess(cmd, 0, stdout=out, stderr="")

    monkeypatch.setattr(d.subprocess, "run", fake_run)
    result, served = d._claude_generate("claude-haiku-5-5", "p", direct=True)
    assert (result, served) == ("ok", {"claude-haiku-5-5"})
    assert seen["cmd"][:2] == ["claude", "-p"]
    assert seen["cmd"][seen["cmd"].index("--model") + 1] == "claude-haiku-5-5"
    # B-1: a persisted print-mode session would re-archive the protected prompt.
    assert "--no-session-persistence" in seen["cmd"]
    assert "ANTHROPIC_BASE_URL" not in seen["env"] and "ANTHROPIC_AUTH_TOKEN" not in seen["env"]


@pytest.fixture
def health_run(monkeypatch):
    def prepare(batches, *argv, failures=(), step_secs=0):
        calls: dict = {"pending": [], "ticks": [], "processed": []}
        remaining = iter(batches)
        clock = [0.0]

        class FakeHub:
            def pending(self, from_date, limit):
                calls["pending"].append((from_date, limit))
                return next(remaining, [])

            def post_tick(self, mode, groups_pending, reason=None):
                calls["ticks"].append((mode, groups_pending, reason))

        hub = FakeHub()
        calls["hub"] = hub
        monkeypatch.setattr(d, "Hub", lambda *a, **kw: hub)
        monkeypatch.setattr(d, "resolve_token", lambda: "synthetic-test-token")
        monkeypatch.setattr(d, "resolve_client_token", lambda: None)
        monkeypatch.setattr(d, "load_routing", lambda *a, **kw: d.Routing(model="test"))
        monkeypatch.setattr(d.time, "monotonic", lambda: clock[0])

        def process(hub, group, llm, dry_run):
            calls["processed"].append(group["id"])
            clock[0] += step_secs
            return group["id"] not in failures

        monkeypatch.setattr(d, "process_group", process)
        monkeypatch.setattr(sys, "argv", ["cchv-distill", "--backend", "claude", *argv])
        return calls

    return prepare


def test_health_forward_drains_more_than_one_page_and_records_one_tick(health_run):
    calls = health_run([[{"id": i} for i in range(50)],
                        [{"id": i} for i in range(50, 85)], []])
    assert d.main() == 0
    assert calls["processed"] == list(range(85))
    assert len(calls["pending"]) == 3
    assert {limit for _, limit in calls["pending"]} == {50}
    assert calls["ticks"] == [("forward", 50, None)]


def test_health_forward_stops_when_a_batch_makes_no_progress(health_run):
    calls = health_run([[{"id": 1}, {"id": 2}]], failures=(1, 2))
    assert d.main() == 1
    assert calls["processed"] == [1, 2]
    assert len(calls["pending"]) == 1


def test_health_forward_stops_before_starting_work_after_budget(health_run):
    calls = health_run([[{"id": 1}, {"id": 2}]], "--budget-secs", "10", step_secs=10)
    assert d.main() == 0
    assert calls["processed"] == [1]
    assert len(calls["pending"]) == 1


@pytest.mark.parametrize("mode", ["--backfill", "--dry-run"])
def test_health_backfill_and_dry_run_keep_one_bounded_page(health_run, mode):
    calls = health_run([[{"id": 1}], [{"id": 2}]], mode)
    assert d.main() == 0
    assert calls["processed"] == [1]
    assert len(calls["pending"]) == 1
    assert calls["ticks"] == ([("backfill", 1, None)] if mode == "--backfill" else [])


def test_health_pause_never_resolves_model_or_client_credentials_or_reads_pending(health_run, monkeypatch):
    calls = health_run([], "--pause", "--reason", "maintenance")

    def forbidden(*a, **kw):
        raise AssertionError("pause reached model, client credential, or pending")

    monkeypatch.setattr(d, "LLM", forbidden)
    monkeypatch.setattr(d, "resolve_client_token", forbidden)
    monkeypatch.setattr(calls["hub"], "pending", forbidden)
    assert d.main() == 0
    assert calls["ticks"] == [("paused", 0, "maintenance")]
    assert calls["processed"] == []


def test_health_pause_failure_is_not_success(health_run, monkeypatch):
    real_hub = d.Hub
    calls = health_run([], "--pause", "--reason", "maintenance")
    monkeypatch.setattr(d, "Hub", real_hub)
    sent = []

    class RefusedResponse:
        status_code = 400
        text = "paused is not supported by this hub"

    def refused(self, url, **kwargs):
        sent.append(kwargs["json"])
        return RefusedResponse()

    monkeypatch.setattr(d.requests.Session, "post", refused)
    assert d.main() == 1
    assert calls["pending"] == []
    assert len(sent) == 1 and sent[0]["mode"] == "paused"


@pytest.mark.parametrize("argv", [
    ["--pause"],
    ["--pause", "--reason", " "],
    ["--pause", "--reason", "x" * 501],
    ["--reason", "maintenance"],
    ["--pause", "--reason", "maintenance", "--dry-run"],
    ["--budget-secs", "0"],
])
def test_health_invalid_run_options_fail_before_credentials(health_run, monkeypatch, argv):
    health_run([], *argv)

    def forbidden(*a, **kw):
        raise AssertionError("invalid options resolved credentials")

    monkeypatch.setattr(d, "resolve_token", forbidden)
    with pytest.raises(SystemExit) as exc:
        d.main()
    assert exc.value.code == 2


def _capture_claude(monkeypatch) -> dict:
    seen: dict = {}

    def fake_run(cmd, **kw):
        seen["cmd"], seen["env"] = cmd, kw.get("env")
        out = d.json.dumps({"result": "ok", "modelUsage": {"m": {}}})
        return d.subprocess.CompletedProcess(cmd, 0, stdout=out, stderr="")

    monkeypatch.setattr(d.subprocess, "run", fake_run)
    return seen


@pytest.mark.parametrize("direct", [True, False])
def test_claude_call_runs_without_claude_ai_connectors(tmp_path, monkeypatch, direct) -> None:
    """ac a1103-08 / security #56: no claude.ai connector loads in a distiller
    call, on either route. The env switch always; the fleet's settings file too
    when it exists."""
    settings = tmp_path / "direct-noconnectors.settings.json"
    settings.write_text('{"env":{"ENABLE_CLAUDEAI_MCP_SERVERS":"false"}}')
    monkeypatch.setattr(d, "NO_CONNECTORS_SETTINGS", settings)
    monkeypatch.setenv("ENABLE_CLAUDEAI_MCP_SERVERS", "true")
    seen = _capture_claude(monkeypatch)
    d._claude_generate("m", "p", direct=direct)
    assert seen["env"]["ENABLE_CLAUDEAI_MCP_SERVERS"] == "false"
    assert seen["cmd"][seen["cmd"].index("--settings") + 1] == str(settings)


def test_claude_call_without_the_settings_file_still_disables_connectors(tmp_path, monkeypatch) -> None:
    monkeypatch.setattr(d, "NO_CONNECTORS_SETTINGS", tmp_path / "absent.json")
    seen = _capture_claude(monkeypatch)
    d._claude_generate("m", "p", direct=True)
    assert seen["env"]["ENABLE_CLAUDEAI_MCP_SERVERS"] == "false"
    assert "--settings" not in seen["cmd"]


# --- whole-session routing (openspec/changes/distill-route-full-session) -------
#
# Made-up client marker and term, as above. "_clientx" is the folder name; the
# lab twin "_clientxtra" only starts with it and must stay general (C2).

ROUTING_FULL_TOML = """
[protected]
model = "claude-haiku-5-5"
path_markers = ["/_clientx", "/Clientx-Ops"]
content_terms = ["clientx.example", "BuildThing"]
"""

LAB = "/Users/ac/_sync/dev/lab"


def _msg(*items, role="user", sidechain=False, cwd: object = ..., content=None):
    m = {"role": role, "is_sidechain": sidechain,
         "content": content if content is not None else list(items)}
    if cwd is not ...:
        m["cwd"] = cwd
    return m


def _text(t):
    return {"type": "text", "text": t}


class RoutingHub:
    """Per-session messages; records every window it was asked for."""

    def __init__(self, sessions: dict, fail: set | None = None) -> None:
        self.sessions, self.fail, self.windows = sessions, fail or set(), []

    def session_messages(self, session_id, window=None):
        self.windows.append((session_id, window))
        if session_id in self.fail:
            raise d.requests.ConnectionError("hub read failed")
        return self.sessions[session_id]


def _route(tmp_path, sessions, project=LAB, fail=None):
    r = _routing(tmp_path, ROUTING_FULL_TOML)
    hub = RoutingHub(sessions, fail)
    return d.route_group(hub, r, project, list(sessions)), hub


# C2: the segment boundary, one fixture per delimiter, each with a lab twin.
@pytest.mark.parametrize("after", [" next", "`", "'", '"', ": x", "\nnext", ""])
def test_folder_name_as_a_segment_protects_and_its_longer_twin_does_not(tmp_path, after) -> None:
    hit, _ = _route(tmp_path, {1: [_msg(_text(f"look in _clientx{after}"), cwd=None)]})
    assert hit == "text_marker"
    twin, _ = _route(tmp_path, {1: [_msg(_text(f"look in _clientxtra{after}"), cwd=None)]})
    assert twin is None


# M4 (review 3): the boundary is a character class, so prose punctuation and
# wrappers around the name protect; a longer name still does not.
@pytest.mark.parametrize("shape", ["_clientx.", "_clientx.git", "_clientx;", "_clientx!", "_clientx?",
                                   "**_clientx**", "(_clientx)", "<_clientx>", "[_clientx]"])
def test_a_folder_name_in_prose_punctuation_protects(tmp_path, shape) -> None:
    hit, _ = _route(tmp_path, {1: [_msg(_text(f"we worked on {shape} today"), cwd=None)]})
    assert hit == "text_marker"


@pytest.mark.parametrize("twin", ["_clientx-lab", "_clientxx", "_clientxtra.", "my_clientx"])
def test_a_longer_name_stays_general(tmp_path, twin) -> None:
    hit, _ = _route(tmp_path, {1: [_msg(_text(f"we worked on {twin} today"), cwd=None)]})
    assert hit is None


# C3: an absent cwd key protects; a null cwd is no signal.
def test_a_message_without_the_cwd_key_protects(tmp_path) -> None:
    hit, _ = _route(tmp_path, {1: [_msg(_text("neutral"))]})
    assert hit == "cwd_unavailable"


def test_a_null_cwd_is_no_signal(tmp_path) -> None:
    hit, _ = _route(tmp_path, {1: [_msg(_text("neutral"), cwd=None)]})
    assert hit is None


# R9 ruling (security d53f34c, option a): null stays "no signal" because most served
# records carry no cwd (pg1 2026-11-02: 1.90M of 2.02M Claude messages, every Codex,
# pi and opencode message). The folder is still checked through the project path and
# every text and tool value.
def test_r9_with_a_null_cwd_the_project_path_still_protects(tmp_path) -> None:
    r = _routing(tmp_path, ROUTING_FULL_TOML)
    hub = RoutingHub({1: [_msg(_text("neutral"), cwd=None)]})
    assert d.route_group(hub, r, "/Users/ac/_sync/dev/_clientx/repo", [1]) == "path"


def test_r9_with_a_null_cwd_a_folder_in_the_text_still_protects(tmp_path) -> None:
    hit, _ = _route(tmp_path, {1: [_msg(_text("cd /Users/ac/_sync/dev/_clientx/repo"), cwd=None)]})
    assert hit is not None


def test_a_cwd_under_a_marker_protects(tmp_path) -> None:
    hit, _ = _route(tmp_path, {1: [_msg(_text("neutral"), cwd="/Users/ac/_sync/dev/_clientx/repo")]})
    assert hit == "cwd"
    lab, _ = _route(tmp_path, {1: [_msg(_text("neutral"), cwd="/Users/ac/_sync/dev/lab")]})
    assert lab is None


# C4: every outbound string of a general call passes the gate.
def test_the_gate_stops_a_marker_in_an_offered_thread_before_any_send(tmp_path, monkeypatch) -> None:
    sent: list[str] = []

    def record_post(url, json=None, **kw):
        sent.append(d.json.dumps(json))
        raise AssertionError("general backend reached")

    def record_run(cmd, input=None, **kw):
        sent.append(f"{cmd} {input}")
        out = d.json.dumps({"result": ENTRY_JSON, "modelUsage": {"claude-haiku-5-5": {}}})
        return d.subprocess.CompletedProcess(cmd, 0, stdout=out, stderr="")

    monkeypatch.setattr(d.requests, "post", record_post)
    monkeypatch.setattr(d.subprocess, "run", record_run)
    llm = _llm(_routing(tmp_path, ROUTING_FULL_TOML))
    threads = [{"thread_id": 1, "question": "revisit /Users/ac/_sync/dev/_clientx/repo layout"}]
    entry, served, _ = d.generate(llm, "2026-10-20", LAB, "neutral day", threads)
    assert served == "claude-haiku-5-5"
    assert len(sent) == 1 and "claude-haiku-5-5" in sent[0]


def test_a_neutral_general_call_passes_the_gate(tmp_path, monkeypatch) -> None:
    monkeypatch.setattr(d, "_claude_generate", lambda *a, **k: pytest.fail("claude was called"))
    monkeypatch.setattr(d, "_aiproxy_generate", lambda llm, prompt: (ENTRY_JSON, "gpt-6.1-sol"))
    llm = _llm(_routing(tmp_path, ROUTING_FULL_TOML))
    _, served, _ = d.generate(llm, "2026-10-20", LAB, "neutral day", [])
    assert served == "gpt-6.1-sol"


# M2, M5, M6: markers in text, tool results, sidechains, other days.
@pytest.mark.parametrize("message", [
    _msg(_text("please read /Users/ac/_sync/dev/_clientx/repo/README"), cwd=None),
    _msg({"type": "tool_result", "content": "x" * 900 + " /Users/ac/_sync/dev/_clientx/r/a.py"}, cwd=None),
    _msg(_text("Summary: earlier we edited /_clientx/r"), role="assistant", cwd=None),
    _msg({"type": "tool_use", "name": "Read", "input": {"file_path": "/w/_clientx/r/a.py"}}, sidechain=True, cwd=None),
])
def test_a_marker_anywhere_in_the_session_protects(tmp_path, message) -> None:
    hit, _ = _route(tmp_path, {1: [_msg(_text("neutral"), cwd=None), message]})
    assert hit in ("text_marker", "tool_input")


def test_a_peer_message_naming_a_term_protects(tmp_path) -> None:
    peer = _msg(_text("[agent-bell] peer message from the buildthing reviewer: done"), cwd=None)
    hit, _ = _route(tmp_path, {1: [peer]})
    assert hit == "text_term"


# The must-not-protect twin of each shape above: the same shape naming a lab
# folder, and a peer message with no term. (A longer name that only starts with
# the client folder is a twin only for the bare segment form, C2 above: a marker
# with its slash, `/_clientx`, is a plain substring and protects `/_clientxtra/`
# too, a false positive that costs a protected call, never confidentiality.)
@pytest.mark.parametrize("message", [
    _msg(_text("please read /Users/ac/_sync/dev/lab/repo/README"), cwd=None),
    _msg({"type": "tool_result", "content": "x" * 900 + " /Users/ac/_sync/dev/lab/r/a.py"}, cwd=None),
    _msg(_text("Summary: earlier we edited /lab/r"), role="assistant", cwd=None),
    _msg({"type": "tool_use", "name": "Read", "input": {"file_path": "/w/lab/r/a.py"}}, sidechain=True, cwd=None),
    _msg(_text("[agent-bell] peer message from the lab reviewer: done"), cwd=None),
])
def test_the_lab_twin_of_each_shape_stays_general(tmp_path, message) -> None:
    hit, _ = _route(tmp_path, {1: [_msg(_text("neutral"), cwd=None), message]})
    assert hit is None


def test_the_view_reads_the_whole_session_not_the_day(tmp_path) -> None:
    _, hub = _route(tmp_path, {1: [_msg(_text("neutral"), cwd=None)]})
    assert hub.windows == [(1, None)]


# M8: path shapes without a verbatim marker.
@pytest.mark.parametrize("tool_input", [
    {"path": "/Users/ac/_sync/dev", "pattern": "_clientx/**/*.py"},
    {"command": "curl 'http://hub/v1/search?project=%2FUsers%2Fac%2F_clientx%2Frepo'"},
    {"file_path": "C:\\\\Users\\\\ac\\\\_clientx\\\\repo\\\\a.py"},
    {"file_path": "/w/" + "y" * 400 + "/_clientx/r.py"},
])
def test_tool_input_shapes_are_normalized_before_matching(tmp_path, tool_input) -> None:
    hit, _ = _route(tmp_path, {1: [_msg({"type": "tool_use", "name": "Grep", "input": tool_input}, cwd=None)]})
    assert hit == "tool_input"


def test_a_term_only_in_the_cut_middle_protects(tmp_path) -> None:
    long = "a" * 50_000 + " BuildThing " + "b" * 50_000
    hit, _ = _route(tmp_path, {1: [_msg(_text(long), cwd=None)]})
    assert hit == "text_term"


# M9, C7: fail closed, and the next group goes on.
def test_one_unreadable_session_of_two_protects(tmp_path) -> None:
    hit, _ = _route(tmp_path, {1: [_msg(_text("neutral"), cwd=None)], 2: []}, fail={2})
    assert hit == "unreadable"


def test_a_malformed_content_item_protects(tmp_path) -> None:
    hit, _ = _route(tmp_path, {1: [_msg(content=[42, "stray"], cwd=None)]})
    assert hit == "unreadable"


@pytest.mark.parametrize("cap", ["ROUTING_MAX_MESSAGES", "ROUTING_MAX_CHARS"])
def test_a_group_over_the_read_budget_protects(tmp_path, monkeypatch, cap) -> None:
    neutral = {1: [_msg(_text("neutral words"), cwd=None) for _ in range(3)]}
    hit, _ = _route(tmp_path, neutral)
    assert hit is None, "under the default budget the same group is general"
    monkeypatch.setattr(d, cap, 2 if cap == "ROUTING_MAX_MESSAGES" else 20)
    hit, _ = _route(tmp_path, neutral)
    assert hit == "unreadable"


# R9 (security E8 review): only the block types the hub serves are read; any other
# type is a shape the router does not know, so the group is unreadable.
@pytest.mark.parametrize("block", [
    {"type": "image", "source": {"type": "base64", "data": "AAAA"}},
    {"type": "document", "source": {"type": "text", "data": "neutral"}},
    {"type": "redacted_thinking", "data": "opaque"},
    {"type": "tool_addition", "tools": ["Read"]},
    {"type": "tool_removal", "tools": ["Read"]},
    {"type": "fallback", "text": "neutral"},
    # Emitted by history-core's OpenCode parser; the 2026-11-02 pg1 census found it in
    # 11 sessions after the 0.40.0 rescan marked them unreadable.
    {"type": "opencode_step", "reason": "stop", "snapshot": "neutral", "cost": 0.0,
     "tokens": {"input": 1, "output": 2}},
])
def test_r9_a_known_block_type_routes_general(tmp_path, block) -> None:
    hit, _ = _route(tmp_path, {1: [_msg(content=[block], cwd=None)]})
    assert hit is None


@pytest.mark.parametrize("block", [
    {"type": "server_tool_use", "input": {"q": "neutral"}},
    {"type": "Text", "text": "neutral"},
    {"text": "no type at all"},
    {"type": None, "text": "neutral"},
])
def test_r9_an_unknown_block_type_is_unreadable(tmp_path, block) -> None:
    hit, _ = _route(tmp_path, {1: [_msg(content=[block], cwd=None)]})
    assert hit == "unreadable"


def test_a_marker_in_an_opencode_step_protects(tmp_path) -> None:
    block = {"type": "opencode_step", "reason": "stop", "snapshot": "edited /w/_clientx/a.rs", "cost": 0}
    hit, _ = _route(tmp_path, {1: [_msg(content=[block], cwd=None)]})
    assert hit is not None


def test_r9_a_marker_in_a_known_other_block_still_protects(tmp_path) -> None:
    block = {"type": "document", "source": {"type": "text", "data": "/w/_clientx/plan.md"}}
    hit, _ = _route(tmp_path, {1: [_msg(content=[block], cwd=None)]})
    assert hit is not None


def test_a_malformed_group_does_not_stop_the_next(tmp_path) -> None:
    r = _routing(tmp_path, ROUTING_FULL_TOML)
    hub = RoutingHub({1: [_msg(content=[42, "stray"], cwd=None)], 2: [_msg(_text("neutral"), cwd=None)]})
    assert d.route_group(hub, r, LAB, [1]) == "unreadable"
    assert d.route_group(hub, r, LAB, [2]) is None


# C4: the send function itself refuses, on both general backends, for every
# encoded form; a retry resends the same string, so it passes the same check.
@pytest.mark.parametrize("backend", ["aiproxy", "claude"])
def test_the_send_gate_refuses_on_both_general_backends(tmp_path, monkeypatch, backend) -> None:
    monkeypatch.setattr(d, "_aiproxy_generate", lambda *a, **k: pytest.fail("aiproxy reached"))
    monkeypatch.setattr(d, "_claude_generate", lambda *a, **k: pytest.fail("claude reached"))
    llm = _llm(_routing(tmp_path, ROUTING_FULL_TOML), backend=backend, model="haiku")
    for prompt in ["see %2FUsers%2Fac%2F_clientx%2Frepo", "C:\\Users\\ac\\_clientx\\r",
                   "the BUILDTHING job"]:
        with pytest.raises(d.GateHit):
            d._send_general(llm, prompt)


def test_every_capped_part_is_inside_the_view(tmp_path) -> None:
    content = [
        _text("t" * 40), {"type": "thinking", "thinking": "k" * 900},
        {"type": "tool_use", "name": "Bash", "input": {"command": "c" * 700}},
        {"type": "tool_result", "content": [{"type": "text", "text": "r" * 900}]},
        {"type": "tool_result", "content": "s" * 900},
    ]
    f = d.flatten(content)
    assert f.capped and all(any(c in full for full in f.full) for c in f.capped)
    assert d._content_text(content) == "\n".join(f.capped)


# --- routing floor and fingerprint (#84 #13, re-test C6, task 4.2) -------------
#
# The floor lives outside the routing file, in its own record. At start a
# missing, invalid or stale record protects every group; the one command that
# writes it refuses to lower a count unless a narrowing is named.

FLOOR_TOML = """
[protected]
model = "claude-haiku-5-5"
path_markers = ["/_clientx/", "/Clientx-Ops", "clientx-tools", "-Users-ac--sync-dev--clientx"]
content_terms = ["clientx.example", "BuildThing"]
"""


def _floor_paths(tmp_path, body: str = FLOOR_TOML):
    f = tmp_path / "distill-routing.toml"
    f.write_text(body)
    return f, tmp_path / "distill-routing.floor.json"


def test_routing_kinds_split_plain_encoded_and_terms(tmp_path) -> None:
    f, _ = _floor_paths(tmp_path)
    r = d.load_routing(f)
    assert d.routing_kinds(r) == {"plain_path_markers": 3, "encoded_path_markers": 1,
                                  "content_terms": 2}


def test_record_floor_writes_counts_and_fingerprint_mode_600(tmp_path) -> None:
    f, floor = _floor_paths(tmp_path)
    ok, msg = d.record_routing_floor(f, floor)
    assert ok, msg
    rec = json.loads(floor.read_text())
    assert rec["plain_path_markers"] == 3 and rec["encoded_path_markers"] == 1
    assert rec["content_terms"] == 2
    assert rec["sha256"] == hashlib.sha256(f.read_bytes()).hexdigest()
    assert floor.stat().st_mode & 0o777 == 0o600
    assert rec["sha256"] in msg, "the fingerprint is printed for the client's manager"


def test_a_recorded_floor_lets_the_routing_file_through(tmp_path) -> None:
    f, floor = _floor_paths(tmp_path)
    assert d.record_routing_floor(f, floor)[0]
    r = d.load_routing(f, floor=floor)
    assert not r.protect_all, r.reason
    assert not r.is_protected("/Users/ac/_sync/dev/other", "hello")


@pytest.mark.parametrize("floor_body", [None, "not json", '{"sha256": "x"}', "[]"])
def test_a_missing_or_invalid_floor_protects_everything(tmp_path, floor_body) -> None:
    f, floor = _floor_paths(tmp_path)
    if floor_body is not None:
        floor.write_text(floor_body)
    r = d.load_routing(f, floor=floor)
    assert r.protect_all and "floor" in r.reason
    assert r.is_protected("/anything", "anything")


def test_an_edit_after_the_floor_was_recorded_protects_everything(tmp_path) -> None:
    f, floor = _floor_paths(tmp_path)
    assert d.record_routing_floor(f, floor)[0]
    f.write_text(FLOOR_TOML.replace('"BuildThing"', '"BuildThing", "Another"'))
    r = d.load_routing(f, floor=floor)
    assert r.protect_all and "fingerprint" in r.reason


def test_a_count_below_the_floor_protects_everything_even_with_a_matching_hash(tmp_path) -> None:
    f, floor = _floor_paths(tmp_path)
    assert d.record_routing_floor(f, floor)[0]
    rec = json.loads(floor.read_text())
    rec["content_terms"] = 9
    floor.write_text(json.dumps(rec))
    r = d.load_routing(f, floor=floor)
    assert r.protect_all and "content_terms" in r.reason


def test_record_after_a_widening_edit_raises_the_floor(tmp_path) -> None:
    f, floor = _floor_paths(tmp_path)
    assert d.record_routing_floor(f, floor)[0]
    f.write_text(FLOOR_TOML.replace('"BuildThing"', '"BuildThing", "Another"'))
    ok, msg = d.record_routing_floor(f, floor)
    assert ok, msg
    assert json.loads(floor.read_text())["content_terms"] == 3
    assert not d.load_routing(f, floor=floor).protect_all


def test_record_refuses_to_lower_a_count(tmp_path) -> None:
    f, floor = _floor_paths(tmp_path)
    assert d.record_routing_floor(f, floor)[0]
    before = floor.read_text()
    f.write_text(FLOOR_TOML.replace(', "-Users-ac--sync-dev--clientx"', ""))
    ok, msg = d.record_routing_floor(f, floor)
    assert not ok and "encoded_path_markers" in msg
    assert floor.read_text() == before, "a refused record leaves the floor as it was"
    assert d.load_routing(f, floor=floor).protect_all


def test_a_named_narrowing_is_recorded(tmp_path) -> None:
    f, floor = _floor_paths(tmp_path)
    assert d.record_routing_floor(f, floor)[0]
    f.write_text(FLOOR_TOML.replace(', "-Users-ac--sync-dev--clientx"', ""))
    ok, msg = d.record_routing_floor(f, floor, narrowing_approved_by="the client's manager, bell 1")
    assert ok, msg
    rec = json.loads(floor.read_text())
    assert rec["encoded_path_markers"] == 0
    assert rec["narrowing_approved_by"] == "the client's manager, bell 1"
    assert not d.load_routing(f, floor=floor).protect_all


def test_record_refuses_an_invalid_routing_file(tmp_path) -> None:
    f, floor = _floor_paths(tmp_path, "not = [valid")
    ok, msg = d.record_routing_floor(f, floor)
    assert not ok and not floor.exists()


def test_record_command_exits_before_the_hub_or_any_secret(tmp_path, monkeypatch) -> None:
    f, floor = _floor_paths(tmp_path)
    monkeypatch.setattr(d, "ROUTING_FILE", f)
    monkeypatch.setattr(d, "ROUTING_FLOOR_FILE", floor)
    monkeypatch.setattr(d, "Hub", lambda *a, **k: pytest.fail("the hub was reached"))
    monkeypatch.setattr(d, "resolve_token", lambda: pytest.fail("a secret was read"))
    monkeypatch.setattr(d, "resolve_aiproxy_key", lambda: pytest.fail("a secret was read"))
    monkeypatch.setattr(sys, "argv", ["cchv-distill", "--record-routing-floor"])
    assert d.main() == 0
    assert json.loads(floor.read_text())["content_terms"] == 2
    f.write_text(FLOOR_TOML.replace(', "BuildThing"', ""))
    assert d.main() == 2, "lowering without a named narrowing is refused"


def test_the_default_llm_routing_checks_the_floor(tmp_path, monkeypatch) -> None:
    f, floor = _floor_paths(tmp_path)
    monkeypatch.setattr(d, "ROUTING_FILE", f)
    monkeypatch.setattr(d, "ROUTING_FLOOR_FILE", floor)
    llm = d.LLM(backend="aiproxy", model="gpt-6.1-sol", effort="low")
    assert llm.routing.protect_all, "no floor recorded yet"
    assert d.record_routing_floor(f, floor)[0]
    assert not d.LLM(backend="aiproxy", model="gpt-6.1-sol", effort="low").routing.protect_all


# --- thread origin (openspec/changes/distill-thread-origin-filter, #84 #12) ----


class _Resp:
    def __init__(self, body):
        self.body = body

    def json(self):
        return self.body


def _thread_hub(monkeypatch, body):
    hub = d.Hub(url="http://127.0.0.1:9", token="t")
    seen: list[dict] = []
    monkeypatch.setattr(hub, "get", lambda path, **params: seen.append(params) or _Resp(body))
    return hub, seen


GEN = {"thread_id": 1, "question": "g", "origin": "general"}
PROT = {"thread_id": 2, "question": "p", "origin": "protected"}
BARE = {"thread_id": 3, "question": "b"}


def test_general_threads_need_the_echo_and_a_general_origin_each(monkeypatch, capsys) -> None:
    hub, seen = _thread_hub(monkeypatch, {"origin": "general", "threads": [GEN, PROT, BARE]})
    assert [t["thread_id"] for t in hub.open_threads("/w/p", "2026-10-10")] == [1]
    assert seen[-1]["origin"] == "general", "general is the default"
    assert "dropped 2" in capsys.readouterr().err


@pytest.mark.parametrize("body", [
    {"threads": [GEN]},                       # a hub without the filter
    {"origin": "General", "threads": [GEN]},  # echo checked by value (M8 d)
    {"origin": "protected", "threads": [GEN]},
])
def test_no_echo_means_no_threads_for_a_general_call(monkeypatch, body) -> None:
    hub, _ = _thread_hub(monkeypatch, body)
    assert hub.open_threads("/w/p", "2026-10-10", general=True) == []


def test_a_protected_call_gets_every_thread_unfiltered(monkeypatch) -> None:
    hub, seen = _thread_hub(monkeypatch, {"threads": [GEN, PROT, BARE]})
    assert len(hub.open_threads("/w/p", "2026-10-10", general=False)) == 3
    assert seen[-1].get("origin") is None, "Hub.get drops None params: no filter is sent"


def test_generate_reports_the_route_it_ended_on(tmp_path, monkeypatch) -> None:
    monkeypatch.setattr(d, "_aiproxy_generate", lambda llm, prompt: (ENTRY_JSON, "gpt-6.1-sol"))
    monkeypatch.setattr(d, "_claude_generate", lambda m, p, direct=False: (ENTRY_JSON, {m}))
    llm = _llm(_routing(tmp_path, ROUTING_FULL_TOML))
    assert d.generate(llm, "2026-10-20", LAB, "neutral", [])[2] is None
    assert d.generate(llm, "2026-10-20", LAB, "neutral", [], route="cwd")[2] == "cwd"
    gate = [{"thread_id": 1, "question": "see /w/_clientx/r"}]
    assert d.generate(llm, "2026-10-20", LAB, "neutral", gate)[2] == "prompt"


def _route_case(tmp_path, monkeypatch, text, cls):
    """process_group on one group; returns (open_threads kwargs, posted payload)."""
    monkeypatch.setattr(d, "generate", lambda llm, day, project, transcript, threads, route=None:
                        ({"status": "entry", "headline": "h", "summary": "s",
                          "topics": ["a", "b", "c"], "open_questions": []}, "m", cls or route))
    calls: list[dict] = []
    posted: list[dict] = []

    class Hub(StubHub):
        def open_threads(self, project_path, before, **kw):
            calls.append(kw)
            return []

        def post_entry(self, payload):
            posted.append(payload)

    group = {"entry_date": "2026-10-20", "project_path": LAB, "session_ids": [11], "as_of": None}
    assert d.process_group(Hub(text), group, _llm(_routing(tmp_path, ROUTING_FULL_TOML)), dry_run=False)
    return calls[0] if calls else None, posted[0]


def test_process_group_posts_the_route_and_asks_threads_per_route(tmp_path, monkeypatch) -> None:
    kw, p = _route_case(tmp_path, monkeypatch, "neutral", None)
    assert kw == {"general": True} and p["route"] == "general"
    kw, p = _route_case(tmp_path, monkeypatch, "edit /w/_clientx/r", None)
    assert kw == {"general": False} and p["route"] == "protected"
    # M8 e: found general, turned protected at the gate: general-only list, posts protected.
    kw, p = _route_case(tmp_path, monkeypatch, "neutral", "prompt")
    assert kw == {"general": True} and p["route"] == "protected"


def test_a_local_skip_posts_no_route() -> None:
    posted: list[dict] = []

    class Hub(StubHub):
        def post_entry(self, payload):
            posted.append(payload)

    group = {"entry_date": "2026-10-20", "project_path": LAB, "session_ids": [11], "as_of": None}
    assert d.process_group(Hub(text=""), group, object(), dry_run=False)
    assert posted[0]["status"] == "skip" and "route" not in posted[0]


class OriginHub(d.Hub):
    """A hub stand-in that folds threads by origin as the real one does (tested in
    crates/hub/tests/journal_threads_test.rs): general only when every mention is general."""

    def __init__(self, days: dict) -> None:
        super().__init__(url="http://127.0.0.1:9", token="t")
        self.days, self.entries, self.next_id = days, [], 100

    def session_messages(self, session_id, window=None):
        return [{"role": "user", "is_sidechain": False, "cwd": None,
                 "content": [{"type": "text", "text": self.days[session_id]}]}]

    def post_entry(self, payload):
        ids = []
        for link in payload.get("open_question_threads") or []:
            if link is None:
                self.next_id += 1
                link = self.next_id
            ids.append(link)
        self.entries.append({**payload, "ids": ids})

    def get(self, path, **params):
        assert path == "/v1/journal/open-questions"
        threads: dict[int, dict] = {}
        for e in self.entries:
            if e["entry_date"] >= params["before"]:
                continue
            for q, i in zip(e["open_questions"], e["ids"]):
                t = threads.setdefault(i, {"thread_id": i, "general": True,
                                           "last_seen": e["entry_date"]})
                t["question"], t["general"] = q, t["general"] and e.get("route") == "general"
        out = [{**t, "origin": "general" if t["general"] else "protected"} for t in threads.values()]
        body = {"threads": out}
        if params.get("origin") == "general":
            body = {"origin": "general", "threads": [t for t in out if t["origin"] == "general"]}
        return _Resp(body)


@pytest.mark.parametrize("day1, offered", [("edit /w/_clientx/r today", False), ("neutral work", True)])
def test_a_general_day_after_a_protected_day_offers_none_of_its_threads(tmp_path, monkeypatch, day1, offered) -> None:
    """C5 (task 3.4): day 1 protected → day 2's general prompt offers 0 of day 1's threads.
    Twin: day 1 general → day 2 offers them."""
    answer = ('{"status": "entry", "headline": "h", "summary": "s", "topics": ["a", "b", "c"],'
              ' "open_questions": [{"q": "QUESTION-FROM-DAY-ONE", "continues": null}]}')
    prompts: list[str] = []
    monkeypatch.setattr(d, "_claude_generate", lambda m, p, direct=False: (answer, {m}))
    monkeypatch.setattr(d, "_aiproxy_generate", lambda llm, p: prompts.append(p) or (answer, "gpt-6.1-sol"))
    hub = OriginHub({1: day1, 2: "neutral follow-up"})
    llm = _llm(_routing(tmp_path, ROUTING_FULL_TOML))
    for day, sid in (("2026-10-20", 1), ("2026-10-21", 2)):
        group = {"entry_date": day, "project_path": LAB, "session_ids": [sid], "as_of": None}
        assert d.process_group(hub, group, llm, dry_run=False)
    assert ("QUESTION-FROM-DAY-ONE" in prompts[-1]) is offered
    assert hub.entries[1]["route"] == "general"


# --- log hygiene on protected groups (#84 the client's security review #18, review 3 M9) -----
#
# On a protected group no log line or raised message carries a slice of model
# or CLI output: lengths, exit codes, a hash and the class only.

SECRET = "CLIENT-DERIVED-SUMMARY-TEXT quarterly orbit of the northern pipeline"


def _leaks(text: str, secret: str = SECRET, n: int = 9) -> bool:
    """Does `text` hold any substring of `secret` longer than 8 characters?"""
    return any(secret[i:i + n] in text for i in range(len(secret) - n + 1))


def _cp(code=0, stdout="", stderr=""):
    return d.subprocess.CompletedProcess(["claude"], code, stdout=stdout, stderr=stderr)


@pytest.mark.parametrize("proc", [
    _cp(1, stdout=SECRET, stderr=SECRET),                                   # exits non-zero
    _cp(0, stdout=SECRET),                                                  # non-JSON stdout
    _cp(0, stdout=json.dumps({"is_error": True, "result": SECRET})),        # error result
    _cp(0, stdout=json.dumps({"result": SECRET, "modelUsage": {"claude-haiku-5-5": {}}})),  # non-JSON entry
    _cp(0, stdout=json.dumps({"result": json.dumps({  # M9: an invalid entry quoting its topics
        "status": "entry", "headline": "h", "summary": "s", "topics": [SECRET, SECRET + " two"]}),
        "modelUsage": {"claude-haiku-5-5": {}}})),
])
def test_a_protected_group_logs_no_model_or_cli_text(tmp_path, monkeypatch, capsys, proc) -> None:
    monkeypatch.setattr(d.subprocess, "run", lambda *a, **k: proc)
    monkeypatch.setattr(d.time, "sleep", lambda s: None)
    posted: list[dict] = []

    class Hub(StubHub):
        def open_threads(self, project_path, before, **kw):
            return []

        def post_entry(self, payload):
            posted.append(payload)

    group = {"entry_date": "2026-10-20", "project_path": LAB, "session_ids": [11], "as_of": None}
    llm = _llm(_routing(tmp_path, ROUTING_FULL_TOML))
    raised = ""
    try:
        ok = d.process_group(Hub("edit /w/_clientx/r"), group, llm, dry_run=False)
        assert ok is False, "an invalid entry is rejected, not posted"
    except RuntimeError as e:
        raised = str(e)  # main logs it as `ERROR on …: {e}`
    out = capsys.readouterr().err + raised
    assert "class=" in out or raised or "REJECTED" in out
    assert not _leaks(out), out
    assert posted == []


def test_a_protected_post_error_logs_no_hub_echo(monkeypatch) -> None:
    hub = d.Hub(url="http://127.0.0.1:9", token="t")
    r = d.requests.Response()
    r.status_code, r._content = 400, f"unknown status `{SECRET}`".encode()
    monkeypatch.setattr(hub.session, "post", lambda *a, **k: r)
    with pytest.raises(d.requests.HTTPError) as e:
        hub.post_entry({"route": "protected", "status": "entry"})
    assert "400" in str(e.value) and not _leaks(str(e.value))
    with pytest.raises(d.requests.HTTPError) as e:
        hub.post_entry({"route": "general", "status": "entry"})
    assert _leaks(str(e.value)), "a general post keeps the body for debugging"


def test_validate_messages_quote_no_model_text() -> None:
    base = {"status": "entry", "headline": "h", "summary": "s"}
    for entry in ({**base, "topics": [SECRET]}, {**base, "topics": SECRET}, {"status": SECRET}):
        msg = d.validate(entry)
        assert msg and not _leaks(msg), msg


# --- journal read protection (#84 review 3 M2, #19; journal-read-protection-tag)
#
# Fixtures come from the hub's serializer (crates/hub/src/journal.rs,
# `the_distiller_fixture_is_what_the_hub_serializes`), never hand-typed (C4).

SHAPES = json.loads((Path(__file__).parent / "fixtures/journal-read-shapes.json").read_text())
HUB_TAG = SHAPES["tag"]
ROUTING_TAG_TOML = ROUTING_FULL_TOML.replace(
    'content_terms = ["clientx.example", "BuildThing"]',
    f'content_terms = ["clientx.example", "BuildThing", "{HUB_TAG}"]')


def test_the_distiller_tag_is_the_hub_tag_and_the_routing_term_holds_it(tmp_path) -> None:
    assert d.PROTECTION_TAG == HUB_TAG
    r = _routing(tmp_path, ROUTING_TAG_TOML)
    assert any(t in d.normalize(HUB_TAG) for t in r._terms), "the term matches the hub's tag"


def _rows(kind: str, general: bool) -> list:
    rows = SHAPES["browse"] if kind != "search" else SHAPES["search"]["journal"]
    return [r for r in rows if (r["route"] == "general") == general]


def _shape(kind: str, general: bool) -> dict:
    """One content block a lab session's transcript would hold after a journal read."""
    if kind == "report":
        threads = [t for t in SHAPES["report"]["threads"] if (t["origin"] == "general") == general]
        return {"type": "tool_result", "content": json.dumps({"threads": threads})}
    rows = _rows("search" if kind == "search" else "browse", general)
    body = {"journal": rows} if kind == "search" else rows
    if kind == "compact":
        return {"type": "tool_result", "content": json.dumps(body, separators=(",", ":"))}
    if kind == "jq -r summary":
        return {"type": "tool_result", "content": "\n".join(r["summary"] for r in rows) + "\n"}
    if kind == "list of blocks":
        return {"type": "tool_result", "content": [{"type": "text", "text": json.dumps(body)}]}
    if kind == "head-cut preview":
        return {"type": "tool_result", "content": json.dumps(body, indent=2)[:300] + "\n… (truncated)"}
    return {"type": "tool_result", "content": json.dumps(body, indent=2)}  # pretty, search


SHAPE_KINDS = ["pretty", "compact", "jq -r summary", "list of blocks", "head-cut preview", "search", "report"]


@pytest.mark.parametrize("kind", SHAPE_KINDS)
def test_a_lab_day_quoting_a_protected_journal_read_routes_protected(tmp_path, kind) -> None:
    r = _routing(tmp_path, ROUTING_TAG_TOML)
    hit = d.route_group(RoutingHub({1: [_msg(_shape(kind, general=False), cwd=None)]}), r, LAB, [1])
    assert hit == "text_term"
    twin = d.route_group(RoutingHub({1: [_msg(_shape(kind, general=True), cwd=None)]}), r, LAB, [1])
    assert twin is None, "a general entry's read stays general"


@pytest.mark.parametrize("word", ["unrouted-entry", "unknown-route-entry", "protected-entry"])
def test_null_and_unknown_routes_are_tagged_like_protected(tmp_path, word) -> None:
    row = next(e for e in SHAPES["browse"] if e["headline"].endswith(f"{word} headline"))
    r = _routing(tmp_path, ROUTING_TAG_TOML)
    hub = RoutingHub({1: [_msg({"type": "tool_result", "content": json.dumps([row])}, cwd=None)]})
    assert d.route_group(hub, r, LAB, [1]) == "text_term"


# Documented negatives (review F1/F6): shapes that lose the whole tag route general
# on the tag alone. The hub prefixes message-search snippets (C1); a hard wrap
# inside the tag is the residual the review names.
@pytest.mark.parametrize("text", [
    HUB_TAG.replace("protected", "<b>protected</b>") + " summary",   # an un-prefixed highlighted snippet
    HUB_TAG[:12] + "\n" + HUB_TAG[12:] + " summary",                # a hard wrap inside the tag
])
def test_shapes_that_cut_the_tag_are_general_on_the_tag_alone(tmp_path, text) -> None:
    r = _routing(tmp_path, ROUTING_TAG_TOML)
    assert d.route_group(RoutingHub({1: [_msg(_text(text), cwd=None)]}), r, LAB, [1]) is None


# F2: a paraphrase without a quote is caught only because route_group reads the
# group's sessions whole (distill-route-full-session). These pin that dependency.
PARAPHRASE = _text("as we found yesterday, the northern pipeline needs the quarterly fix")


def test_a_paraphrase_in_the_same_session_as_the_tag_is_protected(tmp_path) -> None:
    r = _routing(tmp_path, ROUTING_TAG_TOML)
    hub = RoutingHub({1: [_msg(_shape("pretty", False), cwd=None), _msg(PARAPHRASE, cwd=None)]})
    assert d.route_group(hub, r, LAB, [1]) == "text_term"


def test_a_paraphrase_in_another_session_of_the_group_is_protected(tmp_path) -> None:
    r = _routing(tmp_path, ROUTING_TAG_TOML)
    hub = RoutingHub({1: [_msg(_shape("pretty", False), cwd=None)], 2: [_msg(PARAPHRASE, cwd=None)]})
    assert d.route_group(hub, r, LAB, [2, 1]) == "text_term"


def test_a_paraphrase_on_a_later_day_of_the_session_is_protected_on_both_days(tmp_path) -> None:
    r = _routing(tmp_path, ROUTING_TAG_TOML)
    session = [_msg(_shape("pretty", False), cwd=None), _msg(PARAPHRASE, cwd=None)]  # day 1, day 2
    for day_group in ([7], [7]):  # the day-1 group and the day-2 group both hold session 7
        assert d.route_group(RoutingHub({7: session}), r, LAB, day_group) == "text_term"


def test_offered_thread_wording_has_the_tag_stripped(monkeypatch) -> None:
    """F5: a protected call gets tagged wording; the model must not copy the tag."""
    body = {"threads": [{"thread_id": 1, "question": f"{HUB_TAG} why is X slow", "origin": "protected"},
                        {"thread_id": 2, "question": "plain", "origin": "general"}]}
    hub, _ = _thread_hub(monkeypatch, body)
    got = hub.open_threads("/w/p", "2026-10-10", general=False)
    assert [t["question"] for t in got] == ["why is X slow", "plain"]


# --- client scope (openspec hub-client-read-scope, D2): the hub ports `normalize` and
# `marker_in`; this shared fixture is run by both suites, so a drift fails one of them.

CLIENT_SCOPE = json.loads((Path(__file__).parent / "fixtures/client-scope-cases.json").read_text())


@pytest.mark.parametrize("case", CLIENT_SCOPE["match_cases"], ids=lambda c: c["name"])
def test_client_scope_match_cases_are_the_distillers_behaviour(case) -> None:
    r = d.Routing(model="m", path_markers=CLIENT_SCOPE["markers"])
    assert r.marker_in(d.normalize(case["text"])) is case["match"]


# --- client scope (D5, R2-H): reads with the client-read token, writes with the machine token,
# and the client-read token never comes from the environment.

def test_hub_reads_with_the_client_token_and_writes_with_the_machine_token(monkeypatch) -> None:
    hub = d.Hub("http://hub.invalid", "machine-tok", read_token="client-tok")
    seen = {}

    class R:
        status_code = 200
        def raise_for_status(self): pass
        def json(self): return []

    def fake_get(url, params=None, timeout=None, headers=None):
        seen["get"] = (headers or {}).get("Authorization") or hub.session.headers["Authorization"]
        return R()

    monkeypatch.setattr(hub.session, "get", fake_get)
    hub.get("/v1/journal/pending")
    assert seen["get"] == "Bearer client-tok"
    assert hub.session.headers["Authorization"] == "Bearer machine-tok", "posts use the session default"
    lab = d.Hub("http://hub.invalid", "machine-tok")
    monkeypatch.setattr(lab.session, "get", fake_get)
    lab.get("/v1/journal/pending")
    assert seen["get"] == "Bearer machine-tok", "no client token: reads as before"


def test_the_client_token_is_never_taken_from_the_environment(monkeypatch, tmp_path) -> None:
    monkeypatch.setenv("CCHV_HUB_CLIENT_TOKEN", "from-env")
    monkeypatch.setattr(d, "bao_login", lambda: None)
    monkeypatch.setattr(d, "CLIENT_TOKEN_CACHE", tmp_path / "none")
    assert d.resolve_client_token() is None
    cache = tmp_path / "cache"
    cache.write_text("cached-tok")
    monkeypatch.setattr(d, "CLIENT_TOKEN_CACHE", cache)
    assert d.resolve_client_token() == "cached-tok"


def test_a_client_token_in_cchv_hub_token_is_refused(monkeypatch, tmp_path) -> None:
    cache = tmp_path / "client"
    cache.write_text("the-client-token")
    monkeypatch.setattr(d, "CLIENT_TOKEN_CACHE", cache)
    monkeypatch.setattr(d, "TOKEN_CACHE", tmp_path / "machine")
    monkeypatch.setattr(d, "bao_login", lambda: None)
    monkeypatch.setattr(d, "bao_token", lambda: "the-machine-token")
    monkeypatch.setattr(d, "op_token", lambda: None)
    monkeypatch.setenv("CCHV_HUB_TOKEN", "the-client-token")
    assert d.resolve_token() == "the-machine-token"
    assert (tmp_path / "machine").read_text() == "the-machine-token", "never cached as the machine token"


def test_no_hub_token_reaches_a_model_cli(monkeypatch) -> None:
    monkeypatch.setenv("CCHV_HUB_TOKEN", "m")
    monkeypatch.setenv("CCHV_HUB_CLIENT_TOKEN", "c")
    seen = {}

    class Done:
        returncode = 0
        stdout = json.dumps({"result": "{}", "modelUsage": {"claude-x": {}}})
        stderr = ""

    def fake_run(cmd, **kw):
        seen["env"] = kw.get("env", {})
        return Done()

    monkeypatch.setattr(d.subprocess, "run", fake_run)
    d._claude_generate("claude-x", "prompt", direct=True)
    assert not set(d.HUB_TOKEN_ENV) & set(seen["env"]), "neither token variable is passed on"


# --- security E3: the hub's class decides before any general call -----------------------

def _hub_class_case(tmp_path, monkeypatch, hub_class):
    """process_group on a neutral group whose pending row carries `client_scope`."""
    routes: list = []

    def fake_generate(llm, day, project, transcript, threads, route=None):
        routes.append(route)
        return ({"status": "entry", "headline": "h", "summary": "s",
                 "topics": ["a", "b", "c"], "open_questions": []}, "m", route)

    monkeypatch.setattr(d, "generate", fake_generate)
    posted: list[dict] = []

    class Hub(StubHub):
        def open_threads(self, project_path, before, **kw):
            return []

        def post_entry(self, payload):
            posted.append(payload)

    group = {"entry_date": "2026-10-20", "project_path": LAB, "session_ids": [11], "as_of": None}
    if hub_class is not None:
        group["client_scope"] = hub_class
    assert d.process_group(Hub("neutral"), group, _llm(_routing(tmp_path, ROUTING_FULL_TOML)), dry_run=False)
    return routes[0], posted[0]["route"]


@pytest.mark.parametrize("hub_class,route,posted", [
    ("client", "hub_client", "protected"),
    ("unscanned", "hub_unscanned", "protected"),
    ("something-new", "hub_something-new", "protected"),
    ("lab", None, "general"),
    (None, None, "general"),
])
def test_the_hubs_class_routes_before_the_distillers_own_check(tmp_path, monkeypatch, hub_class, route, posted) -> None:
    got_route, got_posted = _hub_class_case(tmp_path, monkeypatch, hub_class)
    assert (got_route, got_posted) == (route, posted)


# --- E8: restamp-history classify (design R3-E8) ------------------------------

AFTER = "2026-10-25T12:00:00Z"  # generated after protected routing went live
BEFORE = "2026-09-01T12:00:00Z"
RESTAMP_GEN = "a" * 64


class RestampHub:
    """Entries pages, sessions, and the client-scope health the classify step asks for."""

    def __init__(self, entries, sessions, health=None, page=2) -> None:
        self.entries, self.sessions, self.page = entries, sessions, page
        self.health = health or {"mode": "observe", "generation": RESTAMP_GEN[:12], "caller_scope": "client"}
        self.reads = []

    def client_scope_health(self):
        return self.health

    def journal_entries(self, offset, limit):
        return self.entries[offset:offset + min(limit, self.page)]

    def session_messages(self, session_id, window=None):
        self.reads.append(session_id)
        return self.sessions[session_id]


def _entry(n, *, model="gpt-6.1-sol", at=BEFORE, project=LAB, sids=(1,), route=None, **text):
    e = {"entry_date": f"2026-09-{n:02d}", "project_path": project, "status": "entry",
         "headline": "lab work", "summary": "did lab things", "topics": ["lab"],
         "open_questions": [], "session_ids": list(sids), "model": model,
         "generated_at": at, "route": route}
    e.update(text)
    return e


def _classify(tmp_path, entries, sessions, health=None, out=None):
    r = _routing(tmp_path, ROUTING_FULL_TOML)
    hub = RestampHub(entries, sessions, health)
    out = out or tmp_path / "restamp.json"
    counts = d.restamp_classify(hub, r, RESTAMP_GEN, out, allowed_dirs=(tmp_path,))
    return counts, out, hub


LAB_SESSION = [_msg(_text("neutral"), cwd="/Users/ac/_sync/dev/lab")]


@pytest.mark.parametrize("entry, sessions, want", [
    (_entry(1, model="claude-haiku-5-5", at=AFTER), {1: LAB_SESSION}, "was_protected"),
    (_entry(2, headline="work for _clientx today"), {1: LAB_SESSION}, "entry_text"),
    (_entry(3, topics=["BuildThing rollout"]), {1: LAB_SESSION}, "entry_text"),
    (_entry(4, open_questions=["see %2F_clientx%2F"]), {1: LAB_SESSION}, "entry_text"),
    (_entry(5, project="/Users/ac/_sync/dev/_clientx/app"), {1: LAB_SESSION}, "path"),
    (_entry(6), {1: [_msg(_text("open C:\\work\\_clientx\\x"), cwd=None)]}, "text_marker"),
    (_entry(7), {1: [_msg(_text("see %2F_clientx%2Fnotes"), cwd=None)]}, "text_marker"),
    (_entry(8), {1: [_msg(_text("neutral"), cwd="/Users/ac/_sync/dev/_clientx/r")]}, "cwd"),
    (_entry(9), {1: [_msg({"type": "tool_use", "name": "Read",
                           "input": {"file_path": "/x/_clientx/a"}}, cwd=None)]}, "tool_input"),
    (_entry(10), {1: [_msg(_text("neutral"))]}, "cwd_unavailable"),
    (_entry(11), {1: [_msg(content=7, cwd=None)]}, "unreadable"),
    (_entry(12, sids=()), {}, "no_sessions"),
    (_entry(13, summary=["not", "a", "string"]), {1: LAB_SESSION}, "unreadable"),
])
def test_restamp_each_check_keeps_an_entry_hidden(tmp_path, entry, sessions, want) -> None:
    counts, out, _ = _classify(tmp_path, [entry], sessions)
    assert counts == {"checked": 1, f"class:{want}": 1}
    assert json.loads(out.read_text())["restampable"] == []


@pytest.mark.parametrize("model, at", [
    ("gpt-6.1-sol", AFTER),          # general after routing: re-proven by the router
    ("haiku", BEFORE),               # Claude before routing: the model says nothing
    (None, BEFORE),                  # no model: before-routing evidence, goes on to the router
])
def test_restamp_a_clean_entry_is_restampable(tmp_path, model, at) -> None:
    counts, out, _ = _classify(tmp_path, [_entry(1, model=model, at=at)], {1: LAB_SESSION})
    assert counts == {"checked": 1, "restampable": 1}
    rec = json.loads(out.read_text())
    assert [(e["entry_date"], e["project_path"], e["session_ids"]) for e in rec["restampable"]] == [
        ("2026-09-01", LAB, [1])]
    assert rec["generation"] == RESTAMP_GEN and rec["distiller_version"] == d.DISTILL_VERSION
    assert rec["started_at"] <= rec["finished_at"]


def test_restamp_pages_to_the_end_and_skips_stamped_rows(tmp_path) -> None:
    entries = [_entry(n) for n in range(1, 6)] + [_entry(6, route="protected"),
                                                  _entry(7, status="skip")]
    counts, _, hub = _classify(tmp_path, entries, {1: LAB_SESSION})
    assert counts == {"checked": 5, "restampable": 5}
    assert hub.reads == [1], "a session shared by many entries is read once per run"


def test_restamp_file_names_no_hidden_entry(tmp_path) -> None:
    entries = [_entry(1), _entry(2, project="/Users/ac/_sync/dev/_clientx/app")]
    _, out, _ = _classify(tmp_path, entries, {1: LAB_SESSION})
    text = out.read_text()
    assert "_clientx" not in text
    assert oct(out.stat().st_mode & 0o777) == "0o600"


@pytest.mark.parametrize("health, why", [
    ({"mode": "observe", "generation": "b" * 12, "caller_scope": "lab"}, "generation"),
    ({"mode": "enforce", "generation": RESTAMP_GEN[:12], "caller_scope": "lab"}, "client reader"),
    ({"mode": "enforce", "generation": RESTAMP_GEN[:12], "caller_scope": None}, "client reader"),
    ({"mode": "off"}, "not on"),
])
def test_restamp_refuses_to_start(tmp_path, health, why) -> None:
    with pytest.raises(d.RestampRefused, match=why):
        _classify(tmp_path, [_entry(1)], {1: LAB_SESSION}, health)
    assert not (tmp_path / "restamp.json").exists()


def test_restamp_reads_as_a_client_reader_under_enforce(tmp_path) -> None:
    health = {"mode": "enforce", "generation": RESTAMP_GEN[:12], "caller_scope": "client"}
    counts, _, _ = _classify(tmp_path, [_entry(1)], {1: LAB_SESSION}, health)
    assert counts["restampable"] == 1


def test_restamp_refuses_protect_all_routing(tmp_path) -> None:
    r = d.load_routing(tmp_path / "missing.toml")
    with pytest.raises(d.RestampRefused, match="protect-all"):
        d.restamp_classify(RestampHub([], {}), r, RESTAMP_GEN, tmp_path / "o.json", allowed_dirs=(tmp_path,))


def test_restamp_refuses_an_existing_file_or_a_link(tmp_path) -> None:
    out = tmp_path / "restamp.json"
    out.write_text("old")
    with pytest.raises(FileExistsError):
        _classify(tmp_path, [_entry(1)], {1: LAB_SESSION}, out=out)
    assert out.read_text() == "old"
    link = tmp_path / "link.json"
    link.symlink_to(tmp_path / "elsewhere.json")
    with pytest.raises(FileExistsError):
        _classify(tmp_path, [_entry(1)], {1: LAB_SESSION}, out=link)
    assert not (tmp_path / "elsewhere.json").exists()


def test_restamp_refuses_a_file_outside_the_allowed_folders(tmp_path) -> None:
    r = _routing(tmp_path, ROUTING_FULL_TOML)
    inside = tmp_path / "ok"
    inside.mkdir()
    with pytest.raises(d.RestampRefused, match="outside"):
        d.restamp_classify(RestampHub([_entry(1)], {1: LAB_SESSION}), r, RESTAMP_GEN,
                           tmp_path / "restamp.json", allowed_dirs=(inside,))


def test_restamp_allowed_folders_are_the_gpt_denied_ones() -> None:
    home = Path.home()
    assert d.RESTAMP_DIRS == (home / ".config" / "cchv", home / ".local" / "state" / "cchv")


# --- security's E8 code review (docs/reviews/2026-11-02-cchv-e8-restamp-code.md) ---

class _PagedResp:
    def __init__(self, page, headers):
        self._page, self.headers = page, headers

    def json(self):
        return self._page


def _paged_hub(pages):
    """`pages`: one (page, headers) per GET, in order."""
    it = iter(pages)

    class FakeHub(d.Hub):
        def get(self, path, **params):
            page, headers = next(it)
            return _PagedResp(page, headers)

    return FakeHub(url="http://stub", token="t")


@pytest.mark.parametrize("pages, why", [
    ([([{"i": 0}], {})], "no X-Total-Count"),
    ([([{"i": 0}], {"X-Total-Count": "many"})], "X-Total-Count"),
    ([([{"i": 0}], {"X-Total-Count": "2"}), ([{"i": 1}], {"X-Total-Count": "3"})], "changed"),
    ([([{"i": 0}, {"i": 1}], {"X-Total-Count": "1"})], "more than"),
])
def test_r5_a_missing_or_inconsistent_total_is_never_a_complete_read(pages, why) -> None:
    with pytest.raises(RuntimeError, match=why):
        _paged_hub(pages).session_messages(7)


def test_r5_a_consistent_total_still_reads_every_page() -> None:
    hub = _paged_hub([([{"i": 0}], {"X-Total-Count": "2"}), ([{"i": 1}], {"X-Total-Count": "2"})])
    assert hub.session_messages(7) == [{"i": 0}, {"i": 1}]


def test_r5_routing_reads_a_missing_total_as_unreadable(tmp_path) -> None:
    r = _routing(tmp_path, ROUTING_FULL_TOML)
    hub = _paged_hub([([_msg(_text("neutral"), cwd=None)], {})])
    assert d.route_group(hub, r, LAB, [1]) == "unreadable"


def test_r4_router_and_generation_come_from_the_same_bytes(tmp_path, monkeypatch) -> None:
    f, fl = tmp_path / "r.toml", tmp_path / "f.json"
    f.write_text(ROUTING_FULL_TOML)
    assert d.record_routing_floor(f, fl, None)[0]
    reads: list[str] = []
    real = Path.read_bytes

    def counting(self):
        reads.append(self.name)
        return real(self)

    monkeypatch.setattr(Path, "read_bytes", counting)
    r, gen = d.load_routing_snapshot(f, fl)
    assert not r.protect_all and sorted(reads) == ["f.json", "r.toml"], reads
    assert gen == hashlib.sha256(f.read_bytes() + fl.read_bytes()).hexdigest()


def test_r4_a_failed_floor_gives_no_generation(tmp_path) -> None:
    f = tmp_path / "r.toml"
    f.write_text(ROUTING_FULL_TOML)
    r, gen = d.load_routing_snapshot(f, tmp_path / "missing.json")
    assert r.protect_all and gen is None


def test_r8_an_entrys_sessions_are_routed_as_one_group(tmp_path, monkeypatch) -> None:
    monkeypatch.setattr(d, "ROUTING_MAX_MESSAGES", 3)
    two = [_msg(_text("neutral"), cwd=None)] * 2
    counts, _, _ = _classify(tmp_path, [_entry(1, sids=(1, 2))], {1: two, 2: two})
    assert counts == {"checked": 1, "class:unreadable": 1}, "4 messages in one group pass the limit of 3"


def test_restamp_reads_as_a_client_reader_in_every_mode(tmp_path) -> None:
    health = {"mode": "observe", "generation": RESTAMP_GEN[:12], "caller_scope": "lab"}
    with pytest.raises(d.RestampRefused, match="client reader"):
        _classify(tmp_path, [_entry(1)], {1: LAB_SESSION}, health)


@pytest.mark.parametrize("direct", [True, False])
def test_claude_call_has_no_tools(monkeypatch, direct) -> None:
    """A transcript line must not be able to make the summariser Read a file."""
    seen = _capture_claude(monkeypatch)
    d._claude_generate("m", "p", direct=direct)
    assert seen["cmd"][seen["cmd"].index("--tools") + 1] == ""


def test_direct_route_strips_every_endpoint_and_login_override(monkeypatch) -> None:
    for name in d.PROXY_ENV:
        monkeypatch.setenv(name, "x")
    seen = _capture_claude(monkeypatch)
    d._claude_generate("m", "p", direct=True)
    assert not [n for n in d.PROXY_ENV if n in seen["env"]]
    seen = _capture_claude(monkeypatch)
    d._claude_generate("m", "p", direct=False)
    assert "ANTHROPIC_API_KEY" in seen["env"]


def test_one_malformed_group_does_not_abort_the_run(monkeypatch) -> None:
    """An unexpected error in one group is counted and logged by type only, never
    with the project path; the groups after it still run."""
    logged: list[str] = []
    monkeypatch.setattr(d, "log", logged.append)

    def process_group(hub, group, llm, dry_run):
        if group["entry_date"] == "2026-10-01":
            raise AttributeError("'list' object has no attribute 'get'")
        return True

    monkeypatch.setattr(d, "process_group", process_group)
    bad = {"entry_date": "2026-10-01", "project_path": "/clients/secret-project"}
    good = {"entry_date": "2026-10-02", "project_path": "/w/p"}
    assert d.run_group(None, bad, None, False) is False
    assert d.run_group(None, good, None, False) is True
    assert logged == ["ERROR on 2026-10-01: AttributeError"]
    assert "secret-project" not in " ".join(logged)


def test_the_drain_tries_a_failing_group_once_per_run(monkeypatch) -> None:
    """Security M6: a poison group stays at the top of every newest-first page; the
    drain processes it once, not once per page."""
    def g(date, path):
        return {"entry_date": date, "project_path": path}

    pages = [
        [g("2026-11-01", "/p/poison"), g("2026-10-31", "/p/good1")],
        [g("2026-11-01", "/p/poison"), g("2026-10-30", "/p/good2")],
        [g("2026-11-01", "/p/poison")],
    ]
    calls: list[str] = []

    class FakeHub:
        served = 0

        def pending(self, from_date, limit):
            self.served += 1
            return pages[self.served]

    monkeypatch.setattr(
        d, "run_group",
        lambda hub, group, llm, dry_run: calls.append(group["project_path"]) or group["project_path"] != "/p/poison",
    )
    ok, failed = d.drain_groups(FakeHub(), pages[0], None, dry_run=False, drain=True,
                                from_date=None, limit=50, started=d.time.monotonic(), budget_secs=60)
    assert calls == ["/p/poison", "/p/good1", "/p/good2"]
    assert (ok, failed) == (2, 1)


def test_a_non_drain_run_reads_one_page_only(monkeypatch) -> None:
    class FakeHub:
        def pending(self, *a):
            raise AssertionError("a backfill or dry run must not re-read pending")

    monkeypatch.setattr(d, "run_group", lambda *a: True)
    ok, failed = d.drain_groups(FakeHub(), [{"entry_date": "2026-11-01", "project_path": "/p"}], None,
                                dry_run=False, drain=False, from_date=None, limit=50,
                                started=d.time.monotonic(), budget_secs=60)
    assert (ok, failed) == (1, 0)
