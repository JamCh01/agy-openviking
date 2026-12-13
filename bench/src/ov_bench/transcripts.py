"""agy transcripts: synthetic sessions, real ones read from agy's brain folder, and replay helpers.

agy writes each conversation as JSON lines under
`<brain>/<conversation>/.system_generated/logs/`: `transcript_full.jsonl` keeps every field whole,
`transcript.jsonl` cuts long fields and lists them in `truncated_fields`. A step has
`step_index`, `source`, `type`, `status`, `created_at` and `content`; a `PLANNER_RESPONSE`
carries `tool_calls` (`name`, `args`), and each call's result follows as a `GENERIC` step.
"""

from __future__ import annotations

import base64
import json
import random
import re
from collections.abc import Iterable
from dataclasses import dataclass, field
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any

SHORT_FIELD_LIMIT = 4000
USER_REQUEST = re.compile(r"^<USER_REQUEST>\s*([\s\S]*?)\s*</USER_REQUEST>")


@dataclass
class Transcript:
    """One conversation as agy writes it: whole lines and their shortened twins."""

    name: str
    full: list[str]
    short: list[str]
    cwd: str = ""
    # Values the redaction check expects gone, and text it expects kept (synthetic sessions only).
    secrets: list[str] = field(default_factory=list)
    keep: list[str] = field(default_factory=list)

    def steps(self) -> list[dict[str, Any]]:
        return [json.loads(line) for line in self.full]


def user_request_text(content: Any) -> str:
    text = str(content or "")
    m = USER_REQUEST.match(text)
    return (m.group(1) if m else text).strip()


def is_user_prompt(step: dict[str, Any]) -> bool:
    return step.get("type") == "USER_INPUT" and step.get("source") == "USER_EXPLICIT"


def nth_user_step(lines: Iterable[str], nth: int) -> dict[str, Any]:
    seen = 0
    for line in lines:
        step: dict[str, Any] = json.loads(line)
        if is_user_prompt(step):
            seen += 1
            if seen == nth:
                return step
    raise KeyError(f"no user prompt number {nth}")


def cut_points(lines: list[str]) -> list[int]:
    """Line counts at which a Stop fires: before each later user prompt, and at the end."""
    cuts = [i for i, line in enumerate(lines) if i > 0 and is_user_prompt(json.loads(line))]
    cuts.append(len(lines))
    return cuts


def checkpoint_index(lines: list[str]) -> int | None:
    for i, line in enumerate(lines):
        if json.loads(line).get("type") == "CHECKPOINT":
            return i
    return None


def subset(short: list[str], full_prefix: list[str]) -> list[str]:
    """The lines of `short` whose steps are in `full_prefix`."""
    keep = {json.loads(line).get("step_index") for line in full_prefix}
    return [line for line in short if json.loads(line).get("step_index") in keep]


def write(logs: Path, full: list[str], short: list[str], partial_tail: str = "") -> None:
    """Write both transcript files; `partial_tail` is a line agy is still writing."""
    logs.mkdir(parents=True, exist_ok=True)
    (logs / "transcript_full.jsonl").write_text("".join(full) + partial_tail, encoding="utf-8")
    (logs / "transcript.jsonl").write_text("".join(short), encoding="utf-8")


def append(logs: Path, steps: list[dict[str, Any]]) -> None:
    for name in ("transcript_full.jsonl", "transcript.jsonl"):
        with (logs / name).open("a", encoding="utf-8") as fh:
            for step in steps:
                fh.write(json.dumps(step, ensure_ascii=False) + "\n")


