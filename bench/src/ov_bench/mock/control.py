"""A recording server in its own process, and the control API the suites drive it with."""

from __future__ import annotations

import json
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

import httpx


class RecordingServer:
    """Starts `ov_bench.mock.server` on a free port and keeps that port across restarts."""

    def __init__(self, log: Path, upstream: str = "", key_file: str = "") -> None:
        self.log = log
        self.upstream = upstream
        self.key_file = key_file
        self.port = 0
        self._proc: subprocess.Popen[bytes] | None = None
        self._http = httpx.Client(timeout=10.0)

    # ---- process ---------------------------------------------------------------------
    def start(self) -> RecordingServer:
        self.stop()
        self.log.parent.mkdir(parents=True, exist_ok=True)
        cmd = [sys.executable, "-I", "-m", "ov_bench.mock.server", "--port", str(self.port), "--log", str(self.log)]
        if self.upstream and self.key_file:
            cmd += ["--upstream", self.upstream, "--key-file", self.key_file]
        with self.log.with_suffix(".stderr").open("ab") as err:
            self._proc = subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=err, start_new_session=True)
        assert self._proc.stdout is not None
        line = self._proc.stdout.readline().decode().strip()
        if not line.startswith("listening "):
            self.stop()
            raise RuntimeError(f"recording server did not start (got {line!r}); see {self.log.with_suffix('.stderr')}")
        self.port = int(line.split()[1])
        return self

    def stop(self) -> None:
        if self._proc is None:
            return
        self._proc.terminate()
        try:
            self._proc.wait(5)
        except subprocess.TimeoutExpired:
            self._proc.kill()
            self._proc.wait(5)
        self._proc = None

    @property
    def running(self) -> bool:
        return self._proc is not None and self._proc.poll() is None

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    # ---- control ---------------------------------------------------------------------
    def ctl(self, name: str, body: dict[str, Any] | None = None) -> Any:
        resp = self._http.post(f"{self.url}/__ctl/{name}", json=body or {})
        resp.raise_for_status()
        return resp.json() if resp.content else None

    def label(self, text: str) -> None:
        self.ctl("label", {"label": text})

    def mode(self, mode: str) -> None:
        self.ctl("mode", {"mode": mode})

    def mock(
        self, *, memories: int | None = None, search_latency: str | None = None, mcp_stateful: bool | None = None
    ) -> None:
        body: dict[str, Any] = {}
        if memories is not None:
            body["memories"] = memories
        if search_latency is not None:
            body["search_latency"] = search_latency
        if mcp_stateful is not None:
            body["mcp_stateful"] = mcp_stateful
        self.ctl("mock", body)

    def reset(self) -> None:
        self.ctl("reset")

    def messages(self) -> dict[str, list[dict[str, Any]]]:
        result: dict[str, list[dict[str, Any]]] = self.ctl("messages")
        return result

    def session(self, sid: str) -> list[dict[str, Any]]:
        return self.messages().get(sid, [])

    def settle(self, max_s: float = 65.0) -> bool:
        """Wait until every request is answered, also those whose client gave up; `False` after `max_s`."""
        deadline = time.monotonic() + max_s
        while self.ctl("active")["active"]:
            if time.monotonic() >= deadline:
                return False
            time.sleep(0.02)
        return True

    # ---- the request log -------------------------------------------------------------
    def position(self) -> int:
        """The end of the log, as the `start` of a later `entries`."""
        return self.log.stat().st_size if self.log.exists() else 0

    def entries(self, label: str | None = None, prefix: str | None = None, start: int = 0) -> list[dict[str, Any]]:
        if not self.log.exists():
            return []
        out = []
        with self.log.open("rb") as fh:
            fh.seek(start)
            for line in fh:
                entry: dict[str, Any] = json.loads(line)
                lab = str(entry.get("label", ""))
                if (label is None or lab == label) and (prefix is None or lab.startswith(prefix)):
                    out.append(entry)
        return out

    def close(self) -> None:
        self.stop()
        self._http.close()
