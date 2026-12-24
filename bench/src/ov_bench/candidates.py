"""Candidate questions for `ov-bench quality`, from the agy conversations on this machine.

A message qualifies when the model itself opened memories to answer it, with OpenViking's MCP
`read` tool: those are the memories recall should have injected. It is a guess for a person to
check, not a verdict. Only the model's own choices count, and it does not open everything it needs.

Messages the user kept out of OpenViking stay out here too: private ones, those of conversations
whose capture is off, such as forgotten ones, and conversations on the exclude list.
"""

from __future__ import annotations

import json
import re
import sqlite3
from collections import Counter
from collections.abc import Iterator, Sequence
from contextlib import closing
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any
from urllib.parse import unquote, urlsplit

from ov_bench import agy
from ov_bench import transcripts as tr
from ov_bench.models import Question
from ov_bench.suites.quality import canonical

PRIVATE_MARKER = "#nomem"  # ov-agy's default
MOST_OPENED = 10  # past that the model was going through its memories, not answering a question
MEMORY = re.compile(r"viking://\S+?/memories/.+\.md")


@dataclass
class Turn:
    conversation: str
    number: int  # of the user's message in its conversation, from 1
    text: str
    at: str
    opened: list[str] = field(default_factory=list)
    injected: set[str] = field(default_factory=set)

    def question(self, folder: Path) -> Question:
        seen = sum(uri in self.injected for uri in self.opened)
        note = f"{self.at[:10]}; the model opened {len(self.opened)}, recall had injected {seen or 'none'} of them"
        return Question(
            id=f"{self.conversation[:8]}-{self.number}",
            question=self.text,
            expect=self.opened,
            cwd=str(folder),
            note=note,
        )


@dataclass
class Found:
    questions: list[Question]
    left_out: Counter[str] = field(default_factory=Counter)


def _strings(value: Any) -> Iterator[str]:
    if isinstance(value, str):
        yield value
    elif isinstance(value, dict):
        for item in value.values():
            yield from _strings(item)
    elif isinstance(value, list):
        for item in value:
            yield from _strings(item)


def _opened(step: dict[str, Any]) -> list[str]:
    """The memories a model step opens. agy records an MCP call as a `call_mcp_tool` call."""
    found: list[str] = []
    for call in step.get("tool_calls") or []:
        args = call.get("args") or {}
        if (
            call.get("name") == "call_mcp_tool"
            and args.get("ToolName") == "read"
            and "openviking" in str(args.get("ServerName"))
        ):
            found += [canonical(s) for s in _strings(args.get("Arguments")) if MEMORY.fullmatch(s.strip())]
    return found


def turns(log: Path, conversation: str) -> Iterator[Turn]:
    """The conversation's turns in which the model opened memories."""
    turn: Turn | None = None
    number = 0
    with log.open("rb") as fh:
        for line in fh:
            # Most lines are neither, and transcripts are large.
            if b'"USER_INPUT"' not in line and b"viking://" not in line:
                continue
            try:
                step = json.loads(line)
            except ValueError:
                continue
            if tr.is_user_prompt(step):
                if turn is not None and turn.opened:
                    yield turn
                number += 1
                text = tr.user_request_text(step.get("content"))
                turn = Turn(conversation, number, text, str(step.get("created_at") or ""))
            elif turn is not None and step.get("source") == "MODEL":
                turn.opened += [uri for uri in dict.fromkeys(_opened(step)) if uri not in turn.opened]
            elif turn is not None:
                turn.injected |= {canonical(uri) for uri in agy.memory_list(str(step.get("content") or ""))}
    if turn is not None and turn.opened:
        yield turn


def _index(product: Path) -> dict[str, tuple[Path | None, bool]]:
    """From agy's own index: each conversation's folder, and whether it is a subagent's."""
    path = product / "conversation_summaries.db"
    if not path.is_file():
        return {}
    query = "select conversation_id, workspace_uris, parent_conversation_id from conversation_summaries"
    # `immutable`: agy may have the file open, and nothing is written next to it.
    try:
        with closing(sqlite3.connect(f"{path.resolve().as_uri()}?mode=ro&immutable=1", uri=True)) as db:
            rows = db.execute(query).fetchall()
    except sqlite3.Error:
        return {}
    out: dict[str, tuple[Path | None, bool]] = {}
    for conversation, uris, parent in rows:
        try:
            first = next(_strings(json.loads(uris or "[]")), "")
        except ValueError:
            first = ""
        url = urlsplit(first)
        out[conversation] = (Path(unquote(url.path)) if url.scheme == "file" else None, bool(parent))
    return out


def _capture_off(product: Path, conversation: str) -> bool:
    for path in product.glob(f"plugin_data/*/state/{conversation}.json"):
        try:
            if json.loads(path.read_text(encoding="utf-8")).get("capture_off"):
                return True
        except (OSError, ValueError, AttributeError):
            return True  # better one question too few
    return False


def collect(brain: Path, exclude: Sequence[str] = (), marker: str = PRIVATE_MARKER, limit: int | None = None) -> Found:
    """Questions from the conversations in `brain`, the newest first, and how many turns are left out and why."""

    def folded(text: str) -> str:
        return text.lower().replace("＃", "#")

    index = _index(brain.parent)
    left_out: Counter[str] = Counter()
    kept: list[tuple[Turn, Path]] = []
    for log in brain.glob("*/.system_generated/logs/transcript_full.jsonl"):
        conversation = log.parents[2].name
        if any(x and conversation.startswith(x) for x in exclude):
            continue
        folder, subagent = index.get(conversation, (None, False))
        for turn in turns(log, conversation):
            if marker and folded(marker) in folded(turn.text):
                left_out["private"] += 1
            elif _capture_off(brain.parent, conversation):
                left_out["not captured"] += 1
            elif subagent:
                left_out["in a subagent"] += 1
            elif folder is None or not folder.is_dir():
                left_out["without their folder"] += 1
            elif len(turn.opened) > MOST_OPENED:
                left_out[f"that opened more than {MOST_OPENED} memories"] += 1
            elif turn.text:
                kept.append((turn, folder))
    kept.sort(key=lambda item: item[0].at, reverse=True)
    newest: dict[tuple[str, Path], Question] = {}
    for turn, folder in kept:
        if (turn.text, folder) in newest:
            left_out["asked again later"] += 1
        else:
            newest[turn.text, folder] = turn.question(folder)
    questions = list(newest.values())
    if limit is not None and len(questions) > limit:
        left_out["older"] += len(questions) - limit
        questions = questions[:limit]
    return Found(questions, left_out)
