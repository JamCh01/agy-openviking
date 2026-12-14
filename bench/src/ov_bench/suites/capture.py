"""Stop: what each plugin sends to the OpenViking session, against the mock.

Each transcript is captured three ways: one Stop over the finished transcript, the same Stop again
(which should send nothing), and a Stop at the end of every turn with one Stop in the middle while
agy is still writing a line. Bulk and turn-by-turn capture should send the same messages, and the
mock rejects anything OpenViking v0.5.8 would.
"""

from __future__ import annotations

import collections
import statistics
from pathlib import Path
from typing import Any

from rich.console import Console

from ov_bench import agy
from ov_bench import transcripts as tr
from ov_bench.cases import Cases
from ov_bench.harness import Bench, rotate
from ov_bench.mock.control import RecordingServer
from ov_bench.plugins import Plugin
from ov_bench.suites.base import Suite, register, table, yes


def stop(
    bench: Bench, p: Plugin, cid: str, logs: Path, cwd: str, max_s: float = 120, extra_env: dict[str, str] | None = None
) -> dict[str, Any]:
    """A Stop hook, then the wait for its detached capture to finish."""
    r = bench.run_hook(p, "Stop", agy.stop(cid, logs, cwd), extra_env=extra_env)
    waited = bench.wait_idle(p, quiet_s=1.2, max_s=max_s)
    return {
        "rc": r.rc,
        "ms": r.ms,
        "timed_out": r.timed_out,
        "stdout": r.stdout.strip()[:300],
        "worker_s": waited,
        "stderr": r.stderr[-400:],
    }


def summarize(msgs: list[dict[str, Any]]) -> dict[str, Any]:
    roles = collections.Counter(str(m.get("role")) for m in msgs)
    parts: collections.Counter[str] = collections.Counter()
    tool_status: collections.Counter[str] = collections.Counter()
    tool_names: collections.Counter[str] = collections.Counter()
    turn_role: collections.Counter[tuple[str, str]] = collections.Counter()
    text_chars = tool_out_chars = with_time = 0
    for m in msgs:
        turn_role[(str(m.get("turn_id")), str(m.get("role")))] += 1
        with_time += bool(m.get("created_at"))
        for part in m.get("parts") or []:
            parts[str(part.get("type"))] += 1
            if part.get("type") == "text":
                text_chars += len(part.get("text") or "")
            elif part.get("type") == "tool":
                tool_status[str(part.get("tool_status"))] += 1
                tool_names[str(part.get("tool_name"))] += 1
                tool_out_chars += len(part.get("tool_output") or "")
    return {
        "messages": len(msgs),
        "roles": dict(roles),
        "parts": dict(parts),
        "tool_status": dict(tool_status),
        "tool_names_top": tool_names.most_common(8),
        "text_chars": text_chars,
        "tool_output_chars": tool_out_chars,
        "with_created_at": with_time,
        "duplicate_turn_role": {f"{k[0]}:{k[1]}": v for k, v in turn_role.items() if v > 1},
    }


def server_summary(server: RecordingServer, prefix: str) -> dict[str, Any]:
    rows = server.entries(prefix=prefix)
    calls = collections.Counter(f"{e['method']} {str(e['path']).split('/')[-1]}" for e in rows)
    return {
        "calls": dict(calls),
        "rejected": [e.get("problems") for e in rows if e["how"] == "local-rejected"][:5],
        "notes": sorted({n for e in rows for n in (e.get("notes") or [])})[:10],
        "config_patches": [e.get("body") for e in rows if e["method"] == "PATCH"][:3],
        "commits": sum(str(e["path"]).endswith("/commit") for e in rows),
    }


def signature(m: dict[str, Any]) -> tuple[Any, ...]:
    return (
        m.get("role"),
        m.get("turn_id"),
        tuple((x.get("type"), x.get("text") or x.get("tool_id") or "") for x in m.get("parts") or []),
    )


