import time
from typing import Any

import httpx
import pytest

from ov_bench.mock import server as mock
from tests.conftest import UPSTREAM_KEY, Running, Upstream

MESSAGE = {"role": "user", "content": "hello", "turn_id": "t1", "created_at": "2026-01-05T09:00:00Z"}


def test_latency_model() -> None:
    assert mock.parse_latency("800+450") == (800.0, 450.0)
    assert mock.parse_latency("120") == (120.0, 0.0)
    assert mock.parse_latency("") == (0.0, 0.0)
    assert mock.search_delay_ms((800.0, 450.0), "x" * 2000) == 1700.0


def test_message_validation() -> None:
    assert mock.validate_message(MESSAGE) == ([], [])
    errors, _ = mock.validate_message({"content": "x"})
    assert errors == ["role missing or not a string"]
    errors, _ = mock.validate_message({"role": "user", "content": "x", "turn_id": 3})
    assert errors == ["turn_id is int, server wants a string"]
    errors, notes = mock.validate_message({**MESSAGE, "extra": 1, "parts": [{"type": "tool", "odd": 1}]})
    assert errors == []
    assert any("extra" in n for n in notes)
    assert any("odd" in n for n in notes)
    errors, _ = mock.validate_message({**MESSAGE, "parts": [{"type": "tool", "tool_input": "not an object"}]})
    assert errors == ["tool_input is not an object"]


def test_a_request_is_logged_before_it_is_answered(recording: Running, monkeypatch: pytest.MonkeyPatch) -> None:
    # Suites count requests in the log as soon as a hook returns, so the line must already be there.
    events: list[str] = []
    record, write = mock.State.record, mock.Handler._write

    def logged(state: mock.State, entry: dict[str, Any]) -> None:
        events.append("logged")
        record(state, entry)

    def answered(handler: mock.Handler, *args: Any) -> None:
        events.append("answered")
        write(handler, *args)

    monkeypatch.setattr(mock.State, "record", logged)
    monkeypatch.setattr(mock.Handler, "_write", answered)
    assert recording.http.get(f"{recording.url}/health").status_code == 200
    assert events == ["logged", "answered"]


def test_a_search_whose_client_gave_up_is_still_logged(recording: Running) -> None:
    recording.ctl("mock", {"memories": 1, "search_latency": "300"})
    search = f"{recording.url}/api/v1/search/search"
    with pytest.raises(httpx.ReadTimeout):
        httpx.post(search, json={"query": "q"}, timeout=0.05)
    deadline = time.monotonic() + 5
    while not recording.entries() and time.monotonic() < deadline:
        time.sleep(0.02)
    assert [(e["path"], e["status"]) for e in recording.entries()] == [("/api/v1/search/search", 200)]
    assert recording.http.get(f"{recording.url}/health").status_code == 200


def test_a_request_being_answered_counts_as_active(recording: Running) -> None:
    assert recording.ctl("active").json() == {"active": 0}
    recording.ctl("mock", {"search_latency": "1500"})
    with pytest.raises(httpx.TimeoutException):
        httpx.post(f"{recording.url}/api/v1/search/search", json={"query": "slow"}, timeout=0.1)
    assert recording.ctl("active").json() == {"active": 1}
    deadline = time.monotonic() + 5
    while recording.ctl("active").json()["active"] and time.monotonic() < deadline:
        time.sleep(0.02)
    assert recording.ctl("active").json() == {"active": 0}
    assert [e["path"] for e in recording.entries()] == ["/api/v1/search/search"]


def test_search_returns_canned_memories(recording: Running) -> None:
    assert recording.ctl("mock", {"memories": 3, "search_latency": "0+1000"}).status_code == 200
    resp = recording.http.post(f"{recording.url}/api/v1/search/search", json={"query": "q" * 40})
    result = resp.json()["result"]
    assert len(result["entries"]) == 3
    assert result["rendered"].count("<memory uri=") == 3
    entry = recording.entries()[-1]
    assert entry["mock_delay_ms"] == 40.0
    assert entry["how"] == "local"


def test_sessions_record_and_reject_like_the_server(recording: Running) -> None:
    url = f"{recording.url}/api/v1/sessions"
    assert recording.http.post(url, json={"session_id": "agy-1"}).status_code == 200
    assert recording.http.post(f"{url}/agy-1/messages", json=MESSAGE).status_code == 200
    bad = recording.http.post(f"{url}/agy-1/messages", json={"content": "no role"})
    assert bad.status_code == 422
    assert recording.entries()[-1]["how"] == "local-rejected"
    patch = recording.http.patch(f"{url}/agy-1/config", json={"auto_commit_policy": {"nonsense": 1}})
    assert patch.status_code == 422
    assert recording.http.get(f"{url}/missing").status_code == 404
    messages = recording.ctl("messages").json()
    assert messages == {"agy-1": [MESSAGE]}
    recording.ctl("reset")
    assert recording.ctl("messages").json() == {}


def test_labels_and_redacted_auth_headers(recording: Running) -> None:
    recording.ctl("label", {"label": "case-1"})
    recording.http.get(f"{recording.url}/health", headers={"Authorization": "Bearer abc123"})
    entry = recording.entries()[-1]
    assert entry["label"] == "case-1"
    assert entry["headers"]["Authorization"] == "<redacted:13 chars>"


def _rpc(running: Running, body: Any) -> Any:
    return running.http.post(f"{running.url}/mcp", json=body)


