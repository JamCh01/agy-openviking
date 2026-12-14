"""After a CHECKPOINT: does memory come back before the user speaks again, and is the session committed?

When agy compacts a long conversation it writes a CHECKPOINT step, a summary that replaces the
history, so memory injected earlier drops out of the model's view. The case's CHECKPOINT lands in
the middle of a turn, so the next model call is a tool-loop call.
"""

from __future__ import annotations

import json
from typing import Any

from rich.console import Console

from ov_bench import agy
from ov_bench import transcripts as tr
from ov_bench.cases import Cases
from ov_bench.harness import Bench
from ov_bench.suites.base import Suite, ms, register, table
from ov_bench.suites.capture import stop
from ov_bench.suites.recall import quiet_phase, recall_phase, requests


@register
class CompactSuite(Suite):
    name = "compact"
    summary = "after a mid-turn CHECKPOINT, memory is injected again and the session is committed"

    def run(self, bench: Bench, cases: Cases) -> dict[str, Any]:
        t = cases.compact
        full, short = t.full, t.short
        cwd = t.cwd or str(bench.workspace)
        ck = tr.checkpoint_index(full)
        if ck is None:
            raise ValueError(f"transcript {t.name} has no CHECKPOINT step")
        steps = [json.loads(line) for line in full]
        users = [i for i, s in enumerate(steps) if tr.is_user_prompt(s)]
        turn_start = max(i for i in users if i < ck)
        invocations = max(1, sum(s.get("type") == "PLANNER_RESPONSE" for s in steps[turn_start:ck]))
        first_prompt = tr.user_request_text(steps[users[0]]["content"])
        turn_prompt = tr.user_request_text(steps[turn_start]["content"])
        out: dict[str, Any] = {"transcript": t.name, "checkpoint_line": ck, "turn_start": turn_start, "plugins": {}}
        for p in bench.plugins:
            server = bench.server(p)
            server.reset()
            quiet_phase(server)
            cid, logs = bench.conversation(p, "compact")
            base = f"{bench.tag}:compact:{p.name}"
            r: dict[str, Any] = {}
            # start the session as agy would, so the plugin has its usual state
            tr.write(logs, full[:1], tr.subset(short, full[:1]))
            server.label(f"{base}:start")
            bench.run_hook(p, "SessionStart", agy.session_start(cid, logs, cwd, first_prompt))
            bench.run_hook(p, "PreInvocation", agy.pre_invocation(cid, logs, cwd, first_prompt, 0, 1))
            bench.wait_idle(p, quiet_s=1.0)
            # capture up to the compaction
            tr.write(logs, full[:ck], tr.subset(short, full[:ck]))
            server.label(f"{base}:capture-before")
            stop(bench, p, cid, logs, cwd)
            # the CHECKPOINT is written; the next model call is a tool-loop call of the same turn
            tr.write(logs, full[: ck + 1], tr.subset(short, full[: ck + 1]))
            recall_phase(bench, server)
            server.label(f"{base}:after-checkpoint")
            loop = bench.run_hook(
                p, "PreInvocation", agy.pre_invocation(cid, logs, cwd, turn_prompt, invocations, turn_start + 1)
            )
            bench.wait_idle(p, quiet_s=2.0, max_s=120)
            quiet_phase(server)
            text = loop.injected()
            r["after_checkpoint"] = {
                "ms": loop.ms,
                "chars": len(text),
                "blocks": agy.blocks(text),
                "head": text[:600],
                "requests": requests(server, f"{base}:after-checkpoint"),
            }
            # the rest of the turn, then a Stop
            tr.write(logs, full, short)
            server.label(f"{base}:capture-after")
            stop(bench, p, cid, logs, cwd)
            # the user's next prompt
            tr.append(logs, [agy.user_step(len(full), cases.compact_follow_up)])
            recall_phase(bench, server)
            server.label(f"{base}:next-turn")
            nt = bench.run_hook(
                p, "PreInvocation", agy.pre_invocation(cid, logs, cwd, cases.compact_follow_up, 0, len(full) + 1)
            )
            bench.wait_idle(p, quiet_s=1.5)
            quiet_phase(server)
            text = nt.injected()
            r["next_turn"] = {
                "ms": nt.ms,
                "chars": len(text),
                "blocks": agy.blocks(text),
                "head": text[:300],
                "requests": requests(server, f"{base}:next-turn"),
            }
            r["captured"] = len(server.session(bench.session_id(p, cid)))
            r["commits"] = [e["path"] for e in server.entries(prefix=base) if str(e["path"]).endswith("/commit")]
            out["plugins"][p.name] = r
            bench.log(
                f"  {p.name:10s} after the checkpoint: {r['after_checkpoint']['chars']:6d} ch "
                f"{r['after_checkpoint']['blocks']} | next prompt: {r['next_turn']['chars']:6d} ch "
                f"{r['next_turn']['blocks']} | commits {len(r['commits'])} | captured {r['captured']}"
            )
        return out

    def render(self, data: dict[str, Any], plugins: list[str], console: Console) -> None:
        t = table(
            f"Compaction ({data['transcript']}, CHECKPOINT at line {data['checkpoint_line']})",
            "Plugin",
            "Next model call",
            "Blocks",
            "User's next prompt",
            "Blocks ",
            "Commits",
            "Captured",
        )
        for n in plugins:
            r = data["plugins"][n]
            a, b = r["after_checkpoint"], r["next_turn"]
            t.add_row(
                n,
                f"{a['chars']:,} ch · {ms(a['ms'])}",
                " ".join(f"{x}{'=' + y if y else ''}" for x, y in a["blocks"]),
                f"{b['chars']:,} ch · {ms(b['ms'])}",
                " ".join(f"{x}{'=' + y if y else ''}" for x, y in b["blocks"]),
                str(len(r["commits"])),
                str(r["captured"]),
            )
        console.print(t)


SUITE = CompactSuite
