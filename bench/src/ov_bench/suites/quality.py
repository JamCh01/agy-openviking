"""Which of the memories a question should bring up does each plugin inject, and where in the list?

The questions come from a file (see `questions.example.json`), each with the memories recall should
inject for it. Every question starts a conversation of its own and goes through each plugin's
PreInvocation hook, which searches the real server through the read-only proxy, one search at a time.

A memory the server no longer has does not count. Neither does a question whose search the server
failed, for any plugin: that says nothing about the plugins.
"""

from __future__ import annotations

import re
import statistics
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from typing import Any

import httpx
from rich.console import Console
from rich.markup import escape

from ov_bench import agy
from ov_bench import transcripts as tr
from ov_bench.cases import Cases
from ov_bench.harness import Bench, rotate
from ov_bench.mock.control import RecordingServer
from ov_bench.models import Question
from ov_bench.plugins import Plugin
from ov_bench.suites.base import Suite, ms, register, table
from ov_bench.suites.perf import stats
from ov_bench.suites.recall import requests, searches

# The user's own folder, with or without the user id: `viking://user/<id>/memories/…`.
OWN_FOLDER = re.compile(r"^viking://user/(?:[^/]+/)?(?=(?:memories|peers|resources|skills|sessions)/)")
LOOKUPS_AT_ONCE = 4
# The server gets no more questions after it failed this many in a row.
MAX_FAILURES = 3


def canonical(uri: str) -> str:
    """`uri` without a user id, so that addresses from different places compare equal."""
    return OWN_FOLDER.sub("viking://~/", uri.strip().rstrip("/"))


def matches(expected: str, uri: str) -> bool:
    """Whether `uri` is the expected memory, named by its address or by the end of its path."""
    want, have = canonical(expected), canonical(uri)
    return have == want if want.startswith("viking://") else have.endswith("/" + want.lstrip("/"))


def places(expect: list[str], injected: list[str]) -> list[int | None]:
    """Where each expected memory is in the injected ones, counted from 1."""
    return [next((i for i, uri in enumerate(injected, 1) if matches(e, uri)), None) for e in expect]


@dataclass
class Score:
    expected: int
    found: int
    any: int  # questions with at least one expected memory
    all: int  # questions with all of them
    first: float | None  # median place of the first expected memory, over the questions that have one
    mrr: float  # mean of 1 / that place, 0 for a question without one
    memories: float
    chars: float
    ms: dict[str, Any]
    hook_failures: int


def score(rows: list[dict[str, Any]], name: str) -> Score:
    results = [r["plugins"][name] for r in rows]
    found = [[p for p in r["places"] if p is not None] for r in results]
    firsts = [min(f) for f in found if f]
    return Score(
        expected=sum(len(r["places"]) for r in results),
        found=sum(len(f) for f in found),
        any=len(firsts),
        all=sum(len(f) == len(r["places"]) for f, r in zip(found, results, strict=True)),
        first=statistics.median(firsts) if firsts else None,
        mrr=round(sum(1 / f for f in firsts) / len(results), 3),
        memories=statistics.median(len(r["memories"]) for r in results),
        chars=statistics.median(r["chars"] for r in results),
        ms=stats([r["ms"] for r in results]),
        hook_failures=sum(r["timed_out"] or r["rc"] != 0 for r in results),
    )


def no_longer_there(server: RecordingServer, uris: list[str]) -> set[str]:
    """Those of `uris` the server says it does not have."""

    def missing(uri: str) -> bool:
        try:
            reply = http.get(f"{server.url}/api/v1/fs/stat", params={"uri": uri})
            # A server without this endpoint answers 404 too, but not with this code.
            return reply.status_code == 404 and reply.json()["error"]["code"] == "NOT_FOUND"
        except (httpx.HTTPError, ValueError, KeyError, TypeError):
            return False

    with httpx.Client(timeout=65) as http, ThreadPoolExecutor(LOOKUPS_AT_ONCE) as pool:
        return {uri for uri, gone in zip(uris, pool.map(missing, uris), strict=True) if gone}


def server_error(found: list[dict[str, Any]]) -> str:
    """Why a search says nothing about the plugin: the key was refused, or the server was busy or broken.

    Other client errors are part of the comparison, as when an older server lacks an endpoint.
    """
    status = next((s["status"] for s in found if s["status"] in (401, 403, 429) or s["status"] >= 500), None)
    return "" if status is None else f"HTTP {status}"


def unanswered(rows: list[dict[str, Any]], name: str) -> str:
    """How many questions the plugin found nothing for because no search of it was answered, and why."""
    without = [s for s in (r["plugins"][name]["searches"] for r in rows) if not any(x["status"] == 200 for x in s)]
    if not without:
        return ""
    why = ", ".join(sorted({f"HTTP {x['status']}" for s in without for x in s})) or "none was sent"
    questions = one_or_more(len(rows), "question", "questions")
    return f"no search was answered for {len(without)} of {questions} ({why})"


def ask(bench: Bench, p: Plugin, question: Question, cwd: str, expect: list[str]) -> dict[str, Any]:
    server = bench.server(p)
    cid, logs = bench.conversation(p, "quality")
    tr.write(logs, *tr.as_lines([agy.user_step(0, question.question)]))
    label = f"{bench.tag}:quality:{question.id}:{p.name}"
    server.label(label)
    start = server.position()
    hook = bench.run_hook(p, "PreInvocation", agy.pre_invocation(cid, logs, cwd, question.question, 0, 1))
    server.settle()  # a search the plugin gave up on still keeps the server busy
    text = hook.injected()
    memories = [canonical(uri) for uri in agy.memory_list(text)]
    return {
        "rc": hook.rc,
        "ms": hook.ms,
        "timed_out": hook.timed_out,
        "chars": len(text),
        "memories": memories,
        "places": places(expect, memories),
        "searches": [
            {"path": r["path"], "status": r["status"], "ms": r.get("upstream_ms")}
            for r in searches(requests(server, label, start))
        ],
    }