def test_mcp_stateless_and_stateful(recording: Running) -> None:
    init = {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}
    resp = _rpc(recording, init)
    assert resp.json()["result"]["protocolVersion"] == "2025-06-18"
    assert "mcp-session-id" not in resp.headers
    assert _rpc(recording, {"jsonrpc": "2.0", "method": "notifications/initialized"}).status_code == 202
    tools = _rpc(recording, {"jsonrpc": "2.0", "id": 2, "method": "tools/list"}).json()["result"]["tools"]
    assert [t["name"] for t in tools] == [t["name"] for t in mock.MOCK_TOOLS]
    recording.ctl("mock", {"mcp_stateful": True})
    assert _rpc(recording, init).headers["mcp-session-id"].startswith("mock-")


def test_hybrid_needs_upstream_and_key(recording: Running) -> None:
    assert recording.ctl("mode", {"mode": "hybrid"}).status_code == 400
    assert recording.ctl("state").json() == {}


@pytest.fixture
def hybrid_on(hybrid: tuple[Running, Upstream]) -> tuple[Running, Upstream]:
    running, up = hybrid
    assert running.ctl("mode", {"mode": "hybrid"}).status_code == 200
    return running, up


def test_hybrid_forwards_searches_without_the_session(hybrid_on: tuple[Running, Upstream]) -> None:
    running, up = hybrid_on
    resp = running.http.post(f"{running.url}/api/v1/search/search", json={"query": "q", "session_id": "agy-1"})
    assert resp.json() == {"status": "ok", "result": {"from": "upstream"}}
    assert len(up.seen) == 1
    sent = up.seen[0]
    assert sent["path"] == "/api/v1/search/search"
    assert sent["body"] == {"query": "q"}
    assert sent["headers"]["authorization"] == f"Bearer {UPSTREAM_KEY}"
    entry = running.entries()[-1]
    assert entry["how"] == "forwarded"
    assert entry["stripped_session_id"] is True


def test_hybrid_forwards_reads(hybrid_on: tuple[Running, Upstream]) -> None:
    running, up = hybrid_on
    running.http.get(f"{running.url}/api/v1/content/read", params={"uri": "viking://user/u/memories/a.md"})
    running.http.get(f"{running.url}/health")
    assert [s["path"].split("?")[0] for s in up.seen] == ["/api/v1/content/read", "/health"]


def test_each_client_connection_has_its_own_connection_upstream(hybrid_on: tuple[Running, Upstream]) -> None:
    running, up = hybrid_on
    for _ in range(2):
        with httpx.Client(timeout=10) as hook:
            hook.get(f"{running.url}/health")
            hook.get(f"{running.url}/health")
    first, second = up.seen[0]["port"], up.seen[2]["port"]
    assert [s["port"] for s in up.seen] == [first, first, second, second]
    assert first != second
    deadline = time.monotonic() + 5
    while len(up.closed) < 2 and time.monotonic() < deadline:
        time.sleep(0.02)
    assert sorted(up.closed) == sorted([first, second])


def test_hybrid_never_forwards_writes(hybrid_on: tuple[Running, Upstream]) -> None:
    running, up = hybrid_on
    url = running.url
    running.http.post(f"{url}/api/v1/sessions", json={"session_id": "agy-1"})
    running.http.post(f"{url}/api/v1/sessions/agy-1/messages", json=MESSAGE)
    running.http.post(f"{url}/api/v1/sessions/agy-1/commit", json={})
    running.http.patch(f"{url}/api/v1/sessions/agy-1/config", json={"auto_commit_policy": {}})
    blocked = [
        running.http.post(f"{url}/api/v1/resources", json={"path": "/x"}),
        running.http.delete(f"{url}/api/v1/fs", params={"uri": "viking://user/u/memories/a.md"}),
        running.http.post(f"{url}/api/v1/content/write", json={"uri": "viking://x", "content": "y"}),
    ]
    assert [r.status_code for r in blocked] == [404, 404, 404]
    call = _rpc(running, {"jsonrpc": "2.0", "id": 5, "method": "tools/call", "params": {"name": "remember"}})
    assert call.json()["error"]["code"] == -32000
    assert up.seen == []
    assert running.ctl("messages").json() == {"agy-1": [MESSAGE]}
    assert {e["how"] for e in running.entries()} <= {"local", "blocked"}


def test_hybrid_forwards_mcp_reads_only(hybrid_on: tuple[Running, Upstream]) -> None:
    running, up = hybrid_on
    _rpc(running, {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}})
    _rpc(running, [{"jsonrpc": "2.0", "id": 2, "method": "tools/list"}, {"jsonrpc": "2.0", "method": "ping", "id": 3}])
    mixed = _rpc(
        running,
        [{"jsonrpc": "2.0", "id": 4, "method": "tools/list"}, {"jsonrpc": "2.0", "id": 5, "method": "tools/call"}],
    )
    assert len(up.seen) == 2
    assert [m["error"]["code"] for m in mixed.json()] == [-32000, -32000]


def test_the_key_stays_out_of_the_log(hybrid_on: tuple[Running, Upstream]) -> None:
    running, _ = hybrid_on
    running.http.post(f"{running.url}/api/v1/search/search", json={"query": "q"})
    running.http.post(f"{running.url}/api/v1/sessions/agy-1/messages", json=MESSAGE)
    assert UPSTREAM_KEY not in running.log.read_text(encoding="utf-8")
    assert UPSTREAM_KEY not in str(running.ctl("state").json())
