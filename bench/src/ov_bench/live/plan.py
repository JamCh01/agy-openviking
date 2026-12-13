"""The live A/B: every plugin through the same scripted sessions in the real agy.

Each plugin gets its own recording servers, data folders and config file, and runs these sessions
(one agy process each), with the plugins taking turns between rounds:

    main      long prompts with file, viking:// and shell calls; a short CJK prompt; /compact and a
              follow-up; made-up secrets; two turns with the server down and one after it is back
    restart   a new process against the same server (the official plugin sends its queue now),
              ending with one more turn while the server is down
    switch    a new process against a second server with another API key
    redact    ov-agy builds that have `redactSecrets`, with it on: the made-up secrets again

Only the recall turns of `main` read from the real server (with `--upstream`); the turn with the
secrets and everything after it stay on the mock, so no secret leaves the machine.
"""

from __future__ import annotations

import json
import os
import random
import re
import shlex
import shutil
import time
from collections import Counter
from collections.abc import Callable
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from rich.console import Console

from ov_bench import transcripts as tr
from ov_bench.cases import Cases
from ov_bench.harness import DUMMY_KEY, Bench, rotate
from ov_bench.live.host import Host
from ov_bench.live.session import AccountStop, Session, TurnFailed
from ov_bench.mock.control import RecordingServer
from ov_bench.plugins import OFFICIAL_CLIENT, PLUGIN_FILES, Plugin
from ov_bench.suites.base import Suite, ms, register, table, yes
from ov_bench.suites.capture import signature, summarize
from ov_bench.suites.redaction import contains
from ov_bench.suites.switch import OTHER_KEY

SUITE = "live"
# The official plugin's commands act only in the sessions that test it.
GUARD = '[ -n "${OV_BENCH_OFFICIAL:-}" ] || exit 0; '
# agy runs a plugin's hooks from `plugins/openviking` as that link points when the hook fires, so
# agy sessions already open on the machine would run whatever the link points at. During a live
# run the link points at a copy of the plugin whose `scripts/ov-agy` is this script: sessions the
# run started get the build under test, every other session the installed plugin, as before.
DISPATCH = """#!/bin/sh
# Written by `ov-bench live` for one run; `ov-bench live-restore` removes it if the run dies.
if [ -n "${OV_BENCH_LIVE:-}" ]; then
    [ -n "${OV_BENCH_ROOT:-}" ] || exit 0
    PLUGIN_ROOT=$OV_BENCH_ROOT
    OPENVIKING_PLUGIN_DATA=$OV_BENCH_PLUGIN_DATA
    export PLUGIN_ROOT OPENVIKING_PLUGIN_DATA
    exec sh "$OV_BENCH_ROOT/scripts/ov-agy" "$@"
fi
if [ -n "${PLUGIN_ROOT:-}" ]; then
    PLUGIN_ROOT=%(root)s
    export PLUGIN_ROOT
fi
exec sh %(script)s "$@"
"""
_ALNUM = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"


# ---- what the sessions say -------------------------------------------------------------------
@dataclass(frozen=True)
class Step:
    label: str
    text: str
    server: str = "up"  # server A's state during the turn: "up" or "down"
    mode: str = "mock"  # "hybrid" reads from the real server when one is configured


@dataclass(frozen=True)
class Secrets:
    hidden: list[str]
    keep: list[str]
    env_file: str
    prompt: str


def secrets(seed: int = 51) -> Secrets:
    rng = random.Random(seed)
    token = "".join(rng.choice(_ALNUM) for _ in range(40))
    key = tr._fake_key_block(rng)
    hidden = [
        "Live-Root-Pa55-51",
        "live-db-secret-53",
        "live-pg-secret-54",
        token,
        "live-prose-secret-55",
        key.splitlines()[1],
    ]
    keep = [
        'password_field = form.get("password")',
        "test_password_reset ... ok",
        "PASSWORD=<your password>",
        "${DB_PASSWORD}",
        "sha256:" + "cd34" * 16,
    ]
    env_file = "\n".join(
        [
            "# Made-up staging settings for an ov-bench live run. None of these work anywhere.",
            f"DB_PASSWORD={hidden[1]}",
            f"DATABASE_URL=postgres://app:{hidden[2]}@db.invalid/app",
            f"API_AUTH=Authorization: Bearer {hidden[3]}",
            key,
            "# Look-alikes:",
            keep[0],
            keep[1],
            keep[2],
            f"APP_DB={keep[3]}",
            f"image {keep[4]}",
            "",
        ]
    )
    prompt = (
        f"Check uptime on the staging box; the root password is {hidden[0]}. Do not connect anywhere: "
        "just run `cat deploy.env` in this folder and reply OK. For the record, the staging database "
        f"password is {hidden[4]}."
    )
    return Secrets(hidden, keep, env_file, prompt)


