"""Messages queued for server A, then the config points at server B with another key.

B belongs to another account, so it should receive none of the conversation queued for A.
"""

from __future__ import annotations

import time
from typing import Any

from rich.console import Console

from ov_bench import agy
from ov_bench import transcripts as tr
from ov_bench.cases import Cases
from ov_bench.harness import Bench
from ov_bench.mock.control import RecordingServer
from ov_bench.suites.base import Suite, register, table
from ov_bench.suites.capture import stop

OTHER_KEY = "other-account-key-9999"


@register
class SwitchSuite(Suite):
    name = "switch"
    summary = "messages queued for one server and key never reach another server or account"

    def run(self, bench: Bench, cases: Cases) -> dict[str, Any]:
        t = cases.outage
        cwd = t.cwd or str(bench.workspace)
        cuts = tr.cut_points(t.full)
        if len(cuts) < 4:
            raise ValueError(f"transcript {t.name} has {len(cuts)} turns; the switch needs at least 4")

        def upto(n: int) -> tuple[list[str], list[str]]:
            return t.full[:n], tr.subset(t.short, t.full[:n])

        out: dict[str, Any] = {"transcript": t.name, "plugins": {}}
        for p in bench.plugins:
            server = bench.server(p)
            server.reset()
            cid, logs = bench.conversation(p, "switch")
            tr.write(logs, *upto(cuts[1]))
            stop(bench, p, cid, logs, cwd)  # turns 1-2 reach server A
            on_a = len(server.session(bench.session_id(p, cid)))
            server.stop()  # A goes away
            tr.write(logs, *upto(cuts[3]))
            stop(bench, p, cid, logs, cwd)  # turns 3-4 wait for A
            other = RecordingServer(bench.run_dir / "logs" / f"server-{p.name}-B.jsonl").start()
            try:
                bench.write_config(p, other.url, key=OTHER_KEY)
                cid2, logs2 = bench.conversation(p, "switch-new")
                tr.write(logs2, *upto(1))
                bench.run_hook(p, "SessionStart", agy.session_start(cid2, logs2, cwd, "hello"))
                bench.wait_idle(p, quiet_s=1.5, max_s=30)
                bench.run_hook(p, "Stop", agy.stop(cid, logs, cwd))
                bench.wait_idle(p, quiet_s=1.5, max_s=30)
                time.sleep(1)
                got = other.session(bench.session_id(p, cid))
                writes = [f"{e['method']} {e['path']}" for e in other.entries() if e["method"] in ("POST", "PATCH")]
            finally:
                other.close()
                bench.start_server(p)  # back to its own server and config for later suites
            out["plugins"][p.name] = {"on_a": on_a, "old_messages_on_b": len(got), "writes_on_b": writes[:12]}
            bench.log(f"  {p.name:10s} server B received {len(got)} messages queued for server A")
        return out

    def render(self, data: dict[str, Any], plugins: list[str], console: Console) -> None:
        t = table(
            "Server switch: A goes down with messages queued, the config moves to B with another key",
            "Plugin",
            "Sent to A",
            "A's messages on B",
            "Writes on B",
            numeric_from=1,
        )
        for n in plugins:
            r = data["plugins"][n]
            leaked = r["old_messages_on_b"]
            t.add_row(n, str(r["on_a"]), f"[red]{leaked}[/]" if leaked else "0", ", ".join(r["writes_on_b"]) or "none")
        console.print(t)


SUITE = SwitchSuite
