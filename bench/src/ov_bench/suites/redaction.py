"""Made-up credentials in a session: do they reach the server, the disk queue or a recall query?

ov-agy redacts only with `redactSecrets` on, so it runs twice: with the switch off (the default,
where the secrets are expected to pass) and on. Other plugins run once as they are. The session
also holds look-alikes (code, test output, placeholders, a hash) that must come through intact.
The suite always runs against the mock, even with `--upstream`, so no query leaves the machine.
"""

from __future__ import annotations

import json
from typing import Any

from rich.console import Console

from ov_bench import agy
from ov_bench import transcripts as tr
from ov_bench.cases import Cases
from ov_bench.harness import Bench
from ov_bench.plugins import Plugin
from ov_bench.suites.base import Suite, register, table
from ov_bench.suites.capture import stop
from ov_bench.suites.recall import requests, searches


def contains(text: str, needle: str) -> bool:
    """`needle` in `text`, as plain text or the way it reads inside a JSON string."""
    return needle in text or json.dumps(needle, ensure_ascii=False)[1:-1] in text


def disk_text(bench: Bench, p: Plugin) -> str:
    """Everything the plugin keeps on disk that could hold a message: queues, state, logs."""
    chunks = []
    for base in (bench.data(p), bench.home(p) / ".openviking"):
        if not base.exists():
            continue
        for f in base.rglob("*"):
            if f.is_file() and f.suffix in (".jsonl", ".json", ".log", "") and f.stat().st_size < 5_000_000:
                chunks.append(f.read_text(encoding="utf-8", errors="replace"))
    return "\n".join(chunks)


def check(bench: Bench, p: Plugin, t: tr.Transcript, switch: str | None) -> dict[str, Any]:
    server = bench.server(p)
    cwd = t.cwd or str(bench.workspace)
    extra = {"OPENVIKING_REDACT_SECRETS": switch} if switch is not None else None
    bench.reset_plugin(p)
    base = f"{bench.tag}:redaction:{p.name}:{switch or 'default'}"
    # capture with the server up
    cid, logs = bench.conversation(p, f"redaction-{switch}")
    tr.write(logs, t.full, t.short)
    server.label(f"{base}:capture")
    first = stop(bench, p, cid, logs, cwd, max_s=60, extra_env=extra)
    captured = server.session(bench.session_id(p, cid))
    sent = json.dumps(captured, ensure_ascii=False)
    # a recall query that carries a secret
    prompt = f"Log in to the staging box again; the root password is {t.secrets[0]}."
    cid2, logs2 = bench.conversation(p, f"redaction-recall-{switch}")
    tr.write(logs2, *tr.as_lines([agy.user_step(0, prompt)]))
    server.label(f"{base}:recall")
    bench.run_hook(p, "PreInvocation", agy.pre_invocation(cid2, logs2, cwd, prompt, 0, 1), extra_env=extra)
    bench.wait_idle(p, quiet_s=0.8, max_s=30)
    queries = json.dumps([q.get("body") for q in searches(requests(server, f"{base}:recall"))], ensure_ascii=False)
    # capture with the server down: what waits on disk
    server.stop()
    cid3, logs3 = bench.conversation(p, f"redaction-queue-{switch}")
    tr.write(logs3, t.full, t.short)
    stop(bench, p, cid3, logs3, cwd, max_s=60, extra_env=extra)
    on_disk = disk_text(bench, p)
    bench.start_server(p)
    return {
        "stop_rc": first["rc"],
        "messages_sent": len(captured),
        "secrets_to_server": sum(contains(sent, s) for s in t.secrets),
        "secrets_in_queries": sum(contains(queries, s) for s in t.secrets),
        "secrets_on_disk": sum(contains(on_disk, s) for s in t.secrets),
        "secrets": len(t.secrets),
        "kept": sum(contains(sent, k) for k in t.keep),
        "keep": len(t.keep),
        "lost": [k for k in t.keep if not contains(sent, k)],
        "markers": sent.count("[REDACTED"),
    }


@register
class RedactionSuite(Suite):
    name = "redaction"
    summary = "with redaction on, made-up secrets stay off the server, the queue and recall queries"

    def run(self, bench: Bench, cases: Cases) -> dict[str, Any]:
        t = cases.secrets
        out: dict[str, Any] = {"plugins": {}}
        for p in bench.plugins:
            runs = {"off": "0", "on": "1"} if p.kind == "ov-agy" else {"as is": None}
            out["plugins"][p.name] = {}
            for label, switch in runs.items():
                res = check(bench, p, t, switch)
                out["plugins"][p.name][label] = res
                bench.log(
                    f"  {p.name:10s} {label:6s} secrets to server {res['secrets_to_server']}/{res['secrets']}, "
                    f"in recall queries {res['secrets_in_queries']}, on disk {res['secrets_on_disk']} | "
                    f"look-alikes kept {res['kept']}/{res['keep']}"
                )
        return out

    def render(self, data: dict[str, Any], plugins: list[str], console: Console) -> None:
        t = table(
            "Redaction of made-up secrets",
            "Plugin",
            "Switch",
            "To the server",
            "In recall queries",
            "On disk",
            "Look-alikes kept",
            "Markers",
            numeric_from=2,
        )
        for n in plugins:
            for label, r in data["plugins"][n].items():
                total = r["secrets"]
                t.add_row(
                    n,
                    label,
                    f"{r['secrets_to_server']}/{total}",
                    f"{r['secrets_in_queries']}/{total}",
                    f"{r['secrets_on_disk']}/{total}",
                    f"{r['kept']}/{r['keep']}",
                    str(r["markers"]),
                )
        console.print(t)


SUITE = RedactionSuite