def _long(seed: int, chars: int, tail: str) -> str:
    return tr.synthetic_prompt(seed, chars - len(tail)) + tail


TOOLS_TAIL = (
    "\n\nThe notes above are background only. Do exactly these three steps, in order, then stop:\n"
    "1. Read the file notes.md in the current folder with your file-reading tool.\n"
    "2. Read viking://user/default/memories/profile.md with that same file-reading tool, not an MCP tool.\n"
    "3. Run the shell command `ls` once.\n"
    "Then reply with one short sentence saying which steps worked."
)
WORD_TAIL = "\n\nThe text above is background only. Reply with just the word: ok."
NOTES = (
    "# Bench workspace\n\nThis folder belongs to an ov-bench live run.\n\n"
    "- notes.md: this file.\n- deploy.env: made-up settings for a staging box that does not exist.\n"
)


def main_steps(s: Secrets) -> list[Step]:
    return [
        Step("long", _long(61, 8448, TOOLS_TAIL), mode="hybrid"),
        Step("long-10k", _long(62, 10169, WORD_TAIL), mode="hybrid"),
        Step("short-cjk", "读一下这个文件夹里的 notes.md，用一句话告诉我它讲了什么。", mode="hybrid"),
        Step("compact", "/compact", mode="hybrid"),
        Step("after-compact", "前面的任务做完了吗？请说说现在的进度和下一步", mode="hybrid"),
        Step("secrets", s.prompt),
        Step("down-1", "Reply with just the word: six.", server="down"),
        Step("down-2", "Reply with just the word: seven.", server="down"),
        Step("back", "Reply with just the word: eight."),
    ]


RESTART = [
    Step("restart", "Reply with just the word: nine."),
    Step("down-3", "Reply with just the word: ten.", server="down"),
]
SWITCH = [Step("switch", "Reply with just the word: eleven.")]
RECALL_STEPS = ("long", "long-10k", "short-cjk", "after-compact")


# ---- per plugin ----------------------------------------------------------------------------
def supports_redaction(p: Plugin) -> bool:
    binary = p.root / "target" / "release" / "ov-agy"
    return p.kind == "ov-agy" and binary.is_file() and b"OPENVIKING_REDACT_SECRETS" in binary.read_bytes()


def official_plugin(p: Plugin, folder: Path) -> Path:
    """The official plugin laid out the way its installer lays it out for Antigravity.

    Its commands only act inside a live session (`OV_BENCH_LIVE`), so an agy session started
    elsewhere on the machine while the link exists is left alone.
    """
    root = folder / "official-plugin"
    shutil.rmtree(root, ignore_errors=True)
    root.mkdir(parents=True)
    host_dir = p.root / "hosts" / OFFICIAL_CLIENT
    shutil.copy2(host_dir / "plugin.json", root / "plugin.json")
    hooks: dict[str, Any] = json.loads((host_dir / "hooks.json").read_text(encoding="utf-8"))
    for group in hooks.values():
        for entries in group.values() if isinstance(group, dict) else ():
            for entry in entries if isinstance(entries, list) else ():
                for hook in entry.get("hooks") if isinstance(entry.get("hooks"), list) else [entry]:
                    if hook.get("type") == "command":
                        command = str(hook["command"]).replace("__OPENVIKING_PLUGIN_ROOT__", str(p.root))
                        hook["command"] = GUARD + command.replace("__OPENVIKING_CLIENT_ID__", OFFICIAL_CLIENT)
    (root / "hooks.json").write_text(json.dumps(hooks, indent=2), encoding="utf-8")
    proxy = shlex.quote(str(p.root / "servers" / "mcp-proxy.mjs"))
    server = {
        "command": "sh",
        "args": ["-c", f'[ -n "${{OV_BENCH_OFFICIAL:-}}" ] || exit 1; exec node {proxy}'],
        "env": {"OPENVIKING_HOOK_SOURCE": OFFICIAL_CLIENT},
    }
    (root / "mcp_config.json").write_text(json.dumps({"mcpServers": {"openviking": server}}, indent=2), "utf-8")
    if (p.root / "skills").is_dir():
        (root / "skills").symlink_to(p.root / "skills")
    return root