def as_lines(steps: list[dict[str, Any]]) -> tuple[list[str], list[str]]:
    full = [json.dumps(s, ensure_ascii=False) + "\n" for s in steps]
    short = []
    for s in steps:
        cut = dict(s)
        if s.get("type") != "USER_INPUT":
            cut["truncated_fields"] = []
            for key in ("content", "thinking"):
                if isinstance(cut.get(key), str) and len(cut[key]) > SHORT_FIELD_LIMIT:
                    cut[key] = cut[key][:SHORT_FIELD_LIMIT]
                    cut["truncated_fields"].append(key)
        short.append(json.dumps(cut, ensure_ascii=False) + "\n")
    return full, short


# ---- real transcripts ----------------------------------------------------------------------
class ExcludedTranscript(KeyError):
    pass


def load_real(brain: Path, conversation: str, exclude: Iterable[str] = (), cwd: str = "") -> Transcript:
    """A conversation from agy's brain folder, by id or unique id prefix."""
    for item in exclude:
        if item and (conversation.startswith(item) or item.startswith(conversation)):
            raise ExcludedTranscript(f"conversation {conversation} is on the exclude list")
    matches = [p for p in brain.iterdir() if p.is_dir() and p.name.startswith(conversation)]
    if len(matches) != 1:
        raise KeyError(f"{len(matches)} conversations in {brain} start with {conversation!r}")
    logs = matches[0] / ".system_generated" / "logs"
    full = (logs / "transcript_full.jsonl").read_text(encoding="utf-8").splitlines(keepends=True)
    short_path = logs / "transcript.jsonl"
    short = short_path.read_text(encoding="utf-8").splitlines(keepends=True) if short_path.exists() else full
    full = [line if line.endswith("\n") else line + "\n" for line in full if line.strip()]
    short = [line if line.endswith("\n") else line + "\n" for line in short if line.strip()]
    return Transcript(name=matches[0].name[:8], full=full, short=short, cwd=cwd)


# ---- synthetic sessions --------------------------------------------------------------------
REQUESTS = [
    "Add retry with jitter to the upload client and cover it with a test.",
    "The nightly build fails in the linker step. Find out why and fix it.",
    "Rename the config loader's fields to match the documented names.",
    "Explain how the cache invalidation works in this module.",
    "Profile the report generator; it takes 40 s on the sample data.",
    "Move the date parsing into its own module and keep the public API.",
    "Check whether the migration handles an empty table.",
    "Write a short design note for the new export command.",
    "Update the README for the new flags and check the examples run.",
    "Review the error handling in the HTTP layer and list what is missing.",
    "Add a dry-run flag to the cleanup command.",
    "Why does the integration test flake on CI? Make it deterministic.",
]
FILES = [
    "src/client.rs",
    "src/config.rs",
    "src/report.rs",
    "src/cache.rs",
    "tests/upload.rs",
    "README.md",
    "docs/export.md",
    "src/http/errors.rs",
    "migrations/0007_items.sql",
    "build.rs",
]
COMMANDS = [
    "cargo test --locked",
    "cargo build --release",
    "git status --short",
    "cargo clippy --all-targets",
    "ls -la src",
    "rg -n 'fn parse' src",
    "python3 scripts/check_examples.py",
    "git diff --stat",
]
_WORD_POOL = (
    "the client retries a failed upload with exponential backoff and a random jitter so that many "
    "workers do not retry at the same time the config loader reads the file once and caches it "
    "the report generator spends most of its time sorting rows that are already sorted the "
    "migration copies rows in batches of five hundred and keeps the table online"
)
WORDS = _WORD_POOL.split()


def _sentence(rng: random.Random, words: int) -> str:
    start = rng.randrange(len(WORDS))
    picked = [WORDS[(start + i) % len(WORDS)] for i in range(words)]
    return " ".join(picked).capitalize() + "."


def _paragraph(rng: random.Random, sentences: int) -> str:
    return " ".join(_sentence(rng, rng.randint(8, 18)) for _ in range(sentences))


def _code(rng: random.Random, lines: int) -> str:
    out = []
    for i in range(lines):
        indent = "    " * rng.randint(0, 2)
        out.append(f"{indent}let value_{i} = compute_{rng.randint(1, 9)}(input, {rng.randint(1, 500)});")
    return "\n".join(out)


