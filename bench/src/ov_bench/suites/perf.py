"""Hook latency against a mock that answers at once: what each plugin costs on its own.

Every sample round runs each plugin once, starting with a different plugin each round, so machine
load falls on all of them alike. Three warm-up rounds are not counted.
"""

from __future__ import annotations

import statistics
from collections.abc import Callable
from pathlib import Path
from typing import Any

from rich.console import Console

from ov_bench import agy
from ov_bench import transcripts as tr
from ov_bench.cases import Cases
from ov_bench.harness import Bench, rotate
from ov_bench.plugins import Plugin
from ov_bench.suites.base import Suite, ms, register, table

WARMUP = 3


def stats(xs: list[float]) -> dict[str, Any]:
    xs = sorted(xs)
    return {
        "median": round(statistics.median(xs), 1),
        "p90": round(xs[max(0, int(len(xs) * 0.9) - 1)], 1),
        "min": round(xs[0], 1),
        "max": round(xs[-1], 1),
        "n": len(xs),
    }


@register
class PerfSuite(Suite):
    name = "perf"
    summary = "median hook time per plugin against an instant mock, sampled in rotating order"

    def run(self, bench: Bench, cases: Cases) -> dict[str, Any]:
        rounds = bench.options.rounds or 20
        cwd = cases.perf.cwd or str(bench.workspace)
        prompt = cases.perf_prompt
        user = agy.user_step(0, prompt)

        def fresh(p: Plugin, lines: tuple[list[str], list[str]] | None = None) -> tuple[str, Path]:
            cid, logs = bench.conversation(p, "perf")
            tr.write(logs, *(lines or tr.as_lines([user])))
            return cid, logs

        def first(p: Plugin) -> dict[str, Any]:
            cid, logs = fresh(p)
            return agy.pre_invocation(cid, logs, cwd, prompt, 0, 1)

        def loop(p: Plugin) -> dict[str, Any]:
            cid, logs = fresh(p)
            return agy.pre_invocation(cid, logs, cwd, prompt, 3, 1)

        def post(p: Plugin) -> dict[str, Any]:
            cid, logs = fresh(p)
            return agy.post_invocation(cid, logs, cwd, prompt, 0, 1)

        def start(p: Plugin) -> dict[str, Any]:
            cid, logs = fresh(p)
            return agy.session_start(cid, logs, cwd, prompt)

        def stop(p: Plugin) -> dict[str, Any]:
            cid, logs = fresh(p, (cases.perf.full, cases.perf.short))
            return agy.stop(cid, logs, cwd)

        hooks: list[tuple[str, str, str | None, Callable[[Plugin], dict[str, Any]], bool]] = [
            (
                "PreToolUse, file tool",
                "PreToolUse",
                "read_file",
                lambda p: agy.pre_tool("read_file", {"Path": f"{cwd}/README.md"}, cwd),
                False,
            ),
            (
                "PreToolUse, run_command",
                "PreToolUse",
                "run_command",
                lambda p: agy.pre_tool("run_command", {"CommandLine": "ls"}, cwd),
                False,
            ),
            ("SessionStart", "SessionStart", None, start, True),
            ("PreInvocation, first call of a turn", "PreInvocation", None, first, True),
            ("PreInvocation, tool-loop call", "PreInvocation", None, loop, False),
            ("PostInvocation", "PostInvocation", None, post, False),
            ("Stop, capture detached", "Stop", None, stop, True),
        ]
        results: dict[str, dict[str, Any]] = {p.name: {} for p in bench.plugins}
        for label, event, tool, make, wait in hooks:
            runs = [p for p in bench.plugins if event in p.hooks and (tool is None or p.hooks[event].selects(tool))]
            times: dict[str, list[float]] = {p.name: [] for p in runs}
            timeouts = dict.fromkeys(times, 0)
            for i in range(rounds + WARMUP):
                for p in rotate(runs, i):
                    r = bench.run_hook(p, event, make(p))
                    if wait:
                        bench.wait_idle(p, quiet_s=0.5, max_s=30)
                    if i >= WARMUP:
                        times[p.name].append(r.ms)
                        timeouts[p.name] += r.timed_out
            for p in bench.plugins:
                results[p.name][label] = (
                    (stats(times[p.name]) | {"timed_out": timeouts[p.name]}) if p.name in times else None
                )
            bench.log(
                f"  {label:38s} "
                + " | ".join(
                    f"{p.name} {results[p.name][label]['median']:7.1f} ms"
                    if results[p.name][label]
                    else f"{p.name} not run"
                    for p in bench.plugins
                )
            )
        return {"rounds": rounds, "warmup": WARMUP, "hooks": results}

    def render(self, data: dict[str, Any], plugins: list[str], console: Console) -> None:
        first = plugins[0]
        others = plugins[1:]
        t = table(
            f"Hook time, median (p90) of {data['rounds']} rounds", "Hook", *plugins, *(f"{n} ÷ {first}" for n in others)
        )
        labels = list(data["hooks"][first].keys())
        for label in labels:
            cells, ratios = [], []
            base = data["hooks"][first].get(label)
            for n in plugins:
                v = data["hooks"][n].get(label)
                cells.append(f"{ms(v['median'])} ({ms(v['p90'])})" if v else "[dim]not run[/]")
            for n in others:
                v = data["hooks"][n].get(label)
                ratios.append(f"{v['median'] / base['median']:.2f}×" if v and base else "-")
            t.add_row(label, *cells, *ratios)
        console.print(t)


SUITE = PerfSuite