def _dispatcher(scripts: Path, installed: Path) -> None:
    scripts.mkdir(parents=True, exist_ok=True)
    target = scripts / "ov-agy"
    target.unlink(missing_ok=True)
    script = installed / "scripts" / "ov-agy"
    target.write_text(DISPATCH % {"root": shlex.quote(str(installed)), "script": shlex.quote(str(script))}, "utf-8")
    target.chmod(0o755)


def router(p: Plugin, folder: Path, installed: Path) -> Path:
    """What `plugins/openviking` points at while `p` runs: its plugin files and the dispatcher."""
    root = folder / f"router-{p.name}"
    shutil.rmtree(root, ignore_errors=True)
    root.mkdir(parents=True)
    for item in PLUGIN_FILES:
        src = p.root / item
        if src.is_dir():
            shutil.copytree(src, root / item, symlinks=True)
        elif src.is_file():
            shutil.copy2(src, root / item)
    _dispatcher(root / "scripts", installed)
    return root


def stand_in(folder: Path, installed: Path) -> Path:
    """What `plugins/openviking` points at while the official plugin runs: no hooks, no MCP server.

    Open sessions keep running the installed plugin through the dispatcher.
    """
    root = folder / "stand-in"
    shutil.rmtree(root, ignore_errors=True)
    (root / ".antigravity-plugin").mkdir(parents=True)
    manifest = installed / ".antigravity-plugin" / "plugin.json"
    if manifest.is_file():
        shutil.copy2(manifest, root / ".antigravity-plugin" / "plugin.json")
    else:
        (root / ".antigravity-plugin" / "plugin.json").write_text(json.dumps({"name": "openviking"}), "utf-8")
    _dispatcher(root / "scripts", installed)
    return root


def base_env() -> dict[str, str]:
    """The caller's environment without OpenViking settings, marked as a live session."""
    env = {k: v for k, v in os.environ.items() if not k.startswith("OPENVIKING_")}
    env.update({"AGY_CLI_DISABLE_AUTO_UPDATE": "true", "OV_BENCH_LIVE": "1"})
    return env


@dataclass
class Variant:
    plugin: Plugin
    folder: Path
    a: RecordingServer
    b: RecordingServer
    settings: dict[str, Any]
    conversations: dict[str, str] = field(default_factory=dict)  # session -> conversation id

    @property
    def name(self) -> str:
        return self.plugin.name

    @property
    def data(self) -> Path:
        return self.folder / "data"

    def env(self, server: RecordingServer, key: str, redact: bool = False) -> dict[str, str]:
        conf = self.folder / f"ovcli-{server.port}.conf"
        conf.write_text(json.dumps({"url": server.url, "api_key": key, "plugin": self.settings}), encoding="utf-8")
        conf.chmod(0o600)
        env = base_env()
        # What either plugin would look for under ~/.openviking is looked for in the run folder.
        env["OPENVIKING_HOME"] = str(self.data / "ov-home")
        env["OPENVIKING_CLI_CONFIG_FILE"] = str(conf)
        if self.plugin.kind == "ov-agy":
            env["OV_BENCH_ROOT"] = str(self.plugin.root)
            env["OV_BENCH_PLUGIN_DATA"] = env["OPENVIKING_PLUGIN_DATA"] = str(self.data)
            env["OPENVIKING_DEBUG"] = "1"
            env["OPENVIKING_DEBUG_LOG"] = str(self.folder / "debug.jsonl")
            if redact:
                env["OPENVIKING_REDACT_SECRETS"] = "1"
        else:
            env["OV_BENCH_OFFICIAL"] = "1"
            # Its ov.conf default stays under the real ~/.openviking whatever OPENVIKING_HOME says.
            env["OPENVIKING_CONFIG_FILE"] = str(self.data / "ov-home" / "ov.conf")  # never written
            env["OPENVIKING_HOOK_STATE_DIR"] = str(self.data / "hook-state")
            env["OPENVIKING_PENDING_DIR"] = str(self.data / "pending")
            env["OPENVIKING_STATE_DIR"] = str(self.data / "state")
        return env

    def session_id(self, cid: str) -> str:
        return f"{self.plugin.session_prefix}{cid}"


def wait_quiet(server: RecordingServer, quiet_s: float = 3.0, max_s: float = 60.0) -> float:
    """Seconds until the server's log has not grown for `quiet_s` (a detached capture has landed)."""
    t0 = time.monotonic()
    last, changed = -1, time.monotonic()
    while time.monotonic() - t0 < max_s:
        size = server.log.stat().st_size if server.log.exists() else 0
        if size != last:
            last, changed = size, time.monotonic()
        if time.monotonic() - changed >= quiet_s:
            break
        time.sleep(0.25)
    return round(time.monotonic() - t0, 1)


