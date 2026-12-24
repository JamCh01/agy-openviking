"""Runs hooks the way agy does, each plugin against its own recording server.

agy runs a plugin hook as `sh -c <command>` from the plugin folder, with `PLUGIN_ROOT` and
`PLUGIN_DATA` set and the hook payload on stdin, and kills it after the hook's timeout. Every
plugin here gets its own temporary HOME (with an `ovcli.conf` pointing at its server), data folder
and recording server, so nothing touches ~/.gemini or ~/.openviking.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import time
import uuid
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, TypeVar

import psutil
from rich.console import Console

from ov_bench.mock.control import RecordingServer
from ov_bench.paths import Paths
from ov_bench.plugins import Plugin

DUMMY_KEY = "bench-dummy-key-0000"
T = TypeVar("T")


@dataclass
class HookResult:
    rc: int | None
    ms: float
    stdout: str
    stderr: str
    timed_out: bool = False
    skipped: str = ""

    @property
    def json(self) -> Any:
        try:
            return json.loads(self.stdout) if self.stdout.strip() else None
        except ValueError:
            return "<invalid json>"

    def injected(self) -> str:
        """The text the hook asked agy to inject, one block per inject step."""
        j = self.json
        if not isinstance(j, dict):
            return ""
        return "\n".join(str(s.get("systemMessage", {}).get("systemMessage", "")) for s in j.get("injectSteps", []))


@dataclass
class Options:
    upstream: str = ""
    key_file: str = ""
    settings: dict[str, Any] = field(default_factory=dict)
    env: dict[str, dict[str, str]] = field(default_factory=dict)  # by plugin name
    redact: bool = False
    rounds: int = 0
    debug: bool = False


class Bench:
    def __init__(
        self, paths: Paths, plugins: list[Plugin], options: Options, tag: str, console: Console | None = None
    ) -> None:
        self.paths = paths
        self.plugins = plugins
        self.options = options
        self.tag = tag
        self.console = console or Console(stderr=True)
        self.run_dir = paths.run(tag)
        self.run_dir.mkdir(parents=True, exist_ok=True)
        self.workspace = paths.workspace
        self.workspace.mkdir(parents=True, exist_ok=True)
        self.servers: dict[str, RecordingServer] = {}

    def log(self, message: str) -> None:
        self.console.print(message, highlight=False, markup=False)

    # ---- per-plugin folders --------------------------------------------------------------
    def home(self, p: Plugin) -> Path:
        return self.run_dir / "homes" / p.name

    def data(self, p: Plugin) -> Path:
        return self.run_dir / "data" / p.name

    def write_config(self, p: Plugin, url: str, key: str = DUMMY_KEY) -> None:
        conf_dir = self.home(p) / ".openviking"
        conf_dir.mkdir(parents=True, exist_ok=True)
        path = conf_dir / "ovcli.conf"
        path.write_text(
            json.dumps({"url": url, "api_key": key, "plugin": self.options.settings}, indent=2), encoding="utf-8"
        )
        path.chmod(0o600)

    def reset_plugin(self, p: Plugin) -> None:
        """Forget everything the plugin stored (queue, state, config) and point it at its server again."""
        shutil.rmtree(self.home(p), ignore_errors=True)
        shutil.rmtree(self.data(p), ignore_errors=True)
        self.data(p).mkdir(parents=True, exist_ok=True)
        server = self.servers.get(p.name)
        if server is not None:
            if not server.running:
                server.start()
            server.reset()
            server.mode("mock")
            server.mock(memories=0, search_latency="0", mcp_stateful=False)
        self.write_config(p, server.url if server else "http://127.0.0.1:9")

    # ---- servers -----------------------------------------------------------------------------
    @property
    def hybrid(self) -> bool:
        return bool(self.options.upstream and self.options.key_file)

    def server(self, p: Plugin) -> RecordingServer:
        return self.servers[p.name]

    def start_server(self, p: Plugin) -> RecordingServer:
        server = self.servers.get(p.name)
        if server is None:
            server = RecordingServer(
                self.run_dir / "logs" / f"server-{p.name}.jsonl", self.options.upstream, self.options.key_file
            )
            self.servers[p.name] = server
        server.start()
        self.write_config(p, server.url)
        self.data(p).mkdir(parents=True, exist_ok=True)
        return server

    def start(self) -> None:
        for p in self.plugins:
            self.start_server(p)

    def close(self) -> None:
        for server in self.servers.values():
            server.close()

    # ---- hooks ---------------------------------------------------------------------------------
    def env(self, p: Plugin, extra: dict[str, str] | None = None) -> dict[str, str]:
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "LANG": os.environ.get("LANG", "en_US.UTF-8"),
            "TMPDIR": os.environ.get("TMPDIR", "/tmp"),
            "HOME": str(self.home(p)),
            "USER": os.environ.get("USER", "bench"),
            "PLUGIN_ROOT": str(p.root),
            "PLUGIN_DATA": str(self.data(p)),
            "AGY_CLI_DISABLE_AUTO_UPDATE": "true",
        }
        if self.options.debug:
            env["OPENVIKING_DEBUG"] = "1"
            env["OPENVIKING_DEBUG_LOG"] = str(self.run_dir / "logs" / f"debug-{p.name}.log")
        if self.options.redact and p.kind == "ov-agy":
            env["OPENVIKING_REDACT_SECRETS"] = "1"
        env.update(self.options.env.get(p.name, {}))
        env.update(extra or {})
        return env

    def run_hook(
        self, p: Plugin, event: str, payload: dict[str, Any] | bytes, extra_env: dict[str, str] | None = None
    ) -> HookResult:
        spec = p.hooks.get(event)
        if spec is None:
            return HookResult(None, 0.0, "", "", skipped=f"{p.name} registers no {event} hook")
        data = payload if isinstance(payload, bytes) else json.dumps(payload).encode()
        t0 = time.perf_counter()
        try:
            proc = subprocess.run(
                ["sh", "-c", spec.command],
                input=data,
                capture_output=True,
                env=self.env(p, extra_env),
                cwd=p.root,
                timeout=spec.timeout_s,
                check=False,
            )
            rc, out, err, timed_out = proc.returncode, proc.stdout, proc.stderr, False
        except subprocess.TimeoutExpired as exc:
            rc, timed_out = None, True
            out = exc.stdout if isinstance(exc.stdout, bytes) else b""
            err = exc.stderr if isinstance(exc.stderr, bytes) else b""
        ms = (time.perf_counter() - t0) * 1000
        return HookResult(
            rc,
            round(ms, 1),
            out.decode("utf-8", "replace"),
            err.decode("utf-8", "replace")[-4000:],
            timed_out=timed_out,
        )

    def workers(self, p: Plugin) -> list[int]:
        """Processes still running this plugin's code, such as a detached capture worker."""
        pattern = p.worker_pattern
        found = []
        for proc in psutil.process_iter():
            try:
                cmdline = proc.cmdline()
            except (psutil.Error, SystemError):  # it ended just now, or it is another user's
                continue
            if any(pattern in part for part in cmdline):
                found.append(int(proc.pid))
        return found

    def wait_idle(self, p: Plugin, quiet_s: float = 1.0, max_s: float = 60) -> float | None:
        """Seconds until no background process of `p` runs and its server log has been quiet for `quiet_s`."""
        server = self.servers.get(p.name)
        log = server.log if server is not None else None
        t0 = time.monotonic()
        last_size, last_change = -1, time.monotonic()
        while time.monotonic() - t0 < max_s:
            size = log.stat().st_size if log is not None and log.exists() else 0
            if size != last_size:
                last_size, last_change = size, time.monotonic()
            if not self.workers(p) and time.monotonic() - last_change >= quiet_s:
                return round(time.monotonic() - t0, 2)
            time.sleep(0.2)
        return None

    # ---- conversations -----------------------------------------------------------------------
    def conversation(self, p: Plugin, case: str) -> tuple[str, Path]:
        """A fresh agy conversation folder for `p`; returns (conversation id, logs folder)."""
        cid = str(uuid.uuid4())
        base = self.run_dir / "fixtures" / p.name / case
        shutil.rmtree(base, ignore_errors=True)
        logs = base / "brain" / cid / ".system_generated" / "logs"
        logs.mkdir(parents=True)
        return cid, logs

    @staticmethod
    def session_id(p: Plugin, cid: str) -> str:
        return f"{p.session_prefix}{cid}"


def rotate(items: list[T], i: int) -> list[T]:
    """`items` starting at position i, so each round of samples begins with another plugin."""
    if not items:
        return items
    k = i % len(items)
    return items[k:] + items[:k]
