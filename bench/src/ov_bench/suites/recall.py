"""SessionStart and the first PreInvocation of a turn, then the calls that should not search.

Each case is the start of a session: SessionStart, then the first PreInvocation, which carries the
user's prompt. With `--upstream` both go to the real server through the read-only proxy; otherwise
the mock answers with canned memories after a delay that grows with the query, modelled on
production (about 0.8 s plus 0.45 s per 1,000 characters), so a long prompt still outlasts a short
deadline. The tool-loop call, a wake-up after the turn and a repeated call of the same turn then
run against the mock, and none of them should search.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

from rich.console import Console

from ov_bench import agy
from ov_bench import transcripts as tr
from ov_bench.cases import Cases, RecallCase
from ov_bench.harness import Bench, rotate
from ov_bench.mock.control import RecordingServer
from ov_bench.plugins import Plugin
from ov_bench.suites.base import Suite, ms, register, table

MOCK_MEMORIES = 10
MOCK_LATENCY = "800+450"


def requests(server: RecordingServer, label: str, start: int = 0) -> list[dict[str, Any]]:
    """What the plugin sent while the server carried `label`, without headers or responses."""
    out = []
    for e in server.entries(label, start=start):
        item: dict[str, Any] = {
            "method": e["method"],
            "path": e["path"],
            "status": e["status"],
            "how": e["how"],
            "ms": e.get("ms"),
        }
        for key in ("upstream_ms", "mock_delay_ms", "stripped_session_id"):
            if e.get(key) is not None:
                item[key] = e[key]
        if e["method"] != "GET" and e.get("body") is not None:
            item["body"] = e["body"]
        if e.get("query"):
            item["query"] = e["query"]
        peer = {k.lower(): v for k, v in (e.get("headers") or {}).items()}.get("x-openviking-actor-peer")
        if peer:
            item["actor_peer"] = peer
        out.append(item)
    return out


def searches(reqs: list[dict[str, Any]]) -> list[dict[str, Any]]:
    return [r for r in reqs if str(r["path"]).startswith("/api/v1/search/")]


def recall_phase(bench: Bench, server: RecordingServer) -> None:
    """The server answers searches like production: upstream with `--upstream`, else canned and delayed."""
    if bench.hybrid:
        server.mode("hybrid")
    else:
        server.mode("mock")
        server.mock(memories=MOCK_MEMORIES, search_latency=MOCK_LATENCY)


def quiet_phase(server: RecordingServer) -> None:
    server.mode("mock")
    server.mock(memories=0, search_latency="0")


def last_recall(bench: Bench, p: Plugin) -> dict[str, Any] | None:
    """ov-agy's record of its latest recall (status, deadline), if it wrote one."""
    for base in (bench.data(p), bench.home(p)):
        for path in base.rglob("last-recall.json"):
            try:
                snapshot: dict[str, Any] = json.loads(path.read_text(encoding="utf-8"))
            except (OSError, ValueError):
                return None
            return snapshot
    return None