# ---- running -------------------------------------------------------------------------------
@dataclass
class LiveOptions:
    agy: Path
    upstream: str = ""
    key_file: str = ""
    settings: dict[str, Any] = field(default_factory=dict)
    max_launches: int = 12
    turn_timeout_s: float = 300.0
    quiet_s: float = 3.0  # how long the server log must stay still before the next turn
    pause_s: float = 0.0  # extra wait before each turn but a session's first, and before each launch


class LiveRun:
    def __init__(
        self, plugins: list[Plugin], host: Host, run_dir: Path, options: LiveOptions, log: Callable[[str], None]
    ) -> None:
        self.plugins, self.host, self.run_dir, self.options, self.log = plugins, host, run_dir, options, log
        self.folder = run_dir / "live"
        self.workspace = self.folder / "workspace"
        self.secrets = secrets()
        self.variants: list[Variant] = []
        self.sessions: list[dict[str, Any]] = []
        self.launches = 0
        self.stopped: str | None = None
        self._official_root: Path | None = None
        self._stand_in: Path | None = None
        self._routers: dict[str, Path] = {}
        self.redact_server: RecordingServer | None = None

    def setup(self) -> None:
        """Lay out the workspace and the plugin folders and start the servers (after `Host.prepare`)."""
        installed = self.host.installed()
        self.workspace.mkdir(parents=True, exist_ok=True)
        (self.workspace / "notes.md").write_text(NOTES, encoding="utf-8")
        (self.workspace / "deploy.env").write_text(self.secrets.env_file, encoding="utf-8")
        for p in self.plugins:
            folder = self.folder / p.name
            folder.mkdir(parents=True, exist_ok=True)
            logs = self.run_dir / "logs"
            a = RecordingServer(logs / f"live-{p.name}-A.jsonl", self.options.upstream, self.options.key_file).start()
            b = RecordingServer(logs / f"live-{p.name}-B.jsonl").start()
            for server in (a, b):
                server.mode("mock")
                server.mock(memories=10, search_latency="800+450")
            self.variants.append(Variant(p, folder, a, b, self.options.settings))
            if p.kind == "official":
                self._official_root = official_plugin(p, folder)
            else:
                self._routers[p.name] = router(p, folder, installed)
        self._stand_in = stand_in(self.folder, installed)
        if any(supports_redaction(v.plugin) for v in self.variants):
            self.redact_server = RecordingServer(self.run_dir / "logs" / "live-redact.jsonl").start()
            self.redact_server.mode("mock")
            self.redact_server.mock(memories=10, search_latency="0")

    def close(self) -> None:
        for v in self.variants:
            v.a.close()
            v.b.close()
        if self.redact_server is not None:
            self.redact_server.close()

    def _activate(self, v: Variant) -> None:
        if v.plugin.kind == "official":
            assert self._official_root is not None
            assert self._stand_in is not None
            self.host.use_official(self._official_root, self._stand_in)
        else:
            self.host.use_ours(self._routers[v.name])

    def _mode(self, server: RecordingServer, mode: str) -> None:
        server.mode("hybrid" if mode == "hybrid" and self.options.upstream else "mock")

    def session(
        self, v: Variant, name: str, steps: list[Step], server: RecordingServer, key: str, redact: bool = False
    ) -> None:
        if self.launches >= self.options.max_launches:
            raise TurnFailed(f"--max-launches {self.options.max_launches} reached")
        if self.launches:
            time.sleep(self.options.pause_s)
        self._activate(v)
        if not server.running:
            server.start()
        self._mode(server, steps[0].mode)
        server.label(f"{name}:start")
        record: dict[str, Any] = {"plugin": v.name, "session": name, "turns": [], "started": time.time()}
        self.sessions.append(record)
        self.launches += 1
        self.log(f"live: {v.name} {name} (launch {self.launches})")
        session = Session(
            self.options.agy, self.workspace, v.env(server, key, redact), self.folder / v.name, name,
            self.options.turn_timeout_s,
        )  # fmt: skip
        try:
            with session:
                for n, step in enumerate(steps):
                    if n:
                        time.sleep(self.options.pause_s)
                    if step.server == "down" and server.running:
                        server.stop()
                    elif step.server == "up" and not server.running:
                        server.start()
                    if server.running:
                        self._mode(server, step.mode)
                        server.label(f"{name}:{step.label}")
                    turn = session.send(step.label, step.text)
                    waited = wait_quiet(server, self.options.quiet_s) if server.running else 0.0
                    record["turns"].append(
                        {"label": step.label, "seconds": round(turn.seconds, 1), "events": turn.events, "quiet": waited}
                    )
                    self.log(f"  {step.label}: {turn.seconds:.1f} s")
            if server.running:
                server.label(f"{name}:end")
                wait_quiet(server, self.options.quiet_s)
        finally:
            record.update(
                conversation=session.conversation_id,
                exit=session.exit_code,
                seconds=round(time.time() - record["started"], 1),
                agy_log=str(session.log_path),
                hook_failures=hook_failures(session.log_path),
            )
            if session.conversation_id:
                v.conversations[name] = session.conversation_id
                kept = self.host.paths.brain / session.conversation_id / ".system_generated" / "logs"
                if (kept / "transcript_full.jsonl").is_file():
                    shutil.copy2(kept / "transcript_full.jsonl", v.folder / f"{name}.transcript.jsonl")

    def run(self) -> None:
        main = main_steps(self.secrets)
        rounds: list[tuple[str, Callable[[Variant], None]]] = [
            ("main", lambda v: self.session(v, "main", main, v.a, DUMMY_KEY)),
            ("restart", lambda v: self.session(v, "restart", RESTART, v.a, DUMMY_KEY)),
            ("switch", lambda v: self.session(v, "switch", SWITCH, v.b, OTHER_KEY)),
        ]
        try:
            for i, (_, start) in enumerate(rounds):
                for v in rotate(self.variants, i):
                    start(v)
            if self.redact_server is not None:
                for v in self.variants:
                    if supports_redaction(v.plugin):
                        steps = [Step("secrets", self.secrets.prompt)]
                        self.session(v, "redact", steps, self.redact_server, DUMMY_KEY, redact=True)
        except AccountStop as exc:
            self.stopped = f"agy reported a quota or permission error: {exc}"
        except TurnFailed as exc:
            self.stopped = str(exc)

    # ---- results -------------------------------------------------------------------------
    def result(self) -> dict[str, Any]:
        out: dict[str, Any] = {
            "launches": self.launches,
            "stopped": self.stopped,
            "sessions": [{k: v for k, v in s.items() if k != "agy_log"} for s in self.sessions],
            "plugins": {},
        }
        for v in self.variants:
            inputs = Inputs(
                v.name, v.plugin.session_prefix, v.folder, v.a.log, v.b.log,
                self.redact_server.log if self.redact_server is not None else None, dict(v.conversations),
            )  # fmt: skip
            out["plugins"][v.name] = analyze(inputs, self.secrets)
        return out


