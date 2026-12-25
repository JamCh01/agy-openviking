"""Recording OpenViking stand-in.

mode=mock    answer every request locally and record it.
mode=hybrid  forward an allowlist of read-only endpoints to a real server with a real key,
             answer every write locally, and record everything.

The real key is read from a config file and never logged or echoed. Searches forwarded upstream
lose `session_id`, so the real server never sees a test session. Each connection from a client
gets a connection upstream of its own, so a hook's times include connecting, as in normal use.
Session writes are checked against OpenViking v0.5.8's request models, so a field that server
would reject shows up as a 422 here.

Run as `python -m ov_bench.mock.server --port 0 --log FILE`; the first line on stdout is
`listening <port>`. Control endpoints live under `/__ctl/`.
"""

from __future__ import annotations

import argparse
import contextlib
import json
import ssl
import threading
import time
import uuid
from collections.abc import Iterator
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import IO, Any, cast
from urllib.parse import parse_qs, urlsplit

import httpx

READ_GET = (
    "/health",
    "/api/v1/system/status",
    "/api/v1/fs/ls",
    "/api/v1/fs/stat",
    "/api/v1/fs/tree",
    "/api/v1/content/read",
    "/api/v1/content/abstract",
    "/api/v1/content/overview",
    "/api/v1/skills",
)
READ_POST = ("/api/v1/search/search", "/api/v1/search/find", "/api/v1/search/recall")
MCP_READ = frozenset(
    {
        "initialize",
        "notifications/initialized",
        "ping",
        "tools/list",
        "notifications/cancelled",
        "notifications/roots/list_changed",
        "resources/list",
        "prompts/list",
    }
)
FORWARDED_HEADERS = (
    "Content-Type",
    "Accept",
    "User-Agent",
    "X-OpenViking-Actor-Peer",
    "X-OpenViking-Account",
    "X-OpenViking-User",
    "MCP-Protocol-Version",
    "Mcp-Session-Id",
    "Last-Event-ID",
)
MESSAGE_KINDS = {None, "user_query", "assistant_step", "tool_transport", "checkpoint"}
MESSAGE_FIELDS = {
    "role",
    "peer_id",
    "content",
    "parts",
    "created_at",
    "turn_id",
    "message_kind",
    "source_message_ids",
    "interrupted",
    "telemetry",
}
TOOL_PART_FIELDS = {
    "type",
    "tool_id",
    "tool_name",
    "tool_uri",
    "skill_uri",
    "tool_input",
    "tool_output",
    "tool_status",
    "duration_ms",
    "prompt_tokens",
    "completion_tokens",
    "tool_output_ref",
    "tool_output_truncated",
    "tool_output_original_chars",
    "tool_output_preview_chars",
    "tool_output_sha256",
    "tool_output_storage_uri",
    "tool_output_mime_type",
    "tool_output_source_ref",
    "tool_output_source_offset",
    "tool_output_source_limit",
    "tool_output_externalization_error",
    "tool_output_group_id",
    "tool_output_externalized_reason",
    "tool_output_group_original_chars",
    "tool_output_group_budget_chars",
}
POLICY_FIELDS = {
    "pending_token_threshold",
    "message_count_threshold",
    "idle_timeout_seconds",
    "keep_recent_count",
    "min_commit_interval_seconds",
}
CONFIG_FIELDS = {"memory_extraction_config", "auto_commit_policy", "telemetry"}
MOCK_TOOLS = [
    {"name": n, "description": f"mock {n}", "inputSchema": {"type": "object"}}
    for n in ("search", "find", "read", "list", "remember", "session_history")
]
CATEGORIES = ("preferences", "entities", "events", "experiences", "resources", "skills")

Json = Any
Reply = tuple[int, Json, str, dict[str, Any]]