def capture_one(bench: Bench, p: Plugin, t: tr.Transcript) -> dict[str, Any]:
    server = bench.server(p)
    cwd = t.cwd or str(bench.workspace)
    base = f"{bench.tag}:capture:{t.name}:{p.name}"
    res: dict[str, Any] = {}
    # bulk: one Stop over the finished transcript, then the same Stop again
    server.reset()
    cid, logs = bench.conversation(p, f"capture-{t.name}-bulk")
    tr.write(logs, t.full, t.short)
    server.label(f"{base}:bulk")
    res["bulk_stop"] = stop(bench, p, cid, logs, cwd)
    bulk = server.session(bench.session_id(p, cid))
    res["bulk"] = summarize(bulk)
    server.label(f"{base}:repeat")
    res["repeat_stop"] = stop(bench, p, cid, logs, cwd)
    res["repeat_added"] = len(server.session(bench.session_id(p, cid))) - len(bulk)
    res["bulk_server"] = server_summary(server, f"{base}:bulk")
    res["repeat_server"] = server_summary(server, f"{base}:repeat")
    # turn by turn, with one Stop while a line is half written
    server.reset()
    cid, logs = bench.conversation(p, f"capture-{t.name}-turns")
    cuts = tr.cut_points(t.full)
    mid = cuts[len(cuts) // 2] if len(cuts) > 2 else None
    server.label(f"{base}:turns")
    stops = []
    for c in cuts:
        prefix = t.full[:c]
        if c == mid and c < len(t.full):
            half = t.full[c][: max(20, len(t.full[c]) // 2)]
            tr.write(logs, prefix, tr.subset(t.short, prefix), partial_tail=half)
            stops.append({"cut": c, "partial": True, **stop(bench, p, cid, logs, cwd)})
        tr.write(logs, prefix, tr.subset(t.short, prefix))
        stops.append({"cut": c, **stop(bench, p, cid, logs, cwd)})
    turns = server.session(bench.session_id(p, cid))
    res.update(
        {
            "turns": summarize(turns),
            "turn_stops": len(stops),
            "stop_ms": [s["ms"] for s in stops],
            "worker_s": [s["worker_s"] for s in stops],
            "turns_server": server_summary(server, f"{base}:turns"),
            "bulk_equals_turns": [signature(m) for m in bulk] == [signature(m) for m in turns],
            "sample": bulk[:2] + [m for m in bulk if any(x.get("type") == "tool" for x in m.get("parts") or [])][:1],
        }
    )
    return res


@register
class CaptureSuite(Suite):
    name = "capture"
    summary = "Stop sends each transcript once, the same in bulk and turn by turn, with nothing rejected"

    def run(self, bench: Bench, cases: Cases) -> dict[str, Any]:
        out = []
        for i, t in enumerate(cases.capture):
            row: dict[str, Any] = {"id": t.name, "lines": len(t.full), "prompts": len(tr.cut_points(t.full))}
            for p in rotate(bench.plugins, i):
                res = capture_one(bench, p, t)
                row[p.name] = res
                rejected = len(res["bulk_server"]["rejected"]) + len(res["turns_server"]["rejected"])
                bench.log(
                    f"  {t.name:10s} {p.name:10s} {res['bulk']['messages']:4d} messages, "
                    f"parts {res['bulk']['parts']} | "
                    f"repeat +{res['repeat_added']} | turn by turn {res['turns']['messages']} same="
                    f"{res['bulk_equals_turns']} | duplicates {len(res['turns']['duplicate_turn_role'])} | "
                    f"rejected {rejected}"
                )
            out.append(row)
        return {"transcripts": out}

    def render(self, data: dict[str, Any], plugins: list[str], console: Console) -> None:
        t = table(
            "Capture",
            "Transcript",
            "Plugin",
            "Messages",
            "Tool parts",
            "Timestamps",
            "Repeat adds",
            "Same turn by turn",
            "Duplicates",
            "Rejected",
            "Capture worker",
            numeric_from=2,
        )
        for row in data["transcripts"]:
            for n in plugins:
                r = row[n]
                workers = [w for w in r["worker_s"] if w is not None]
                t.add_row(
                    f"{row['id']} ({row['lines']} lines)",
                    n,
                    str(r["bulk"]["messages"]),
                    str(r["bulk"]["parts"].get("tool", 0)),
                    f"{r['bulk']['with_created_at']}/{r['bulk']['messages']}",
                    str(r["repeat_added"]),
                    yes(r["bulk_equals_turns"]),
                    str(len(r["turns"]["duplicate_turn_role"])),
                    str(len(r["bulk_server"]["rejected"]) + len(r["turns_server"]["rejected"])),
                    f"{statistics.median(workers):.1f} s" if workers else "-",
                )
        console.print(t)


SUITE = CaptureSuite