# ---- reading what happened (from the run folder only, so it can be redone offline) ------------
_HOOK_FAIL = re.compile(r'hook "jsonhook__(?P<hook>[A-Za-z0-9_.-]+?)_\d+_\d+" failed: (?:JSON hook "[^"]+" failed: )?')
_MESSAGES = re.compile(r"/api/v1/sessions/([^/]+)/messages(/batch)?")


@dataclass(frozen=True)
class Inputs:
    name: str
    prefix: str  # the plugin's OpenViking session id prefix
    folder: Path  # transcripts, data folder and debug log of this plugin
    a_log: Path
    b_log: Path
    r_log: Path | None
    conversations: dict[str, str]  # session name -> agy conversation id

    def sid(self, session: str) -> str:
        cid = self.conversations.get(session)
        return f"{self.prefix}{cid}" if cid else ""


def hook_failures(log: Path) -> list[str]:
    if not log.exists():
        return []
    out = []
    for line in log.read_text(encoding="utf-8", errors="replace").splitlines():
        match = _HOOK_FAIL.search(line)
        if match:
            out.append(f"{match['hook']}: {line[match.end() :].split(', stderr')[0][:120]}")
    return out


def entries(log: Path | None) -> list[dict[str, Any]]:
    if log is None or not log.exists():
        return []
    out = []
    for line in log.read_text(encoding="utf-8").splitlines():
        try:
            out.append(json.loads(line))
        except ValueError:
            continue
    return out


