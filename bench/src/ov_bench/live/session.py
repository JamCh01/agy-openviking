"""One real agy process in stream-json mode, fed one turn at a time.

agy reads one NDJSON user message per line and answers each with events that end in a `result`
event. The next turn is written only after that, so the plan can act between turns (stop the
server, relabel it). Every event goes to `<name>.events.jsonl` and agy's own log to
`<name>.agy.log`. A quota or permission error in that log or on stderr stops everything at once:
the process is killed and `AccountStop` raised. Nothing is ever retried.
"""

from __future__ import annotations

import contextlib
import json
import os
import queue
import signal
import subprocess
import threading
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import IO, Any

from ov_bench.live.host import FATAL, fatal_lines

_ID_KEYS = ("conversationId", "conversation_id", "cascadeId", "cascade_id", "sessionId", "session_id")


class AccountStop(RuntimeError):
    """agy reported a quota or permission error; nothing more may be sent."""


class TurnFailed(RuntimeError):
    """A turn ended in an error, or agy stopped answering."""


@dataclass
class Turn:
    label: str
    text: str
    started: float
    ended: float = 0.0
    events: int = 0
    result: dict[str, Any] = field(default_factory=dict)

    @property
    def seconds(self) -> float:
        return self.ended - self.started


def find_id(event: Any) -> str | None:
    """The first conversation id anywhere in an event."""
    if isinstance(event, dict):
        for key in _ID_KEYS:
            value = event.get(key)
            if isinstance(value, str) and value.strip():
                return value.strip()
        for value in event.values():
            found = find_id(value)
            if found:
                return found
    elif isinstance(event, list):
        for value in event:
            found = find_id(value)
            if found:
                return found
    return None


def failed(event: dict[str, Any]) -> str | None:
    """Why a `result` event reports failure, or None."""
    if event.get("is_error") is True or str(event.get("subtype", "")).startswith("error"):
        return str(event.get("error") or event.get("result") or event.get("subtype"))[:300]
    error = event.get("error")
    if error:
        return str(error)[:300]
    return None


