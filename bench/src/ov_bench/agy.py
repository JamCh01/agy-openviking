"""Hook payloads in the shape agy sends them (CLI 1.5.30)."""

from __future__ import annotations

import html
import re
from pathlib import Path
from typing import Any

SYSTEM_PREFIX = (
    "The following is a <SYSTEM_MESSAGE> not actually sent by the user. It is provided by the system "
    "as important information to pay attention to.\n\n<SYSTEM_MESSAGE>\nThe following system message "
    "was injected by a hook:\n"
)


def payload(cid: str, logs: Path, cwd: str, event: str, **fields: Any) -> dict[str, Any]:
    brain = str(logs).rsplit("/.system_generated/", 1)[0]
    base: dict[str, Any] = {
        "conversationId": cid,
        "rootConversationId": cid,
        "workspacePaths": [cwd],
        "transcriptPath": str(logs / "transcript.jsonl"),
        "artifactDirectoryPath": brain,
        "modelName": "auto",
        "hookEventName": event,
        "cwd": cwd,
    }
    base.update(fields)
    return base


def session_start(cid: str, logs: Path, cwd: str, prompt: str) -> dict[str, Any]:
    return payload(cid, logs, cwd, "SessionStart", lastUserInput=prompt)


def pre_invocation(cid: str, logs: Path, cwd: str, prompt: str, invocation: int, initial_steps: int) -> dict[str, Any]:
    return payload(
        cid, logs, cwd, "PreInvocation", lastUserInput=prompt, invocationNum=invocation, initialNumSteps=initial_steps
    )


def post_invocation(cid: str, logs: Path, cwd: str, prompt: str, invocation: int, initial_steps: int) -> dict[str, Any]:
    return payload(
        cid, logs, cwd, "PostInvocation", lastUserInput=prompt, invocationNum=invocation, initialNumSteps=initial_steps
    )


def stop(cid: str, logs: Path, cwd: str, reason: str = "NO_TOOL_CALL") -> dict[str, Any]:
    return payload(
        cid,
        logs,
        cwd,
        "Stop",
        executionNum=1,
        terminationReason=reason,
        error="",
        fullyIdle=True,
        continuationActive=False,
    )


def pre_tool(name: str, args: dict[str, Any], cwd: str, conversation: str = "bench") -> dict[str, Any]:
    return {
        "toolCall": {"id": "toolu_01", "name": name, "args": args},
        "stepIdx": 7,
        "conversationId": conversation,
        "cwd": cwd,
        "hookEventName": "PreToolUse",
    }


def system_step(index: int, text: str, created_at: str = "2026-01-05T09:00:01Z") -> dict[str, Any]:
    """The step agy writes for text a hook injected."""
    return {
        "step_index": index,
        "source": "SYSTEM_SDK",
        "type": "SYSTEM_MESSAGE",
        "status": "DONE",
        "created_at": created_at,
        "content": f"{SYSTEM_PREFIX}{text}\n</SYSTEM_MESSAGE>",
    }


def user_step(index: int, text: str, created_at: str = "2026-01-05T09:00:00Z") -> dict[str, Any]:
    return {
        "step_index": index,
        "source": "USER_EXPLICIT",
        "type": "USER_INPUT",
        "status": "DONE",
        "created_at": created_at,
        "content": f"<USER_REQUEST>\n{text}\n</USER_REQUEST>",
    }


def blocks(text: str) -> list[tuple[str, str]]:
    """The OpenViking blocks in injected text, as (tag, source attribute)."""
    return re.findall(r'<(openviking-[a-z-]+)(?: source="([a-z-]+)")?', text)


MEMORY_URI = re.compile(r'<memory uri="([^"]+)"')
# Memory files can have spaces in their names.
LISTED_URI = re.compile(r"^- \[[a-z]+\] (viking://[^:\n]+?\.md|viking://\S+?):?(?:\s|$)", re.M)


def memory_list(text: str) -> list[str]:
    """Memory URIs in injected recall text (either plugin's layout), in the order the model reads them."""
    found = [html.unescape(uri) for uri in MEMORY_URI.findall(text or "")] or LISTED_URI.findall(text or "")
    return list(dict.fromkeys(found))


def memories(text: str) -> set[str]:
    return set(memory_list(text))