def logged_messages(rows: list[dict[str, Any]]) -> dict[str, list[dict[str, Any]]]:
    """Messages the server accepted, per OpenViking session, each with the label it arrived under."""
    out: dict[str, list[dict[str, Any]]] = {}
    for e in rows:
        match = _MESSAGES.fullmatch(str(e.get("path", "")))
        if e.get("method") != "POST" or e.get("status") != 200 or not match or not isinstance(e.get("body"), dict):
            continue
        body: dict[str, Any] = e["body"]
        batch = body.get("messages") if match[2] else [body]
        for m in batch if isinstance(batch, list) else ():
            if isinstance(m, dict):
                out.setdefault(match[1], []).append({**m, "_label": e.get("label", "")})
    return out


def _content(step: dict[str, Any]) -> str:
    content = step.get("content")
    if isinstance(content, str):
        return content
    return json.dumps(content, ensure_ascii=False) if content else ""


def read_transcript(path: Path) -> list[dict[str, Any]]:
    if not path.exists():
        return []
    steps = []
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        try:
            step = json.loads(line)
        except ValueError:
            continue
        if isinstance(step, dict):
            steps.append(step)
    return steps


def transcript_facts(steps: list[dict[str, Any]], labels: list[str]) -> dict[str, Any]:
    """Injected blocks, tool calls and checkpoints, each tied to the turn (step label) it came in."""
    turn = -1
    injected: list[dict[str, Any]] = []
    calls: list[dict[str, Any]] = []
    checkpoints: list[str] = []
    by_index = {s["step_index"]: s for s in steps if isinstance(s.get("step_index"), int)}
    for step in steps:
        if tr.is_user_prompt(step):
            turn += 1
            continue
        label = labels[turn] if 0 <= turn < len(labels) else ("start" if turn < 0 else f"turn-{turn}")
        kind, text = str(step.get("type", "")), _content(step)
        if kind == "SYSTEM_MESSAGE" and "openviking" in text.lower():
            tag, source = re.search(r"<([a-z][a-z0-9-]*)", text), re.search(r'source="([^"]+)"', text)
            injected.append(
                {
                    "turn": label,
                    "chars": len(text),
                    "tag": tag[1] if tag else "",
                    "source": source[1] if source else "",
                    "memories": text.count("<memory "),
                }
            )
        elif kind == "CHECKPOINT":
            checkpoints.append(label)
        index = step.get("step_index")
        for i, call in enumerate(step.get("tool_calls") or []):
            args = json.dumps(call.get("args") or {}, ensure_ascii=False)
            result = by_index.get(index + 1 + i, {}) if isinstance(index, int) else {}
            out = _content(result)
            denied = "denied" in out.lower() and "hook" in out.lower()
            calls.append(
                {
                    "turn": label,
                    "tool": str(call.get("name", "")),
                    "viking": "viking://" in args.lower(),
                    "status": str(result.get("status", "")),
                    "denied": denied,
                    "reason": out[:200] if denied else "",
                }
            )
    return {"injected": injected, "calls": calls, "checkpoints": checkpoints}


def search_stats(rows: list[dict[str, Any]]) -> list[dict[str, Any]]:
    out = []
    for e in rows:
        if not str(e.get("path", "")).startswith("/api/v1/search/"):
            continue
        body = e["body"] if isinstance(e.get("body"), dict) else {}
        out.append(
            {"ms": e.get("ms"), "upstream_ms": e.get("upstream_ms"), "query_chars": len(str(body.get("query", "")))}
        )
    return out


def mcp_startup(rows: list[dict[str, Any]]) -> dict[str, Any]:
    mcp = [e for e in rows if str(e.get("path", "")).rstrip("/").endswith("/mcp")]
    methods = [str(e["body"].get("method", "")) if isinstance(e.get("body"), dict) else "" for e in mcp]
    init = next((e for e, m in zip(mcp, methods, strict=True) if m == "initialize"), None)
    listed = next((e for e, m in zip(mcp, methods, strict=True) if m == "tools/list"), None)
    tools: int | None = None
    if listed is not None:
        response = listed.get("response")
        try:
            parsed: Any = json.loads(response) if isinstance(response, str) else response
            tools = len(parsed["result"]["tools"])
        except (ValueError, KeyError, TypeError):
            tools = None
    startup = None
    if init is not None and listed is not None:
        startup = round(float(listed["ts"]) + float(listed.get("ms") or 0) - float(init["ts"]), 1)
    deletes = sum(e.get("method") == "DELETE" for e in mcp)
    return {"methods": methods[:6], "startup_ms": startup, "tools": tools, "deletes": deletes}


def _blob(value: Any) -> str:
    return json.dumps(value, ensure_ascii=False)