class Session:
    def __init__(
        self, agy: Path, cwd: Path, env: dict[str, str], folder: Path, name: str, turn_timeout_s: float = 600.0
    ) -> None:
        self.agy, self.cwd, self.env, self.folder, self.name = agy, cwd, env, folder, name
        self.turn_timeout_s = turn_timeout_s
        self.events_path = folder / f"{name}.events.jsonl"
        self.log_path = folder / f"{name}.agy.log"
        self.stderr_path = folder / f"{name}.stderr"
        self.turns: list[Turn] = []
        self.conversation_id: str | None = None
        self.started = 0.0
        self.exit_code: int | None = None
        self._proc: subprocess.Popen[bytes] | None = None
        self._lines: queue.Queue[bytes | None] = queue.Queue()
        self._events: IO[str] | None = None
        self._offsets: dict[Path, int] = {}

    def __enter__(self) -> Session:
        self.start()
        return self

    def __exit__(self, exc_type: type[BaseException] | None, *exc: object) -> None:
        if exc_type is None:
            self.close()
            return
        # Leaving on an error (or Ctrl-C): stop agy now and keep the error that is on its way out.
        self.kill()
        with contextlib.suppress(AccountStop):
            self.close(max_s=10)

    # ---- process ---------------------------------------------------------------------------
    def start(self) -> None:
        self.folder.mkdir(parents=True, exist_ok=True)
        cmd = [str(self.agy), "--input-format", "stream-json", "--output-format", "stream-json", "-p", ""]
        cmd += ["--log-file", str(self.log_path)]
        self._events = self.events_path.open("a", encoding="utf-8")
        with self.stderr_path.open("ab") as err:
            self._proc = subprocess.Popen(
                cmd, cwd=self.cwd, env=self.env, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=err,
                start_new_session=True,
            )  # fmt: skip
        self.started = time.time()
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self) -> None:
        proc = self._proc
        assert proc is not None
        assert proc.stdout is not None
        for raw in proc.stdout:
            self._lines.put(raw)
        self._lines.put(None)

    def kill(self) -> None:
        proc = self._proc
        if proc is None or proc.poll() is not None:
            return
        for sig in (signal.SIGTERM, signal.SIGKILL):
            try:
                os.killpg(proc.pid, sig)
            except ProcessLookupError:
                return
            try:
                proc.wait(5)
                return
            except subprocess.TimeoutExpired:
                continue

    def close(self, max_s: float = 120.0) -> None:
        """End the session: close stdin, let agy finish (Stop hooks run then), and check its log."""
        proc = self._proc
        if proc is None:
            return
        try:
            if proc.poll() is None and proc.stdin is not None and not proc.stdin.closed:
                proc.stdin.close()
            deadline = time.monotonic() + max_s
            while time.monotonic() < deadline:
                try:
                    raw = self._lines.get(timeout=1.0)
                except queue.Empty:
                    if proc.poll() is not None:
                        break
                    continue
                if raw is None:
                    break
                self._record(raw)
            try:
                proc.wait(max(1.0, deadline - time.monotonic()))
            except subprocess.TimeoutExpired:
                self.kill()
            self.exit_code = proc.poll()
            self._check_logs()
        finally:
            if self._events is not None:
                self._events.close()
                self._events = None

    # ---- turns -----------------------------------------------------------------------------
    def send(self, label: str, text: str) -> Turn:
        proc = self._proc
        assert proc is not None
        assert proc.stdin is not None
        turn = Turn(label, text, time.time())
        message = {"event": "user", "message": {"role": "user", "content": [{"type": "text", "text": text}]}}
        proc.stdin.write((json.dumps(message, ensure_ascii=False) + "\n").encode())
        proc.stdin.flush()
        deadline = time.monotonic() + self.turn_timeout_s
        while True:
            self._check_logs()
            try:
                raw = self._lines.get(timeout=1.0)
            except queue.Empty:
                if time.monotonic() > deadline:
                    self.kill()
                    raise TurnFailed(f"no result for {label} within {self.turn_timeout_s:.0f} s") from None
                continue
            if raw is None:
                code = proc.wait()
                self._check_logs()
                raise TurnFailed(f"agy exited ({code}) during {label}; see {self.stderr_path}")
            event = self._record(raw)
            turn.events += 1
            if event.get("event") == "result":
                turn.ended, turn.result = time.time(), event
                self._check_logs()
                why = failed(event)
                if why:
                    self.kill()
                    if FATAL.search(why):
                        raise AccountStop(f"{label}: {why[:200]}")
                    raise TurnFailed(f"{label} ended in an error: {why}")
                self.turns.append(turn)
                return turn

    def _record(self, raw: bytes) -> dict[str, Any]:
        line = raw.decode("utf-8", "replace").rstrip("\n")
        if self._events is not None:
            self._events.write(line + "\n")
            self._events.flush()
        try:
            event = json.loads(line)
        except ValueError:
            return {"event": "unparsed"}
        if not isinstance(event, dict):
            return {"event": "unparsed"}
        if self.conversation_id is None:
            self.conversation_id = find_id(event)
        return event

    def _check_logs(self) -> None:
        """Raise AccountStop (after killing agy) on a quota or permission error in its log or stderr."""
        problems: list[str] = []
        for path in (self.log_path, self.stderr_path):
            if not path.exists():
                continue
            with path.open("rb") as fh:
                fh.seek(self._offsets.get(path, 0))
                chunk = fh.read()
            # A line still being written is read again once it is complete, unless agy is gone.
            if self._proc is not None and self._proc.poll() is None and not chunk.endswith(b"\n"):
                chunk = chunk[: chunk.rfind(b"\n") + 1]
            self._offsets[path] = self._offsets.get(path, 0) + len(chunk)
            text = chunk.decode("utf-8", "replace")
            if path == self.log_path:
                problems += fatal_lines(text, path.name)
            else:
                problems += [f"{path.name}: {line[:200]}" for line in text.splitlines() if FATAL.search(line)]
        if problems:
            self.kill()
            raise AccountStop("; ".join(problems[:3]))
