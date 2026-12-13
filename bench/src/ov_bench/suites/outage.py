"""The server goes away for two turns and comes back: every message should arrive once, in order."""

from __future__ import annotations

from typing import Any

from rich.console import Console

from ov_bench import agy
from ov_bench import transcripts as tr
from ov_bench.cases import Cases
from ov_bench.harness import Bench
from ov_bench.plugins import Plugin
from ov_bench.suites.base import Suite, register, table, yes
from ov_bench.suites.capture import stop

TURNS_NEEDED = 5


def queue_files(bench: Bench, p: Plugin) -> dict[str, int]:
    """Messages waiting on disk: ov-agy's per-server queue, the official plugin's pending folder."""
    if p.kind == "ov-agy":
        out = {}
        for f in bench.data(p).rglob("wal/**/*.jsonl"):
            with f.open(encoding="utf-8") as fh:
                out[str(f.relative_to(bench.data(p)))] = sum(1 for _ in fh)
        return out
    pending = bench.home(p) / ".openviking" / "pending"
    return {"pending": len(list(pending.iterdir())) if pending.exists() else 0}


def keys(msgs: list[dict[str, Any]]) -> list[tuple[Any, Any]]:
    return [(m.get("turn_id"), m.get("role")) for m in msgs]


@register
class OutageSuite(Suite):
    name = "outage"
    summary = "messages captured while the server is down arrive once and in order after it returns"

    def run(self, bench: Bench, cases: Cases) -> dict[str, Any]:
        t = cases.outage
        cwd = t.cwd or str(bench.workspace)
        cuts = tr.cut_points(t.full)
        if len(cuts) < TURNS_NEEDED:
            raise ValueError(f"transcript {t.name} has {len(cuts)} turns; the outage needs at least {TURNS_NEEDED}")

        def upto(n: int) -> tuple[list[str], list[str]]:
            return t.full[:n], tr.subset(t.short, t.full[:n])

        out: dict[str, Any] = {"transcript": t.name, "turns": len(cuts), "plugins": {}}
        for p in bench.plugins:
            server = bench.server(p)
            base = f"{bench.tag}:outage:{p.name}"
            r: dict[str, Any] = {}
            # reference: the first five turns captured with the server up all along
            server.reset()
            cid, logs = bench.conversation(p, "outage-reference")
            server.label(f"{base}:reference")
            for c in cuts[:TURNS_NEEDED]:
                tr.write(logs, *upto(c))
                stop(bench, p, cid, logs, cwd)
            reference = keys(server.session(bench.session_id(p, cid)))
            # the run: two turns online, two turns with the server down, then recovery
            server.reset()
            cid, logs = bench.conversation(p, "outage")
            server.label(f"{base}:online")
            for c in cuts[:2]:
                tr.write(logs, *upto(c))
                stop(bench, p, cid, logs, cwd)
            before = keys(server.session(bench.session_id(p, cid)))
            server.stop()
            down = []
            for c in cuts[2:4]:
                tr.write(logs, *upto(c))
                s = stop(bench, p, cid, logs, cwd)
                down.append({"ms": s["ms"], "worker_s": s["worker_s"], "stdout": s["stdout"]})
            r["stops_while_down"] = down
            r["queued_while_down"] = queue_files(bench, p)
            bench.start_server(p)  # a new, empty server on the same port
            server.label(f"{base}:recover-repeat-stop")
            stop(bench, p, cid, logs, cwd)
            r["after_repeat_stop"] = len(server.session(bench.session_id(p, cid)))
            server.label(f"{base}:recover-new-session")
            cid2, logs2 = bench.conversation(p, "outage-new")
            tr.write(logs2, *upto(1))
            bench.run_hook(p, "SessionStart", agy.session_start(cid2, logs2, cwd, "hello"))
            bench.wait_idle(p, quiet_s=2.0)
            r["after_new_session_start"] = len(server.session(bench.session_id(p, cid)))
            server.label(f"{base}:recover-next-turn")
            tr.write(logs, *upto(cuts[4]))
            stop(bench, p, cid, logs, cwd)
            after = keys(server.session(bench.session_id(p, cid)))
            r["queued_after"] = queue_files(bench, p)
            combined = before + after
            r.update(
                {
                    "reference": len(reference),
                    "before_outage": len(before),
                    "after_recovery": len(after),
                    "complete_and_in_order": combined == reference,
                    "missing": [list(k) for k in reference if k not in combined],
                    "duplicates": sorted({repr(k) for k in combined if combined.count(k) > 1}),
                    "delivered_at": (
                        "the repeated Stop"
                        if r["after_repeat_stop"] > 0
                        else "the next session start"
                        if r["after_new_session_start"] > 0
                        else "the next turn"
                    ),
                }
            )
            out["plugins"][p.name] = r
            bench.log(
                f"  {p.name:10s} queued {sum(r['queued_while_down'].values())} while down | delivered at "
                f"{r['delivered_at']} | {len(combined)} of {len(reference)} | complete and in order "
                f"{r['complete_and_in_order']} | missing {len(r['missing'])} duplicates {len(r['duplicates'])}"
            )
        return out

    def render(self, data: dict[str, Any], plugins: list[str], console: Console) -> None:
        t = table(
            f"Outage ({data['transcript']}, server down for turns 3 and 4)",
            "Plugin",
            "Queued while down",
            "Delivered at",
            "Arrived",
            "Complete, in order",
            "Missing",
            "Duplicates",
            "Left queued",
        )
        for n in plugins:
            r = data["plugins"][n]
            t.add_row(
                n,
                str(sum(r["queued_while_down"].values())),
                r["delivered_at"],
                f"{r['before_outage'] + r['after_recovery']} of {r['reference']}",
                yes(r["complete_and_in_order"]),
                str(len(r["missing"])),
                str(len(r["duplicates"])),
                str(sum(r["queued_after"].values())),
            )
        console.print(t)


SUITE = OutageSuite