def run_case(bench: Bench, case: RecallCase, order: list[Plugin]) -> dict[str, Any]:
    result: dict[str, Any] = {
        "id": case.id,
        "chars": len(case.prompt),
        "workspace": Path(case.cwd).name,
        "prompt": case.prompt,
    }
    for p in order:
        server = bench.server(p)
        for base_dir in (bench.data(p), bench.home(p)):
            for path in base_dir.rglob("last-recall.json"):
                path.unlink()
        cid, logs = bench.conversation(p, f"recall-{case.id}")
        tr.write(logs, *tr.as_lines([case.first_step]))
        r: dict[str, Any] = {}
        base = f"{bench.tag}:recall:{case.id}:{p.name}"
        # 1. SessionStart
        recall_phase(bench, server)
        server.label(f"{base}:start")
        ss = bench.run_hook(p, "SessionStart", agy.session_start(cid, logs, case.cwd, case.prompt))
        bench.wait_idle(p, quiet_s=1.0, max_s=30)
        start_text = ss.injected()
        r["start"] = {
            "rc": ss.rc,
            "ms": ss.ms,
            "timed_out": ss.timed_out,
            "chars": len(start_text),
            "blocks": agy.blocks(start_text),
            "text": start_text,
            "stderr": ss.stderr[-600:],
            "requests": requests(server, f"{base}:start"),
        }
        steps = 1
        if start_text:
            tr.append(logs, [agy.system_step(1, start_text)])
            steps = 2
        # 2. the first PreInvocation of the turn
        server.label(f"{base}:prompt")
        pi = bench.run_hook(p, "PreInvocation", agy.pre_invocation(cid, logs, case.cwd, case.prompt, 0, steps))
        bench.wait_idle(p, quiet_s=1.0, max_s=30)
        text = pi.injected()
        reqs = requests(server, f"{base}:prompt")
        found = searches(reqs)
        r["prompt"] = {
            "rc": pi.rc,
            "ms": pi.ms,
            "timed_out": pi.timed_out,
            "chars": len(text),
            "blocks": agy.blocks(text),
            "memories": sorted(agy.memories(text)),
            "text": text,
            "stderr": pi.stderr[-600:],
            "requests": reqs,
            "searches": len(found),
            "search_ms": max((s.get("upstream_ms") or s.get("mock_delay_ms") or 0) for s in found) if found else None,
            "last_recall": last_recall(bench, p),
        }
        if text:
            tr.append(logs, [agy.system_step(steps, text)])
            steps += 1
        # 3. calls that should not search
        quiet_phase(server)
        checks: dict[str, Any] = {}
        tr.append(
            logs,
            [
                {
                    "step_index": steps,
                    "source": "MODEL",
                    "type": "PLANNER_RESPONSE",
                    "status": "DONE",
                    "created_at": "2026-01-05T09:00:05Z",
                    "content": "Let me look.",
                    "tool_calls": [{"name": "read_file", "args": {"Path": f"{case.cwd}/README.md"}}],
                }
            ],
        )
        rest = [
            {
                "step_index": steps + 1,
                "source": "MODEL",
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-01-05T09:00:06Z",
                "content": "Created At: x\nCompleted At: x\n# README\n",
            },
            {
                "step_index": steps + 2,
                "source": "MODEL",
                "type": "PLANNER_RESPONSE",
                "status": "DONE",
                "created_at": "2026-01-05T09:00:08Z",
                "content": "Here is the answer.",
            },
        ]
        for name, invocation, initial, before in (
            ("tool_loop", 1, steps + 1, None),
            ("wakeup", 0, steps + 3, rest),
            ("repeat_same_turn", 0, 2 if start_text else 1, None),
        ):
            if before:
                tr.append(logs, before)
            server.label(f"{base}:{name}")
            h = bench.run_hook(
                p, "PreInvocation", agy.pre_invocation(cid, logs, case.cwd, case.prompt, invocation, initial)
            )
            bench.wait_idle(p, quiet_s=0.8, max_s=20)
            reqs = requests(server, f"{base}:{name}")
            checks[name] = {
                "ms": h.ms,
                "injected_chars": len(h.injected()),
                "searches": len(searches(reqs)),
                "requests": reqs,
            }
        r["checks"] = checks
        result[p.name] = r
        lr = r["prompt"]["last_recall"] or {}
        deadline = f" deadline {lr['deadline_ms']} ms" if lr.get("deadline_ms") else ""
        bench.log(
            f"  {case.id:9s} {len(case.prompt):6d} ch  {p.name:10s} start {ss.ms:7.0f} ms {len(start_text):6d} ch | "
            f"recall {pi.ms:7.0f} ms {len(r['prompt']['memories']):2d} memories{deadline} | "
            f"searches after: {[c['searches'] for c in checks.values()]}"
        )
    return result


def jaccard(a: set[str], b: set[str]) -> float:
    return round(len(a & b) / len(a | b), 2) if a | b else 1.0


@register
class RecallSuite(Suite):
    name = "recall"
    summary = "session start and recall on the first prompt; later calls of the turn must not search"

    def run(self, bench: Bench, cases: Cases) -> dict[str, Any]:
        out = [run_case(bench, case, rotate(bench.plugins, i)) for i, case in enumerate(cases.recall)]
        return {
            "cases": out,
            "upstream": bench.hybrid,
            "mock": None if bench.hybrid else {"memories": MOCK_MEMORIES, "search_latency": MOCK_LATENCY},
        }

    def render(self, data: dict[str, Any], plugins: list[str], console: Console) -> None:
        first = plugins[0]
        t = table(
            "Recall on the first prompt",
            "Case",
            "Chars",
            *(f"{n} recall" for n in plugins),
            *(f"{n} memories" for n in plugins),
            *(f"same as {first}" for n in plugins[1:]),
            numeric_from=1,
        )
        s = table("Session start", "Case", *(f"{n}" for n in plugins), "Searches after the prompt", numeric_from=1)
        for case in data["cases"]:
            recall_cells, memory_cells, same = [], [], []
            mem0 = set(case[first]["prompt"]["memories"])
            for n in plugins:
                prompt = case[n]["prompt"]
                lr = prompt.get("last_recall") or {}
                deadline = f" (of {lr['deadline_ms']:,})" if lr.get("deadline_ms") else ""
                recall_cells.append(f"{ms(prompt['ms'])}{deadline}")
                memory_cells.append(str(len(prompt["memories"])) if prompt["memories"] else "[red]0[/]")
            for n in plugins[1:]:
                same.append(f"{jaccard(mem0, set(case[n]['prompt']['memories'])):.2f}")
            t.add_row(case["id"], f"{case['chars']:,}", *recall_cells, *memory_cells, *same)
            extra = {n: sum(c["searches"] for c in case[n]["checks"].values()) for n in plugins}
            s.add_row(
                case["id"],
                *(f"{ms(case[n]['start']['ms'])} · {case[n]['start']['chars']:,} ch" for n in plugins),
                " ".join(f"{n}={v}" for n, v in extra.items()),
            )
        console.print(t)
        console.print(s)
        if data.get("mock"):
            console.print(
                f"  mock server: {data['mock']['memories']} canned memories, search delay "
                f"{data['mock']['search_latency']} ms (+ per 1,000 query characters)"
            )


SUITE = RecallSuite