class _Clock:
    def __init__(self, rng: random.Random) -> None:
        self.rng = rng
        self.now = datetime(2026, 1, 5, 9, 0, 0, tzinfo=UTC)

    def tick(self, low: int = 2, high: int = 40) -> str:
        self.now += timedelta(seconds=self.rng.randint(low, high))
        return self.now.strftime("%Y-%m-%dT%H:%M:%SZ")


def _result_header(clock: _Clock) -> str:
    started = clock.now.strftime("%Y-%m-%dT%H:%M:%S+00:00")
    clock.tick(1, 8)
    return f"Created At: {started}\nCompleted At: {clock.now.strftime('%Y-%m-%dT%H:%M:%S+00:00')}\n"


def _tool_call(rng: random.Random, cwd: str) -> tuple[dict[str, Any], str]:
    kind = rng.choice(
        [
            "read_file",
            "read_file",
            "run_command",
            "run_command",
            "edit_file",
            "write_file",
            "grep_search",
            "call_mcp_tool",
        ]
    )
    path = f"{cwd}/{rng.choice(FILES)}"
    if kind == "read_file":
        n = rng.randint(20, 160)
        return (
            {"name": kind, "args": {"Path": path, "StartLine": 1, "EndLine": n}},
            f"Showing lines 1-{n} of {n + rng.randint(0, 300)}\n{_code(rng, min(n, 60))}",
        )
    if kind == "run_command":
        command = rng.choice(COMMANDS)
        passed = rng.randint(3, 140)
        output = (
            f"running {passed} tests\n"
            + "\n".join(f"test case_{i} ... ok" for i in range(min(passed, 25)))
            + f"\n\ntest result: ok. {passed} passed; 0 failed"
        )
        if rng.random() < 0.15:
            output += "\n" + _paragraph(rng, 40)  # a long log, cut in transcript.jsonl
        return (
            {
                "name": kind,
                "args": {"CommandLine": command, "WaitMsBeforeAsync": 2000, "toolSummary": f"Run {command.split()[0]}"},
            },
            output,
        )
    if kind == "edit_file":
        return (
            {
                "name": kind,
                "args": {
                    "Path": path,
                    "Target": "let retries = 3;",
                    "Replacement": "let retries = 5;",
                    "Edits": [{"Target": "a", "Replacement": "b"}],
                },
            },
            "The following changes were made to the file:\n@@ -10,1 +10,1 @@\n-let retries = 3;\n+let retries = 5;",
        )
    if kind == "write_file":
        return (
            {"name": kind, "args": {"Path": path, "Content": _code(rng, 12), "Overwrite": True}},
            f"Created file {path} with 12 lines.",
        )
    if kind == "grep_search":
        return (
            {"name": kind, "args": {"SearchPath": cwd, "Query": "fn parse"}},
            "\n".join(f"{cwd}/{rng.choice(FILES)}:{rng.randint(1, 400)}: fn parse_{i}(input: &str)" for i in range(6)),
        )
    return (
        {
            "name": kind,
            "args": {"ServerName": "openviking", "ToolName": "search", "Arguments": {"query": "upload retry policy"}},
        },
        "1 memory: the team prefers jittered exponential backoff for client retries.",
    )


