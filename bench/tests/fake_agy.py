"""A stand-in for the agy CLI in stream-json mode, for the live-run tests. Never imports ov_bench.

It answers each NDJSON user message with a `step_update` and a `result` event and writes a
transcript where agy would. Like agy, it runs the hooks of the plugins under
`$FAKE_AGY_PLUGINS/<folder>` with `sh -c`, from that folder as the link points when the hook fires:
SessionStart before the first turn, PostInvocation after each. `FAKE_AGY` picks a failure:

    fatal-log      log a quota error at the first turn, then hang
    error-result   answer the first turn with an error result
    quota-result   answer the first turn with a quota error result
    quote          log an info line that quotes "code 429" (not an error)
"""

import json
import os
import subprocess
import sys
import time
from pathlib import Path

EVENTS = ("SessionStart", "PreInvocation", "PostInvocation", "PreToolUse", "Stop")


def commands(node: object, event: str = "") -> list[tuple[str, str]]:
    """(event, command) for every hook command in a hooks.json, whatever its layout."""
    found: list[tuple[str, str]] = []
    if isinstance(node, dict):
        if node.get("enabled") is False:
            return []
        if node.get("type") == "command" and event:
            found.append((event, str(node["command"])))
        for key, value in node.items():
            found += commands(value, key if key in EVENTS else event)
    elif isinstance(node, list):
        for value in node:
            found += commands(value, event)
    return found


def run_hooks(event: str) -> None:
    plugins = os.environ.get("FAKE_AGY_PLUGINS")
    if not plugins:
        return
    for folder in ("openviking", "openviking-memory"):
        root = Path(plugins) / folder
        if not (root / "hooks.json").is_file():
            continue
        for name, command in commands(json.loads((root / "hooks.json").read_text(encoding="utf-8"))):
            if name == event:
                subprocess.run(["sh", "-c", command], cwd=root, check=False, timeout=30)


def main() -> int:
    args = sys.argv[1:]
    log = Path(args[args.index("--log-file") + 1])
    mode = os.environ.get("FAKE_AGY", "")
    cid = f"conv-{os.getpid()}"
    transcript = Path(os.environ["FAKE_AGY_BRAIN"]) / cid / ".system_generated" / "logs" / "transcript_full.jsonl"
    transcript.parent.mkdir(parents=True, exist_ok=True)
    step = 0

    def write_step(kind: str, **fields: object) -> None:
        nonlocal step
        with transcript.open("a", encoding="utf-8") as fh:
            fh.write(json.dumps({"step_index": step, "type": kind, **fields}) + "\n")
        step += 1

    def say(event: dict[str, object]) -> None:
        sys.stdout.write(json.dumps(event) + "\n")
        sys.stdout.flush()

    with log.open("a", encoding="utf-8") as fh:
        fh.write("I1214 10:00:00.000000 1 main.go:1] started\n")
    say({"event": "init", "conversationId": cid})
    run_hooks("SessionStart")
    write_step("SYSTEM_MESSAGE", content='<openviking-context source="session-start"><memory a/></openviking-context>')
    turn = 0
    for line in sys.stdin:
        message = json.loads(line)
        text = message["message"]["content"][0]["text"]
        turn += 1
        write_step("USER_INPUT", source="USER_EXPLICIT", content=text)
        if turn == 1 and mode == "fatal-log":
            with log.open("a", encoding="utf-8") as fh:
                fh.write("E1214 10:00:01.000000 1 api.go:9] request failed: code 429 RESOURCE_EXHAUSTED\n")
            time.sleep(60)
            return 1
        if turn == 1 and mode == "error-result":
            say({"event": "result", "is_error": True, "error": "the model refused"})
            continue
        if turn == 1 and mode == "quota-result":
            say({"event": "result", "is_error": True, "error": "429 RESOURCE_EXHAUSTED: quota"})
            continue
        if mode == "quote":
            with log.open("a", encoding="utf-8") as fh:
                fh.write(f"I1214 10:00:02.000000 1 input.go:3] text mentions code 429 in turn {turn}\n")
        say({"event": "step_update", "turn": turn})
        write_step("PLANNER_RESPONSE", content="ok", tool_calls=[{"name": "read_file", "args": {"Path": "notes.md"}}])
        write_step("GENERIC", status="DONE", content="# notes")
        run_hooks("PostInvocation")
        say({"event": "result", "result": f"ok {turn}", "live": os.environ.get("OV_BENCH_LIVE", "")})
    return 0


if __name__ == "__main__":
    sys.exit(main())
