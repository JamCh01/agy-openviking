"""`ov-bench questions`: candidate questions from local conversations, with nothing private among them."""

import json
import sqlite3
from contextlib import closing
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import pytest
from rich.console import Console
from typer.testing import CliRunner

from ov_bench import agy, candidates, cli
from ov_bench.models import QuestionFile

HOSTS = "viking://user/u/memories/entities/hosts.md"
PLAN = "viking://user/u/peers/app/memories/preferences/plan before coding.md"
STYLE = "viking://~/memories/preferences/style.md"


def user(index: int, text: str, day: int = 5) -> dict[str, Any]:
    return agy.user_step(index, text, created_at=f"2026-01-{day:02d}T09:00:00Z")


def call(index: int, arguments: dict[str, Any], tool: str = "read", server: str = "openviking_openviking") -> Any:
    args = {"ServerName": server, "ToolName": tool, "Arguments": arguments}
    return {
        "step_index": index,
        "source": "MODEL",
        "type": "PLANNER_RESPONSE",
        "status": "DONE",
        "content": "Let me look.",
        "tool_calls": [{"name": "call_mcp_tool", "args": args}],
    }


@dataclass
class Host:
    """The folders of one agy product."""

    root: Path

    @property
    def brain(self) -> Path:
        return self.root / "brain"

    @property
    def project(self) -> Path:
        return self.root / "project"

    def add(self, cid: str, *steps: dict[str, Any], folder: Path | None = None, parent: str = "") -> None:
        logs = self.brain / cid / ".system_generated" / "logs"
        logs.mkdir(parents=True)
        text = "".join(json.dumps(s, ensure_ascii=False) + "\n" for s in steps)
        (logs / "transcript_full.jsonl").write_text(text, encoding="utf-8")
        where = (folder or self.project).as_uri()
        with closing(sqlite3.connect(self.root / "conversation_summaries.db")) as db, db:
            db.execute("insert into conversation_summaries values (?, ?, ?)", (cid, json.dumps([where]), parent))

    def state(self, cid: str, state: dict[str, Any]) -> None:
        folder = self.root / "plugin_data" / "openviking" / "state"
        folder.mkdir(parents=True, exist_ok=True)
        (folder / f"{cid}.json").write_text(json.dumps(state), encoding="utf-8")


@pytest.fixture
def host(tmp_path: Path) -> Host:
    h = Host(tmp_path / "antigravity-cli")
    h.brain.mkdir(parents=True)
    h.project.mkdir()
    with closing(sqlite3.connect(h.root / "conversation_summaries.db")) as db, db:
        columns = "conversation_id text, workspace_uris text, parent_conversation_id text"
        db.execute(f"create table conversation_summaries ({columns})")
    return h


def test_a_turn_counts_when_the_model_opened_memories(host: Host) -> None:
    recalled = f'<memory uri="{HOSTS}" type="entities">\nx\n</memory>'
    host.add(
        "aaaa1111-0000",
        user(0, "hello"),
        call(1, {"query": "x"}, tool="search"),
        user(2, "where does it run?"),
        agy.system_step(3, recalled),
        call(4, {"uris": [HOSTS, PLAN, "viking://resources/docs/a.md", "viking://user/u/skills/x/SKILL.md"]}),
        call(5, {"uri": HOSTS, "offset": 0, "limit": 20}),
        user(6, "and now?"),
        call(7, {"uri": STYLE}, tool="grep"),
        call(8, {"uri": STYLE}, server="other_server"),
    )
    found = candidates.collect(host.brain)
    assert [q.model_dump() for q in found.questions] == [
        {
            "id": "aaaa1111-2",
            "question": "where does it run?",
            "expect": [
                "viking://~/memories/entities/hosts.md",
                "viking://~/peers/app/memories/preferences/plan before coding.md",
            ],
            "cwd": str(host.project),
            "note": "2026-01-05; the model opened 2, recall had injected 1 of them",
        }
    ]
    assert not found.left_out


def test_newest_first_up_to_the_limit(host: Host) -> None:
    host.add("aaaa1111-0000", user(0, "one", 3), call(1, {"uri": HOSTS}), user(2, "two", 9), call(3, {"uri": HOSTS}))
    host.add("bbbb2222-0000", user(0, "three", 6), call(1, {"uri": HOSTS}))
    assert [q.question for q in candidates.collect(host.brain).questions] == ["two", "three", "one"]
    limited = candidates.collect(host.brain, limit=2)
    assert [q.id for q in limited.questions] == ["aaaa1111-2", "bbbb2222-1"]
    assert limited.left_out == {"older": 1}


def test_what_the_user_kept_out_of_openviking_stays_out(host: Host) -> None:
    read = call(1, {"uri": HOSTS})
    host.add("aaaa1111-0000", user(0, "secret plans #nomem"), read)
    host.add("bbbb2222-0000", user(0, "帮我看看＃NoMem"), read)
    host.add("cccc3333-0000", user(0, "forgotten"), read)
    host.state("cccc3333-0000", {"capture_off": "forgotten"})
    host.add("dddd4444-0000", user(0, "captured"), read)
    host.state("dddd4444-0000", {"capture_off": None})
    host.add("eeee5555-0000", user(0, "has a password"), read)
    host.add("ffff6666-0000", user(0, "my own marker (offrecord)"), read)
    found = candidates.collect(host.brain, exclude=["eeee5555"], marker="(offrecord)")
    assert sorted(q.question for q in found.questions) == ["captured", "secret plans #nomem", "帮我看看＃NoMem"]
    found = candidates.collect(host.brain, exclude=["eeee5555"])
    assert sorted(q.question for q in found.questions) == ["captured", "my own marker (offrecord)"]
    assert found.left_out == {"private": 2, "not captured": 1}