# ---- canned search results ---------------------------------------------------------------
def canned_entries(count: int) -> list[dict[str, Any]]:
    """Synthetic search hits, the same for every query."""
    entries = []
    for i in range(count):
        category = CATEGORIES[i % len(CATEGORIES)]
        uri = (
            f"viking://resources/bench/doc-{i + 1:02d}.md"
            if category == "resources"
            else f"viking://user/bench/memories/{category}/item-{i + 1:02d}.md"
        )
        text = (
            f"# Item {i + 1}\n\nA synthetic {category} entry the benchmark server returns for every "
            f"search. It stands in for a real memory of about this size.\n"
        )
        entries.append(
            {
                "uri": uri,
                "category": category,
                "score": round(0.9 - i * 0.03, 4),
                "detail": "overview",
                "text": text,
                "origin": "self",
            }
        )
    return entries


def render(entries: list[dict[str, Any]]) -> str:
    return "\n".join(
        f'<memory uri="{e["uri"]}" type="{e["category"]}" score="{e["score"]:.2f}" detail="{e["detail"]}">\n'
        f"{e['text']}</memory>"
        for e in entries
    )


def parse_latency(spec: str) -> tuple[float, float]:
    """`BASE` or `BASE+PER_KCHAR` in milliseconds, for example `800+450`."""
    base, _, per = (spec or "0").partition("+")
    return float(base or 0), float(per or 0)


def search_delay_ms(model: tuple[float, float], query: str) -> float:
    base, per_kchar = model
    return base + per_kchar * len(query) / 1000


