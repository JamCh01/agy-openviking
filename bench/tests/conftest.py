"""Shared fixtures: an in-process recording server, a stand-in upstream, and a fake plugin."""

from __future__ import annotations

import contextlib
import json
import shlex
import sys
import threading
from collections.abc import Iterator
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, cast

import httpx
import pytest

from ov_bench.mock.server import BenchServer, make_server

UPSTREAM_KEY = "upstream-key-that-must-stay-private"


@dataclass
class Running:
    """A recording server serving from a thread of the test process."""

    url: str
    server: BenchServer
    log: Path
    http: httpx.Client

    def ctl(self, name: str, body: dict[str, Any] | None = None) -> httpx.Response:
        return self.http.post(f"{self.url}/__ctl/{name}", json=body or {})

    def entries(self) -> list[dict[str, Any]]:
        if not self.log.exists():
            return []
        return [json.loads(line) for line in self.log.read_text(encoding="utf-8").splitlines()]


@dataclass
class Upstream:
    url: str
    seen: list[dict[str, Any]] = field(default_factory=list)
    closed: list[int] = field(default_factory=list)  # the client ports of the connections that ended


class _UpstreamServer(ThreadingHTTPServer):
    daemon_threads = True
    seen: list[dict[str, Any]]
    closed: list[int]


class _UpstreamHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, format: str, *args: Any) -> None:
        """Quiet."""

    def finish(self) -> None:
        super().finish()
        cast(_UpstreamServer, self.server).closed.append(self.client_address[1])

    def _any(self) -> None:
        length = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(length) if length else b""
        cast(_UpstreamServer, self.server).seen.append(
            {
                "method": self.command,
                "path": self.path,
                "headers": {k.lower(): v for k, v in self.headers.items()},
                "body": json.loads(raw) if raw else None,
                "port": self.client_address[1],
            }
        )
        data = json.dumps({"status": "ok", "result": {"from": "upstream"}}).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    do_GET = do_POST = do_PATCH = do_PUT = do_DELETE = _any


@contextlib.contextmanager
def serving(server: ThreadingHTTPServer) -> Iterator[None]:
    thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)
    thread.start()
    try:
        yield
    finally:
        server.shutdown()
        server.server_close()
        thread.join(5)


@pytest.fixture
def upstream() -> Iterator[Upstream]:
    """A stand-in for the real server that records every request reaching it."""
    server = _UpstreamServer(("127.0.0.1", 0), _UpstreamHandler)
    server.seen, server.closed = [], []
    with serving(server):
        yield Upstream(f"http://127.0.0.1:{server.server_address[1]}", server.seen, server.closed)


@contextlib.contextmanager
def running(log: Path, upstream: str = "", key_file: str = "") -> Iterator[Running]:
    server = make_server(log, 0, upstream, key_file)
    try:
        with httpx.Client(timeout=10) as http, serving(server):
            yield Running(f"http://127.0.0.1:{server.server_address[1]}", server, log, http)
    finally:
        server.state.log.close()


@pytest.fixture
def recording(tmp_path: Path) -> Iterator[Running]:
    """A recording server in mock mode."""
    with running(tmp_path / "server.jsonl") as r:
        yield r


@pytest.fixture
def hybrid(tmp_path: Path, upstream: Upstream) -> Iterator[tuple[Running, Upstream]]:
    """A recording server that may forward read-only calls to the stand-in upstream."""
    key_file = tmp_path / "ovcli.conf"
    key_file.write_text(json.dumps({"url": upstream.url, "api_key": UPSTREAM_KEY}), encoding="utf-8")
    with running(tmp_path / "server.jsonl", upstream.url, str(key_file)) as r:
        yield r, upstream


# ---- a fake plugin, so the harness runs without cargo or Node ---------------------------
FAKE_HOOK = r"""
import json, sys, time

event = sys.argv[1]
raw = sys.stdin.read()


def strings(value):
    if isinstance(value, str):
        yield value
    elif isinstance(value, dict):
        for item in value.values():
            yield from strings(item)
    elif isinstance(value, list):
        for item in value:
            yield from strings(item)


if event == "pre-tool":
    try:
        args = json.loads(raw)["toolCall"]["args"]
    except ValueError:
        sys.exit(0)
    if any(s.strip().lower().startswith("viking://") for s in strings(args)):
        reason = "file tools cannot open viking:// URIs\nuse the openviking MCP read tool"
        print(json.dumps({"decision": "deny", "reason": reason}))
elif event == "session-start":
    text = '<openviking-context source="start">hello</openviking-context>'
    print(json.dumps({"injectSteps": [{"systemMessage": {"systemMessage": text}}]}))
elif event == "env":
    import os
    names = ("HOME", "PLUGIN_ROOT", "PLUGIN_DATA", "OPENVIKING_REDACT_SECRETS")
    print(json.dumps({k: os.environ.get(k) for k in names}))
elif event == "slow":
    time.sleep(10)
"""
FAKE_MATCHER = ".*(file|dir|grep|glob|find_by_name|codebase_search).*"


def write_fake_plugin(root: Path) -> Path:
    """A plugin folder in ov-agy's layout whose hooks are a small Python script."""
    (root / "scripts").mkdir(parents=True)
    (root / ".antigravity-plugin").mkdir()
    (root / "scripts" / "hook.py").write_text(FAKE_HOOK, encoding="utf-8")
    python = shlex.quote(sys.executable)

    def hook(event: str, timeout: float) -> dict[str, Any]:
        return {"type": "command", "command": f"{python} -I ./scripts/hook.py {event}", "timeout": timeout}

    hooks = {
        "fake": {
            "enabled": True,
            "SessionStart": [hook("session-start", 5)],
            "PreInvocation": [hook("env", 5)],
            "PreToolUse": [{"matcher": FAKE_MATCHER, "hooks": [hook("pre-tool", 5)]}],
            "Stop": [hook("slow", 0.5)],
        }
    }
    (root / "hooks.json").write_text(json.dumps(hooks), encoding="utf-8")
    mcp = {"mcpServers": {"fake": {"command": "sh", "args": ["${PLUGIN_ROOT}/scripts/mcp"], "env": {"X": "1"}}}}
    (root / "mcp_config.json").write_text(json.dumps(mcp), encoding="utf-8")
    (root / ".antigravity-plugin" / "plugin.json").write_text(json.dumps({"version": "9.9.9"}), encoding="utf-8")
    return root


@pytest.fixture
def fake_plugin_root(tmp_path: Path) -> Path:
    return write_fake_plugin(tmp_path / "fake-plugin")