def test_turns_that_cannot_be_asked_again_are_counted(host: Host) -> None:
    read = call(1, {"uri": HOSTS})
    host.add("aaaa1111-0000", user(0, "folder is gone"), read, folder=host.root / "gone")
    host.add("bbbb2222-0000", user(0, "a task"), read, parent="aaaa1111-0000")
    host.add("cccc3333-0000", user(0, "same", 7), read)
    host.add("dddd4444-0000", user(0, "same", 8), call(1, {"uri": STYLE}))
    found = candidates.collect(host.brain)
    assert [q.id for q in found.questions] == ["dddd4444-1"]
    assert found.left_out == {"without their folder": 1, "in a subagent": 1, "asked again later": 1}


def test_a_sweep_through_the_memories_is_no_question(host: Host) -> None:
    many = [f"viking://~/memories/entities/{i}.md" for i in range(candidates.MOST_OPENED + 1)]
    host.add("aaaa1111-0000", user(0, "tidy up"), call(1, {"uris": many[:6]}), call(2, {"uris": many[6:]}))
    host.add("bbbb2222-0000", user(0, "a lot"), call(1, {"uris": many[:-1]}))
    found = candidates.collect(host.brain)
    assert [q.question for q in found.questions] == ["a lot"]
    assert found.left_out == {"that opened more than 10 memories": 1}


def test_without_agys_index_no_folder_is_known(host: Host) -> None:
    host.add("aaaa1111-0000", user(0, "hello"), call(1, {"uri": HOSTS}))
    (host.root / "conversation_summaries.db").unlink()
    found = candidates.collect(host.brain)
    assert found.questions == []
    assert found.left_out == {"without their folder": 1}


def test_broken_lines_are_skipped(host: Host) -> None:
    host.add("aaaa1111-0000", user(0, "hello"), call(1, {"uri": HOSTS}))
    log = host.brain / "aaaa1111-0000" / ".system_generated" / "logs" / "transcript_full.jsonl"
    log.write_bytes(b'{"type": "USER_INPUT", \xff\n' + log.read_bytes() + b'{"tool_calls": [{"name": "call_mcp_tool"')
    assert [q.question for q in candidates.collect(host.brain).questions] == ["hello"]


# ---- the command -----------------------------------------------------------------------------
def invoke(monkeypatch: pytest.MonkeyPatch, *args: str) -> tuple[int, str]:
    monkeypatch.setattr(cli, "out", Console(width=200, color_system=None))
    monkeypatch.setattr(cli, "err", Console(width=200, color_system=None, stderr=True))
    result = CliRunner().invoke(cli.app, ["questions", *args])
    return result.exit_code, result.output


def test_the_command_writes_a_private_file(host: Host, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    host.add("aaaa1111-0000", user(0, "where does it run? 主机"), call(1, {"uri": HOSTS}))
    host.add("bbbb2222-0000", user(0, "gone"), call(1, {"uri": HOSTS}), folder=tmp_path / "gone")
    host.add("cccc3333-0000", user(0, "a secret"), call(1, {"uri": HOSTS}))
    cases = tmp_path / "cases.json"
    cases.write_text(json.dumps({"exclude": ["cccc3333"]}), encoding="utf-8")
    target = tmp_path / "private" / "questions.json"
    code, text = invoke(monkeypatch, str(target), "--brain", str(host.brain), "--cases", str(cases))
    assert code == 0, text
    assert "1 question from 1 conversation" in text
    assert "1 without their folder" in text
    assert "where does it run" not in text
    assert target.stat().st_mode & 0o777 == 0o600
    written = target.read_text(encoding="utf-8")
    assert "主机" in written
    assert QuestionFile.model_validate_json(written).questions[0].id == "aaaa1111-1"
    before = target.read_bytes()
    code, text = invoke(monkeypatch, str(target), "--brain", str(host.brain))
    assert code == 2
    assert "exists" in text
    assert target.read_bytes() == before


def test_the_command_refuses(host: Host, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    code, text = invoke(monkeypatch, str(tmp_path / "q.json"), "--brain", str(host.brain))
    assert code == 1
    assert "no turn" in text
    code, text = invoke(monkeypatch, str(tmp_path / "q.json"), "--brain", str(tmp_path / "nowhere"))
    assert code == 2
    assert "no agy conversations" in text
    host.add("aaaa1111-0000", user(0, "hello"), call(1, {"uri": HOSTS}))
    checkout = tmp_path / "checkout"
    (checkout / "bench").mkdir(parents=True)
    (checkout / "Cargo.toml").write_text('[package]\nname = "ov-agy"\n', encoding="utf-8")
    code, text = invoke(monkeypatch, str(checkout / "bench" / "q.json"), "--brain", str(host.brain))
    assert code == 2
    assert "outside the repository" in text
    assert not list(tmp_path.rglob("q.json"))