def synthetic(
    name: str,
    seed: int,
    turns: int,
    cwd: str,
    *,
    rounds: tuple[int, int] = (2, 5),
    checkpoint_turn: int | None = None,
    running_tail: bool = True,
) -> Transcript:
    """A deterministic agy session: `turns` user prompts, each worked through with tool calls.

    `checkpoint_turn` puts a CHECKPOINT (agy's compaction summary) in the middle of that turn,
    with more tool calls after it. `running_tail` leaves a background command RUNNING in the
    last turn, as agy shows a server still started in the background.
    """
    rng = random.Random(seed)
    clock = _Clock(rng)
    steps: list[dict[str, Any]] = []

    def add(step: dict[str, Any]) -> None:
        step = {"step_index": len(steps), **step}
        step.setdefault("created_at", clock.tick())
        steps.append(step)

    def planner(content: str, calls: list[dict[str, Any]] | None = None) -> None:
        step: dict[str, Any] = {
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "content": content,
            "thinking": _sentence(rng, 12),
            "model": "bench-model",
            "input_tokens": rng.randint(2000, 90000),
            "cache_read_tokens": rng.randint(0, 80000),
            "output_tokens": rng.randint(40, 900),
        }
        if calls:
            step["tool_calls"] = calls
        add(step)

    def work(rounds_in_turn: int) -> None:
        for _ in range(rounds_in_turn):
            batch = [_tool_call(rng, cwd) for _ in range(rng.choice([1, 1, 1, 2]))]
            planner(_sentence(rng, 10) if rng.random() < 0.4 else "", [call for call, _ in batch])
            for _call, output in batch:
                status = "ERROR" if rng.random() < 0.05 else "DONE"
                body = (
                    ("Encountered error in step execution: exit status 101\n" + output[:200])
                    if status == "ERROR"
                    else output
                )
                add(
                    {
                        "source": "MODEL",
                        "type": "GENERIC",
                        "status": status,
                        "error": "",
                        "content": _result_header(clock) + body,
                    }
                )

    for turn in range(turns):
        add(
            {
                "source": "USER_EXPLICIT",
                "type": "USER_INPUT",
                "status": "DONE",
                "content": f"<USER_REQUEST>\n{REQUESTS[(seed + turn) % len(REQUESTS)]}\n</USER_REQUEST>",
            }
        )
        n = rng.randint(*rounds)
        if checkpoint_turn == turn:
            work(max(1, n // 2))
            add(
                {
                    "source": "SYSTEM",
                    "type": "CHECKPOINT",
                    "status": "DONE",
                    "input_tokens": rng.randint(150000, 190000),
                    "cache_read_tokens": 0,
                    "output_tokens": rng.randint(900, 2000),
                    "content": "# Summary of the conversation so far\n\n" + _paragraph(rng, 12),
                }
            )
            work(max(1, n - n // 2))
        else:
            work(n)
        if running_tail and turn == turns - 1:
            planner(
                "Starting the dev server in the background.",
                [
                    {
                        "name": "run_command",
                        "args": {
                            "CommandLine": "cargo run -- serve",
                            "WaitMsBeforeAsync": 500,
                            "toolSummary": "Start the server",
                        },
                    }
                ],
            )
            add(
                {
                    "source": "MODEL",
                    "type": "GENERIC",
                    "status": "RUNNING",
                    "error": "",
                    "content": f"Created At: {clock.now.strftime('%Y-%m-%dT%H:%M:%S+00:00')}\n"
                    "Task is running in the background with id t1.\nTask Description: Start the server\n"
                    "Listening on 127.0.0.1:8080",
                }
            )
        planner(_paragraph(rng, rng.randint(1, 4)))
    full, short = as_lines(steps)
    return Transcript(name=name, full=full, short=short, cwd=cwd)


def _fake_key_block(rng: random.Random) -> str:
    body = base64.b64encode(bytes(rng.randrange(256) for _ in range(180))).decode()
    lines = [body[i : i + 70] for i in range(0, len(body), 70)]
    return "-----BEGIN OPENSSH PRIVATE KEY-----\n" + "\n".join(lines) + "\n-----END OPENSSH PRIVATE KEY-----"


def with_secrets(name: str, seed: int, cwd: str) -> Transcript:
    """A short session full of made-up credentials, and look-alikes that must survive redaction."""
    rng = random.Random(seed)
    clock = _Clock(rng)
    token = "".join(rng.choice("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789") for _ in range(40))
    key_block = _fake_key_block(rng)
    secrets = [
        "Bench-Root-Pa55-41",
        "Typed-Bench-Pa55-42",
        "bench-db-secret-43",
        "bench-pg-secret-44",
        token,
        "bench-prose-secret-45",
        key_block.splitlines()[1],
    ]
    keep = [
        'password_field = form.get("password")',
        "test_password_reset ... ok",
        "PASSWORD=<your password>",
        "${DB_PASSWORD}",
        "sha256:" + "ab12" * 16,
    ]
    steps: list[dict[str, Any]] = [
        {
            "source": "USER_EXPLICIT",
            "type": "USER_INPUT",
            "status": "DONE",
            "content": "<USER_REQUEST>\nCheck uptime on the staging box; "
            f"the root password is {secrets[0]}.\n</USER_REQUEST>",
        },
        {
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "content": "",
            "tool_calls": [
                {"name": "run_command", "args": {"CommandLine": "ssh root@10.0.0.5", "WaitMsBeforeAsync": 3000}},
                {"name": "manage_task", "args": {"Action": "send_input", "TaskId": "t1", "Input": f"{secrets[1]}\n"}},
                {
                    "name": "run_command",
                    "args": {
                        "CommandLine": f"export DB_PASSWORD={secrets[2]} && "
                        f"psql postgres://app:{secrets[3]}@db/app -c 'select 1'"
                    },
                },
                {
                    "name": "run_command",
                    "args": {
                        "CommandLine": f"curl -H 'Authorization: Bearer {token}' https://api.example.test/v1/items"
                    },
                },
            ],
        },
        {"source": "MODEL", "type": "GENERIC", "status": "DONE", "content": "root@10.0.0.5's password: "},
        {"source": "MODEL", "type": "GENERIC", "status": "DONE", "content": "Welcome to Ubuntu 24.04\n up 12 days"},
        {"source": "MODEL", "type": "GENERIC", "status": "DONE", "content": f"{key_block}\n ?column? \n 1"},
        {"source": "MODEL", "type": "GENERIC", "status": "DONE", "content": '{"items": []}'},
        {
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "content": "",
            "tool_calls": [
                {"name": "read_file", "args": {"Path": f"{cwd}/src/forms.py"}},
                {"name": "run_command", "args": {"CommandLine": "pytest -q tests/test_auth.py"}},
            ],
        },
        {
            "source": "MODEL",
            "type": "GENERIC",
            "status": "DONE",
            "content": f"{keep[0]}\n# set {keep[2]} in .env, the app reads {keep[3]}\nimage digest {keep[4]}",
        },
        {"source": "MODEL", "type": "GENERIC", "status": "DONE", "content": f"{keep[1]}\n1 passed"},
        {
            "source": "MODEL",
            "type": "PLANNER_RESPONSE",
            "status": "DONE",
            "content": f"Logged in; uptime is 12 days. The staging database password is {secrets[5]}.",
        },
    ]
    for i, step in enumerate(steps):
        step["step_index"] = i
        step["created_at"] = clock.tick()
    full, short = as_lines(steps)
    return Transcript(name=name, full=full, short=short, cwd=cwd, secrets=secrets, keep=keep)


def synthetic_prompt(seed: int, chars: int, cjk: bool = False) -> str:
    """A prompt of about `chars` characters, like an orchestrator's long task brief."""
    rng = random.Random(seed)
    if cjk:
        pool = "检查这个仓库的部署脚本并确认服务器上的配置是否与文档一致然后修复发现的问题"
        return "".join(rng.choice(pool) for _ in range(chars))
    parts = ["You are a developer working on this repository. Follow the steps below and report back."]
    while sum(len(p) + 1 for p in parts) < chars:
        parts.append(f"- Step {len(parts)}: " + _paragraph(rng, 3))
    return "\n".join(parts)[:chars]