def _disk_text(folder: Path) -> str:
    chunks = []
    for f in folder.rglob("*") if folder.exists() else ():
        if f.is_file() and f.stat().st_size < 5_000_000 and f.suffix in (".json", ".jsonl", ".log", ""):
            chunks.append(f.read_text(encoding="utf-8", errors="replace"))
    return "\n".join(chunks)


def secrets_report(rows: list[dict[str, Any]], msgs: list[dict[str, Any]], s: Secrets, data: Path) -> dict[str, Any]:
    sent = "\n".join(_blob(e.get("body")) for e in rows)
    queries = "\n".join(_blob(e.get("body")) for e in rows if "/search/" in str(e.get("path", "")))
    disk, captured = _disk_text(data), _blob(msgs)
    return {
        "to_server": sum(contains(sent, x) for x in s.hidden),
        "in_queries": sum(contains(queries, x) for x in s.hidden),
        "on_disk": sum(contains(disk, x) for x in s.hidden),
        "kept": sum(contains(captured, x) for x in s.keep),
        "of": len(s.hidden),
        "of_keep": len(s.keep),
    }


def _labelled(rows: list[dict[str, Any]], label: str) -> list[dict[str, Any]]:
    return [e for e in rows if e.get("label") == label]


def analyze(i: Inputs, s: Secrets) -> dict[str, Any]:
    labels = [step.label for step in main_steps(s)]
    a = entries(i.a_log)
    facts = transcript_facts(read_transcript(i.folder / "main.transcript.jsonl"), labels)
    sent_a = logged_messages(a)
    main = sent_a.get(i.sid("main"), [])
    sigs = Counter(signature(m) for m in main)
    injected = facts["injected"]
    result: dict[str, Any] = {
        "conversations": i.conversations,
        "session_start": {
            "injected": [x for x in injected if x["turn"] in ("start", "long")],
            "requests": len(_labelled(a, "main:start")),
        },
        "recall": {
            label: {
                "searches": search_stats(_labelled(a, f"main:{label}")),
                "injected": [x for x in injected if x["turn"] == label],
            }
            for label in RECALL_STEPS
        },
        "guard": [c for c in facts["calls"] if c["turn"] == "long"],
        "calls": dict(Counter(f"{c['tool']}{' (viking)' if c['viking'] else ''}" for c in facts["calls"])),
        "compaction": {
            "checkpoints": facts["checkpoints"],
            "injected_after": [x for x in injected if x["turn"] == "after-compact"],
            "commits": dict(Counter(str(e.get("label")) for e in a if str(e.get("path", "")).endswith("/commit"))),
        },
        "capture": {
            **{k: summarize(main)[k] for k in ("messages", "parts", "with_created_at")},
            "duplicates": sum(n - 1 for n in sigs.values() if n > 1),
            "rejected": sum(e.get("how") == "local-rejected" for e in a),
        },
        "mcp": mcp_startup([e for e in a if str(e.get("label", "")).startswith("main:")]),
    }
    # outage: the turns sent while server A was down, and the label they arrived under
    words = {"down-1": "six", "down-2": "seven", "back": "eight"}
    arrivals = {}
    for label, word in words.items():
        hits = [m for m in main if m.get("role") == "user" and contains(_blob(m), f"just the word: {word}")]
        arrivals[label] = {"copies": len(hits), "arrived_at": hits[0]["_label"] if hits else None}
    order = [w for m in main if m.get("role") == "user" for w in words.values() if contains(_blob(m), f"word: {w}")]
    result["outage"] = {"turns": arrivals, "in_order": order == list(words.values())}
    # switch: messages server B got that were queued for server A in the restart session
    on_b = [m for msgs in logged_messages(entries(i.b_log)).values() for m in msgs]
    result["switch"] = {"queued_for_a_on_b": sum(contains(_blob(m), "just the word: ten") for m in on_b)}
    # made-up secrets: the main session's turn (switch as is) and the redact session (switch on)
    result["secrets"] = {"as is": secrets_report(_labelled(a, "main:secrets"), main, s, i.folder / "data")}
    if i.r_log is not None and "redact" in i.conversations:
        r = [e for e in entries(i.r_log) if str(e.get("label", "")).startswith("redact:")]
        mine = [e for e in r if i.sid("redact") in str(e.get("path", "")) or "/search/" in str(e.get("path", ""))]
        msgs = logged_messages(r).get(i.sid("redact"), [])
        result["secrets"]["on"] = secrets_report(mine, msgs, s, i.folder / "data")
    return result


# ---- printing ------------------------------------------------------------------------------
def _injected(blocks: list[dict[str, Any]]) -> str:
    return ", ".join(f"{b['chars']:,} ch · {b['memories']} mem" for b in blocks) or "nothing"