def cell(result: dict[str, Any]) -> str:
    found = [p for p in result["places"] if p is not None]
    text = f"{len(found)} of {len(result['places'])}"
    return f"{text}, first at {min(found)}" if found else text


def one_or_more(count: int, word: str, words: str) -> str:
    return f"{count:,} {word if count == 1 else words}"


@register
class QualitySuite(Suite):
    name = "quality"
    summary = "which of the expected memories recall injects, and where in the list"

    def run(self, bench: Bench, cases: Cases) -> dict[str, Any]:
        if not bench.hybrid:
            raise RuntimeError("the expected memories are on a real server; start this suite with `ov-bench quality`")
        for p in bench.plugins:
            bench.server(p).mode("hybrid")
        first = bench.server(bench.plugins[0])
        first.label(f"{bench.tag}:quality:expected")
        addresses = {e for q in cases.questions for e in q.expect if e.startswith("viking://")}
        gone = no_longer_there(first, sorted(addresses))
        left = {q.id: [e for e in q.expect if e not in gone] for q in cases.questions}
        questions = [q for q in cases.questions if left[q.id]]
        elsewhere = bench.workspace / "quality"
        elsewhere.mkdir(parents=True, exist_ok=True)
        rows: list[dict[str, Any]] = []
        failures, stopped = 0, None
        for i, q in enumerate(questions):
            row: dict[str, Any] = {"id": q.id, "chars": len(q.question), "expect": left[q.id], "server_error": ""}
            results: dict[str, Any] = {}
            for p in rotate(bench.plugins, i):
                results[p.name] = ask(bench, p, q, q.cwd or str(elsewhere), left[q.id])
                row["server_error"] = server_error(results[p.name]["searches"])
                if row["server_error"]:
                    break  # the question no longer counts, and the server has trouble enough
            rows.append(row | {"plugins": results})
            bench.log(
                f"  {i + 1}/{len(questions)} {q.id}: "
                + "; ".join(f"{n} {cell(r)} in {ms(r['ms'])}" for n, r in sorted(results.items()))
                + (f"; the server failed: {row['server_error']}" if row["server_error"] else "")
            )
            failures = failures + 1 if row["server_error"] else 0
            if failures == MAX_FAILURES:
                stopped = f"the server failed {failures} questions in a row ({row['server_error']})"
                break
        return {
            "questions": rows,
            "gone": sorted(canonical(uri) for uri in gone),
            "not_asked": [q.id for q in cases.questions if not left[q.id]],
            "stopped": stopped,
        }

    def render(self, data: dict[str, Any], plugins: list[str], console: Console) -> None:
        def say(text: str) -> None:
            console.print(f"  {text}", highlight=False)

        rows = [r for r in data["questions"] if not r["server_error"]]
        scores = {n: score(rows, n) for n in plugins} if rows else {}
        if scores:
            questions = one_or_more(len(rows), "question", "questions")
            expected = one_or_more(scores[plugins[0]].expected, "expected memory", "expected memories")
            t = table(f"Recall quality: {questions}, {expected}", "", *plugins)
            lines: dict[str, Callable[[Score], str]] = {
                "Expected memories injected": lambda s: f"{s.found} ({s.found / s.expected:.0%})",
                "Questions with at least one": lambda s: str(s.any),
                "Questions with all of them": lambda s: str(s.all),
                "Place of the first one, median": lambda s: "-" if s.first is None else f"{s.first:g}",
                "Mean reciprocal rank": lambda s: f"{s.mrr:.2f}",
                "Memories injected, median": lambda s: f"{s.memories:g}",
                "Characters injected, median": lambda s: f"{s.chars:,.0f}",
                "Hook time, median": lambda s: ms(s.ms["median"]),
                "Hook time, p90": lambda s: ms(s.ms["p90"]),
            }
            for label, show in lines.items():
                t.add_row(label, *(show(s) for s in scores.values()))
            console.print(t)
        several = len(plugins) > 1

        def worth_showing(row: dict[str, Any]) -> bool:
            found = [[p is not None for p in row["plugins"][n]["places"]] for n in plugins]
            return any(f != found[0] for f in found) if several else not all(found[0])

        shown = [r for r in rows if worth_showing(r)]
        if shown:
            title = "Questions the plugins answer differently" if several else "Questions with a memory missing"
            t = table(title, "Question", *plugins, numeric_from=99)
            for r in shown:
                t.add_row(r["id"], *(cell(r["plugins"][n]) for n in plugins))
            console.print(t)
        elif rows:
            say("every plugin injected the same expected memories" if several else "no expected memory is missing")
        for n, s in scores.items():
            if s.hook_failures:
                say(f"[red]{n}: the hook failed or ran out of time for {s.hook_failures} of {len(rows)} questions[/]")
            if problem := unanswered(rows, n):
                say(f"[yellow]{n}: {problem}[/]")
        if data["gone"]:
            count = len(data["gone"])
            verb = "is" if count == 1 else "are"
            say(
                f"{one_or_more(count, 'expected memory', 'expected memories')} {verb} no longer on the server and "
                f"did not count (`--json` lists them)"
                + (f"; not asked: {', '.join(data['not_asked'])}" if data["not_asked"] else "")
            )
        failed = [f"{r['id']} ({r['server_error']})" for r in data["questions"] if r["server_error"]]
        if failed:
            say(f"[yellow]left out because the server failed:[/] {', '.join(failed)}")
        if data["stopped"]:
            say(f"[red]stopped early:[/] {escape(data['stopped'])}")


SUITE = QualitySuite