# ---- request checks ----------------------------------------------------------------------
def tokens(text: str) -> int:
    return max(1, len(text) // 4) if text else 0


def message_text(msg: dict[str, Any]) -> str:
    out = [str(msg.get("content") or "")]
    for part in msg.get("parts") or []:
        if isinstance(part, dict):
            out.append(str(part.get("text") or ""))
            out.append(str(part.get("tool_output") or ""))
            if part.get("tool_input") is not None:
                out.append(json.dumps(part.get("tool_input"), ensure_ascii=False))
    return "".join(out)


def validate_message(msg: Json) -> tuple[list[str], list[str]]:
    """Problems OpenViking v0.5.8 would reject (errors) or silently ignore (notes)."""
    errors: list[str] = []
    notes: list[str] = []
    if not isinstance(msg, dict):
        return ["message is not an object"], notes
    if not isinstance(msg.get("role"), str):
        errors.append("role missing or not a string")
    for name in ("turn_id", "created_at", "peer_id"):
        value = msg.get(name)
        if value is not None and not isinstance(value, str):
            errors.append(f"{name} is {type(value).__name__}, server wants a string")
    if msg.get("content") is None and msg.get("parts") is None:
        errors.append("neither content nor parts")
    if msg.get("message_kind") not in MESSAGE_KINDS:
        errors.append(f"message_kind {msg.get('message_kind')!r} not allowed")
    extra = set(msg) - MESSAGE_FIELDS
    if extra:
        notes.append(f"ignored message fields {sorted(extra)}")
    for part in msg.get("parts") or []:
        if not isinstance(part, dict):
            notes.append("non-object part (server stringifies it)")
            continue
        kind = part.get("type", "text")
        if kind == "text":
            if not isinstance(part.get("text"), str):
                errors.append("text part without string text")
        elif kind == "tool":
            unknown = set(part) - TOOL_PART_FIELDS
            if unknown:
                notes.append(f"unknown tool part fields {sorted(unknown)}")
            if part.get("tool_input") is not None and not isinstance(part.get("tool_input"), dict):
                errors.append("tool_input is not an object")
            if not isinstance(part.get("tool_output", ""), str):
                errors.append("tool_output is not a string")
        elif kind not in ("context", "image_url"):
            errors.append(f"unknown part type {kind!r}")
    return errors, notes


# ---- state -------------------------------------------------------------------------------
@dataclass
class State:
    log: IO[str]
    mode: str = "mock"
    upstream: str = ""
    key: str = ""
    label: str = ""
    memories: int = 0
    latency: tuple[float, float] = (0.0, 0.0)
    mcp_stateful: bool = False
    active: int = 0  # requests being answered, also those whose client gave up
    sessions: dict[str, dict[str, Any]] = field(default_factory=dict)
    lock: threading.Lock = field(default_factory=threading.Lock)
    tls: ssl.SSLContext = field(default_factory=httpx.create_ssl_context)  # reading the CA bundle takes a while

    def record(self, entry: dict[str, Any]) -> None:
        entry.setdefault("label", self.label)
        with self.lock:
            self.log.write(json.dumps(entry, ensure_ascii=False) + "\n")
            self.log.flush()

    @contextlib.contextmanager
    def answering(self) -> Iterator[None]:
        with self.lock:
            self.active += 1
        try:
            yield
        finally:
            with self.lock:
                self.active -= 1


class BenchServer(ThreadingHTTPServer):
    daemon_threads = True
    state: State


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "ov-bench-mock/1"
    # A logged request's reply is held here until its log line is written (see `_handle`).
    _holding = False
    _held: tuple[int, bytes, str, dict[str, str]] | None = None
    # The connection upstream that belongs to this client's connection. Round trips differ from one
    # connection to the next: one that a server kept for a whole run would favour a plugin.
    _upstream: httpx.Client | None = None

    @property
    def state(self) -> State:
        return cast(BenchServer, self.server).state

    def log_message(self, format: str, *args: Any) -> None:  # the base class names it `format`
        """Quiet: every request is recorded in the JSON log instead."""

    # ---- plumbing -------------------------------------------------------------------
    def finish(self) -> None:
        if self._upstream is not None:
            self._upstream.close()
        super().finish()

    def _body(self) -> bytes:
        length = int(self.headers.get("Content-Length") or 0)
        return self.rfile.read(length) if length else b""

    def _send(
        self,
        status: int,
        payload: Json = None,
        ctype: str = "application/json",
        extra: dict[str, str] | None = None,
        raw: bytes | None = None,
    ) -> None:
        data = raw if raw is not None else (b"" if payload is None else json.dumps(payload).encode())
        if self._holding:
            self._held = (status, data, ctype, extra or {})
            return
        self._write(status, data, ctype, extra or {})

    def _write(self, status: int, data: bytes, ctype: str, extra: dict[str, str]) -> None:
        self.send_response(status)
        if data or ctype:
            self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(data)))
        for k, v in extra.items():
            self.send_header(k, v)
        self.end_headers()
        if data:
            self.wfile.write(data)

    def _reply(
        self,
        status: int,
        payload: Json,
        how: str = "local",
        info: dict[str, Any] | None = None,
        ctype: str = "application/json",
        extra: dict[str, str] | None = None,
    ) -> Reply:
        self._send(status, payload, ctype=ctype, extra=extra)
        return status, payload, how, info or {}

    def _headers_for_log(self) -> dict[str, str]:
        keep = {}
        for k, v in self.headers.items():
            lk = k.lower()
            if lk in ("authorization", "x-api-key"):
                keep[k] = f"<redacted:{len(v)} chars>"
            elif lk not in ("content-length", "host", "connection", "accept-encoding"):
                keep[k] = v
        return keep

    def _handle(self, method: str) -> None:
        started = time.time()
        url = urlsplit(self.path)
        path, query = url.path, parse_qs(url.query)
        raw = self._body()
        try:
            body: Json = json.loads(raw) if raw else None
        except ValueError:
            body = {"<unparsed>": raw[:2000].decode("utf-8", "replace")}
        self._holding = False
        if path.startswith("/__ctl/"):
            self._control(path, body if isinstance(body, dict) else {})
            return
        with self.state.answering():
            self._answer(method, path, query, raw, body, started)

    def _answer(
        self, method: str, path: str, query: dict[str, list[str]], raw: bytes, body: Json, started: float
    ) -> None:
        st = self.state
        # Reply only after the request is in the log, so a client holding its answer can count on
        # the entry. A client that gave up waiting is still logged; the reply then goes nowhere.
        self._hold()
        entry: dict[str, Any] = {
            "label": st.label,
            "ts": int(started * 1000),
            "method": method,
            "path": path,
            "query": {k: v if len(v) > 1 else v[0] for k, v in query.items()},
            "headers": self._headers_for_log(),
            "body": body,
        }
        try:
            status, resp, how, info = self._route(method, path, query, raw, body)
        except Exception as exc:  # report, never crash the server
            resp = {"status": "error", "error": {"code": "INTERNAL", "message": repr(exc)}}
            status, how, info = 500, "error", {}
            self._send(500, resp)
        entry.update({"status": status, "how": how, "ms": round((time.time() - started) * 1000, 1), **info})
        if isinstance(resp, (bytes, bytearray)):
            text = bytes(resp).decode("utf-8", "replace")
            entry["response"] = text[:30000]
            entry["response_len"] = len(text)
        else:
            entry["response"] = resp
        st.record(entry)
        self._release()

    def _hold(self) -> None:
        self._holding, self._held = True, None

    def _release(self) -> None:
        """Send the reply `_send` held back."""
        self._holding, held, self._held = False, self._held, None
        if held is None:
            return
        try:
            self._write(*held)
        except (BrokenPipeError, ConnectionResetError):
            self.close_connection = True

    def do_GET(self) -> None:
        self._handle("GET")

    def do_POST(self) -> None:
        self._handle("POST")

    def do_PATCH(self) -> None:
        self._handle("PATCH")

    def do_DELETE(self) -> None:
        self._handle("DELETE")

    def do_PUT(self) -> None:
        self._handle("PUT")

    # ---- control --------------------------------------------------------------------
    def _control(self, path: str, body: dict[str, Any]) -> None:
        st = self.state
        name = path.removeprefix("/__ctl/")
        if name == "label":
            st.label = str(body.get("label", ""))
            self._send(200, {"label": st.label})
        elif name == "mode":
            mode = str(body.get("mode", st.mode))
            if mode == "hybrid" and not (st.key and st.upstream):
                self._send(400, {"error": "hybrid needs --upstream and --key-file"})
                return
            st.mode = mode
            self._send(200, {"mode": st.mode})
        elif name == "mock":
            if "memories" in body:
                st.memories = int(body["memories"])
            if "search_latency" in body:
                st.latency = parse_latency(str(body["search_latency"]))
            if "mcp_stateful" in body:
                st.mcp_stateful = bool(body["mcp_stateful"])
            self._send(200, {"memories": st.memories, "search_latency": st.latency, "mcp_stateful": st.mcp_stateful})
        elif name == "active":
            self._send(200, {"active": st.active})
        elif name == "reset":
            with st.lock:
                st.sessions.clear()
            self._send(200, {"reset": True})
        elif name == "state":
            with st.lock:
                summary = {
                    sid: {k: v for k, v in s.items() if k != "messages"} | {"messages": len(s["messages"])}
                    for sid, s in st.sessions.items()
                }
            self._send(200, summary)
        elif name == "messages":
            with st.lock:
                self._send(200, {sid: s["messages"] for sid, s in st.sessions.items()})
        else:
            self._send(404, {"error": "unknown control"})

    # ---- routing --------------------------------------------------------------------
    def _route(self, method: str, path: str, query: dict[str, list[str]], raw: bytes, body: Json) -> Reply:
        st = self.state
        if path == "/mcp":
            return self._mcp(method, raw, body)
        read_only = (method == "GET" and path.startswith(READ_GET)) or (method == "POST" and path in READ_POST)
        if st.mode == "hybrid" and read_only:
            return self._forward(method, path, raw, body)
        if path.startswith("/api/v1/sessions"):
            return self._sessions(method, path, query, body if isinstance(body, dict) else {})
        if path.startswith("/api/v1/tasks/"):
            return self._reply(
                200, {"status": "ok", "result": {"task_id": path.rsplit("/", 1)[-1], "status": "completed"}}
            )
        if st.mode == "mock":
            return self._mock_read(method, path, body)
        return self._reply(
            404,
            {"status": "error", "error": {"code": "NOT_FOUND", "message": f"blocked by test proxy: {method} {path}"}},
            how="blocked",
        )

    def _forward(self, method: str, path: str, raw: bytes, body: Json) -> Reply:
        st = self.state
        info: dict[str, Any] = {}
        data = raw
        if path in READ_POST and isinstance(body, dict) and "session_id" in body:
            data = json.dumps({k: v for k, v in body.items() if k != "session_id"}).encode()
            info["stripped_session_id"] = True
        headers = {"Authorization": f"Bearer {st.key}"}
        headers.update({k: self.headers[k] for k in FORWARDED_HEADERS if self.headers.get(k)})
        if self._upstream is None:
            self._upstream = httpx.Client(timeout=60.0, verify=st.tls)
        t0 = time.time()
        try:
            resp = self._upstream.request(
                method, st.upstream.rstrip("/") + self.path, content=data if method != "GET" else None, headers=headers
            )
        except httpx.HTTPError as exc:
            return self._reply(
                502,
                {"status": "error", "error": {"code": "UPSTREAM", "message": repr(exc)}},
                how="upstream-error",
                info=info,
            )
        info["upstream_ms"] = round((time.time() - t0) * 1000, 1)
        extra = {"Mcp-Session-Id": resp.headers["Mcp-Session-Id"]} if resp.headers.get("Mcp-Session-Id") else {}
        self._send(
            resp.status_code, raw=resp.content, ctype=resp.headers.get("Content-Type", "application/json"), extra=extra
        )
        return resp.status_code, resp.content, "forwarded", info

    def _mock_read(self, method: str, path: str, body: Json) -> Reply:
        st = self.state
        if path == "/health":
            return self._reply(
                200,
                {
                    "status": "ok",
                    "healthy": True,
                    "version": "v0.5.8",
                    "auth_mode": "api_key",
                    "account_id": "default",
                    "user_id": "bench",
                    "role": "admin",
                },
            )
        if path == "/api/v1/system/status":
            return self._reply(200, {"status": "ok", "result": {"initialized": True, "user": "bench"}})
        if path == "/api/v1/fs/ls":
            return self._reply(200, {"status": "ok", "result": []})
        if path == "/api/v1/content/read":
            return self._reply(404, {"status": "error", "error": {"code": "NOT_FOUND", "message": "not found"}})
        if path == "/api/v1/search/search":
            query = str(body.get("query") or "") if isinstance(body, dict) else ""
            delay = search_delay_ms(st.latency, query)
            if delay > 0:
                time.sleep(delay / 1000)
            entries = canned_entries(st.memories)
            result = {
                "rendered": render(entries),
                "digest": "",
                "entries": entries,
                "stats": {
                    "candidates": len(entries),
                    "returned": len(entries),
                    "used_tokens": sum(tokens(e["text"]) for e in entries),
                    "rewrite": "off",
                },
            }
            return self._reply(
                200, {"status": "ok", "result": result}, info={"mock_delay_ms": round(delay, 1)} if delay > 0 else {}
            )
        if path in ("/api/v1/search/find", "/api/v1/search/recall"):
            return self._reply(
                200, {"status": "ok", "result": {"memories": [], "resources": [], "skills": [], "total": 0}}
            )
        return self._reply(
            404,
            {"status": "error", "error": {"code": "NOT_FOUND", "message": f"mock has no {method} {path}"}},
            how="local-unknown",
        )

    # ---- sessions (always local) ----------------------------------------------------
    def _session(self, sid: str, create: bool = False) -> dict[str, Any] | None:
        sessions = self.state.sessions
        if sid not in sessions and create:
            sessions[sid] = {
                "messages": [],
                "pending_tokens": 0,
                "commits": 0,
                "auto_commit_policy": None,
                "created_at": int(time.time() * 1000),
            }
        return sessions.get(sid)

    def _ok(self, result: dict[str, Any], info: dict[str, Any] | None = None) -> Reply:
        return self._reply(200, {"status": "ok", "result": result}, info=info)

    def _not_found(self, sid: str) -> Reply:
        return self._reply(
            404, {"status": "error", "error": {"code": "NOT_FOUND", "message": f"Session {sid} not found"}}
        )

    def _invalid(self, problems: list[str], notes: list[str] | None = None) -> Reply:
        return self._reply(
            422,
            {"status": "error", "error": {"code": "INVALID_ARGUMENT", "message": "; ".join(problems)}},
            how="local-rejected",
            info={"problems": problems, "notes": notes or []},
        )

    def _add_messages(self, sid: str, msgs: list[dict[str, Any]], notes: list[str]) -> Reply:
        s = self._session(sid, create=True)
        assert s is not None
        s["messages"].extend(msgs)
        s["pending_tokens"] += sum(tokens(message_text(m)) for m in msgs)
        return self._ok(
            {
                "session_id": sid,
                "message_count": len(s["messages"]),
                "added": len(msgs),
                "pending_tokens": s["pending_tokens"],
            },
            {"notes": notes},
        )

    def _sessions(self, method: str, path: str, query: dict[str, list[str]], body: dict[str, Any]) -> Reply:
        parts = path.split("/")[4:]  # after /api/v1/sessions
        with self.state.lock:
            if not parts or parts == [""]:
                if method == "POST":
                    sid = str(body.get("session_id") or f"mock-{uuid.uuid4().hex[:8]}")
                    s = self._session(sid, create=True)
                    assert s is not None
                    return self._ok(
                        {
                            "session_id": sid,
                            "uri": f"viking://session/{sid}",
                            "user": {"user_id": "bench"},
                            "auto_commit_policy": s["auto_commit_policy"],
                        }
                    )
                return self._ok({"sessions": [{"session_id": k} for k in self.state.sessions]})
            sid, rest = parts[0], parts[1:]
            if not rest and method == "GET":
                s = self._session(sid, create=query.get("auto_create", ["false"])[0] == "true")
                if s is None:
                    return self._not_found(sid)
                return self._ok(
                    {
                        "session_id": sid,
                        "message_count": len(s["messages"]),
                        "pending_tokens": s["pending_tokens"],
                        "commit_count": s["commits"],
                        "auto_commit_policy": s["auto_commit_policy"],
                    }
                )
            if rest == ["config"] and method == "PATCH":
                s = self._session(sid)
                if s is None:
                    return self._not_found(sid)
                problems = []
                if set(body) - CONFIG_FIELDS:
                    problems.append(f"config fields not allowed: {sorted(set(body) - CONFIG_FIELDS)}")
                policy = body.get("auto_commit_policy")
                if isinstance(policy, dict) and set(policy) - POLICY_FIELDS:
                    problems.append(f"policy fields not allowed: {sorted(set(policy) - POLICY_FIELDS)}")
                if problems:
                    return self._invalid(problems)
                if "auto_commit_policy" in body:
                    s["auto_commit_policy"] = policy
                return self._ok({"session_id": sid, "auto_commit_policy": s["auto_commit_policy"]})
            if rest == ["context"] and method == "GET":
                if self._session(sid) is None:
                    return self._not_found(sid)
                return self._ok({"latest_archive_overview": "", "pre_archive_abstracts": [], "messages": []})
            if rest == ["messages"] and method == "POST":
                errors, notes = validate_message(body)
                return self._invalid(errors, notes) if errors else self._add_messages(sid, [body], notes)
            if rest == ["messages", "batch"] and method == "POST":
                msgs = body.get("messages")
                if not isinstance(msgs, list) or not msgs:
                    return self._invalid(["messages must be a non-empty list"])
                if len(msgs) > 100:
                    return self._invalid([f"{len(msgs)} messages, at most 100"])
                errors, notes = [], []
                for i, m in enumerate(msgs):
                    e, n = validate_message(m)
                    errors += [f"[{i}] {x}" for x in e]
                    notes += [f"[{i}] {x}" for x in n]
                return self._invalid(errors, notes) if errors else self._add_messages(sid, msgs, notes)
            if rest == ["commit"] and method == "POST":
                s = self._session(sid)
                if s is None:
                    return self._not_found(sid)
                s["commits"] += 1
                s["pending_tokens"] = 0
                return self._ok(
                    {
                        "session_id": sid,
                        "status": "accepted",
                        "task_id": f"task-{uuid.uuid4().hex[:8]}",
                        "archived": True,
                    }
                )
        return self._reply(
            404,
            {"status": "error", "error": {"code": "NOT_FOUND", "message": f"mock has no {method} {path}"}},
            how="local-unknown",
        )

    # ---- MCP --------------------------------------------------------------------------
    def _mcp(self, method: str, raw: bytes, body: Json) -> Reply:
        st = self.state
        if method == "GET":
            return self._reply(405, {"error": "no SSE stream"})
        if method == "DELETE":
            if st.mode == "hybrid":
                return self._forward(method, "/mcp", raw, body)
            return self._reply(200, None, ctype="")
        msgs = body if isinstance(body, list) else [body]
        methods = [m.get("method") for m in msgs if isinstance(m, dict)]
        if st.mode == "hybrid":
            if all(m in MCP_READ for m in methods if m):
                return self._forward(method, "/mcp", raw, body)
            blocked = [
                {"jsonrpc": "2.0", "id": m.get("id"), "error": {"code": -32000, "message": "blocked by test proxy"}}
                for m in msgs
                if isinstance(m, dict) and "id" in m
            ]
            payload = blocked if isinstance(body, list) else (blocked[0] if blocked else None)
            return self._reply(200, payload, how="blocked", info={"mcp_methods": methods})
        replies = []
        for m in msgs:
            if not isinstance(m, dict) or "id" not in m:
                continue
            name = m.get("method")
            if name == "initialize":
                asked = (m.get("params") or {}).get("protocolVersion", "2025-03-26")
                result: dict[str, Any] = {
                    "protocolVersion": asked,
                    "capabilities": {"tools": {"listChanged": False}},
                    "serverInfo": {"name": "ov-bench-mock", "version": "0.5.8"},
                }
            elif name == "tools/list":
                result = {"tools": MOCK_TOOLS}
            elif name == "ping":
                result = {}
            else:
                result = {"content": [{"type": "text", "text": "mock"}], "isError": False}
            replies.append({"jsonrpc": "2.0", "id": m["id"], "result": result})
        if not replies:
            return self._reply(202, None, ctype="", info={"mcp_methods": methods})
        extra = (
            {"Mcp-Session-Id": f"mock-{uuid.uuid4().hex[:8]}"} if st.mcp_stateful and "initialize" in methods else {}
        )
        payload = replies if isinstance(body, list) else replies[0]
        return self._reply(200, payload, info={"mcp_methods": methods}, extra=extra)


def make_server(log: Path, port: int = 0, upstream: str = "", key_file: str = "") -> BenchServer:
    """A server bound to 127.0.0.1 (port 0 picks a free one); call `serve_forever` to run it."""
    key = ""
    if key_file:
        key = str(json.loads(Path(key_file).read_text(encoding="utf-8")).get("api_key") or "").strip()
    server = BenchServer(("127.0.0.1", port), Handler)
    server.state = State(log=log.open("a", encoding="utf-8"), upstream=upstream, key=key)
    return server


def main() -> None:
    ap = argparse.ArgumentParser(description="Recording OpenViking stand-in.")
    ap.add_argument("--port", type=int, default=0)
    ap.add_argument("--log", required=True, type=Path)
    ap.add_argument("--upstream", default="")
    ap.add_argument("--key-file", default="")
    args = ap.parse_args()
    if bool(args.upstream) != bool(args.key_file):
        ap.error("--upstream and --key-file go together")
    server = make_server(args.log, args.port, args.upstream, args.key_file)
    print(f"listening {server.server_address[1]}", flush=True)
    server.serve_forever()


if __name__ == "__main__":
    main()