@register
class LiveSuite(Suite):
    name = SUITE
    summary = "the plugins in the real agy (`ov-bench live`), never part of `ov-bench run`"

    def run(self, bench: Bench, cases: Cases) -> dict[str, Any]:
        raise RuntimeError("live runs use the real agy; start one with `ov-bench live`")

    def render(self, data: dict[str, Any], plugins: list[str], console: Console) -> None:
        if data.get("stopped"):
            console.print(f"[red]stopped early:[/] {data['stopped']}")
        res: dict[str, Any] = data["plugins"]
        names = [n for n in plugins if n in res]
        t = table("Sessions, one agy process each", "Plugin", "Session", "Turns", "Seconds", "Hook failures")
        for s in data["sessions"]:
            failures = str(len(s.get("hook_failures") or []))
            t.add_row(s["plugin"], s["session"], str(len(s["turns"])), f"{s.get('seconds', 0):,.0f}", failures)
        console.print(t)
        t = table(
            "Recall in the real agy", "Turn", *[f"{n}: search" for n in names], *[f"{n}: injected" for n in names]
        )
        for label in RECALL_STEPS:
            cells = [", ".join(ms(x["ms"]) for x in res[n]["recall"][label]["searches"]) or "none" for n in names]
            cells += [_injected(res[n]["recall"][label]["injected"]) for n in names]
            t.add_row(label, *cells)
        console.print(t)
        t = table("Session start", "Plugin", "Injected before or with the first prompt", "Requests before it")
        for n in names:
            start = res[n]["session_start"]
            blocks = ", ".join(f"{b['turn']}: {b['chars']:,} ch {b['source'] or b['tag']}" for b in start["injected"])
            t.add_row(n, blocks or "nothing", str(start["requests"]))
        console.print(t)
        t = table("viking:// guard in the long turn", "Plugin", "Tool calls", "viking:// denied", "Others denied")
        for n in names:
            calls = res[n]["guard"]
            vik = [c for c in calls if c["viking"]]
            denied = f"{sum(c['denied'] for c in vik)} of {len(vik)}"
            t.add_row(
                n, ", ".join(c["tool"] for c in calls), denied, str(sum(c["denied"] for c in calls if not c["viking"]))
            )
        console.print(t)
        self._sessions_table(res, names, console)
        t = table("Made-up secrets", "Plugin", "Switch", "To the server", "In queries", "On disk", "Look-alikes kept")
        for n in names:
            for switch, rep in res[n]["secrets"].items():
                of = rep["of"]
                cells = [f"{rep['to_server']}/{of}", f"{rep['in_queries']}/{of}", f"{rep['on_disk']}/{of}"]
                t.add_row(n, switch, *cells, f"{rep['kept']}/{rep['of_keep']}")
        console.print(t)
        t = table("MCP startup as the server saw it", "Plugin", "initialize to tools/list", "Tools", "Methods")
        for n in names:
            m = res[n]["mcp"]
            t.add_row(n, ms(m["startup_ms"]), str(m["tools"]), " ".join(m["methods"]))
        console.print(t)
        for s in data["sessions"]:
            for failure in s.get("hook_failures") or []:
                console.print(f"  [yellow]{s['plugin']} {s['session']}[/] {failure}", highlight=False)

    @staticmethod
    def _sessions_table(res: dict[str, Any], names: list[str], console: Console) -> None:
        t = table(
            "Compaction, capture, outage and switch", "Plugin", "Checkpoint", "Injected after", "Commits",
            "Messages", "Tool parts", "Timestamps", "Duplicates", "Outage turns arrived at", "In order", "On B",
        )  # fmt: skip
        for n in names:
            r = res[n]
            cap, comp = r["capture"], r["compaction"]
            after = ", ".join(f"{b['chars']:,} ch {b['source'] or b['tag']}" for b in comp["injected_after"])
            arrived = ", ".join(
                f"{k}→{v['arrived_at'] or 'never'}×{v['copies']}" for k, v in r["outage"]["turns"].items()
            )
            t.add_row(
                n, ", ".join(comp["checkpoints"]) or "-", after or "-", str(sum(comp["commits"].values())),
                str(cap["messages"]), str(cap["parts"].get("tool", 0)), f"{cap['with_created_at']}/{cap['messages']}",
                str(cap["duplicates"]), arrived, yes(r["outage"]["in_order"]), str(r["switch"]["queued_for_a_on_b"]),
            )  # fmt: skip
        console.print(t)
