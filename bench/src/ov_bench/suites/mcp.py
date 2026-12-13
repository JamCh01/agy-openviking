"""MCP proxy startup over stdio: initialize, then `notifications/initialized` and `tools/list`.

Two client styles: a plain one, and agy's, which declares the roots capability and answers the
proxy's `roots/list`. With `--upstream` the proxy talks to the real server through the read-only
proxy; otherwise to the mock, once without and once with an MCP session id, since the proxy
handles stateless and stateful servers differently.
"""

from __future__ import annotations

import json
import os
import select
import statistics
import subprocess
import time
from typing import Any

from rich.console import Console

from ov_bench.cases import Cases
from ov_bench.harness import Bench, rotate
from ov_bench.plugins import Plugin
from ov_bench.suites.base import Suite, ms, register, table

PROTOCOL = "2025-06-18"
REPLY_TIMEOUT_S = 30


class Stdio:
    """Newline-delimited JSON-RPC over a child's stdin and stdout."""

    def __init__(self, proc: subprocess.Popen[bytes]) -> None:
        self.proc = proc
        self.rest = b""

    def send(self, msg: dict[str, Any]) -> None:
        assert self.proc.stdin is not None
        self.proc.stdin.write((json.dumps(msg) + "\n").encode())
        self.proc.stdin.flush()

    def read(self, timeout: float) -> dict[str, Any] | None:
        assert self.proc.stdout is not None
        end = time.monotonic() + timeout
        while b"\n" not in self.rest and time.monotonic() < end:
            ready, _, _ = select.select([self.proc.stdout], [], [], 0.2)
            if ready:
                chunk = os.read(self.proc.stdout.fileno(), 65536)
                if not chunk:
                    break
                self.rest += chunk
        if b"\n" not in self.rest:
            return None
        line, _, self.rest = self.rest.partition(b"\n")
        msg: dict[str, Any] = json.loads(line)
        return msg


def command(bench: Bench, p: Plugin) -> tuple[list[str], dict[str, str]]:
    def sub(text: str) -> str:
        return text.replace("${PLUGIN_ROOT}", str(p.root)).replace("${PLUGIN_DATA}", str(bench.data(p)))

    env = bench.env(p)
    env.update({k: sub(v) for k, v in p.mcp_env.items()})
    return [sub(x) for x in p.mcp_command], env


def startup(bench: Bench, p: Plugin, cwd: str, roots: bool, label: str) -> dict[str, Any]:
    cmd, env = command(bench, p)
    bench.server(p).label(label)
    t0 = time.perf_counter()
    proc = subprocess.Popen(
        cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env, cwd=cwd
    )
    io = Stdio(proc)
    caps: dict[str, Any] = {"roots": {"listChanged": True}} if roots else {}
    io.send(
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": PROTOCOL,
                "capabilities": caps,
                "clientInfo": {"name": "ov-bench", "version": "1.5.30"},
            },
        }
    )
    init = io.read(REPLY_TIMEOUT_S) or {}
    t_init = (time.perf_counter() - t0) * 1000
    io.send({"jsonrpc": "2.0", "method": "notifications/initialized"})
    t1 = time.perf_counter()
    io.send({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})
    tools: list[str] | None = None
    roots_asked = False
    error = init.get("error")
    while tools is None:
        msg = io.read(REPLY_TIMEOUT_S)
        if msg is None:
            error = error or f"no tools/list reply in {REPLY_TIMEOUT_S} s"
            break
        if msg.get("method") == "roots/list":
            roots_asked = True
            io.send({"jsonrpc": "2.0", "id": msg["id"], "result": {"roots": [{"uri": f"file://{cwd}", "name": "ws"}]}})
        elif msg.get("id") == 2:
            tools = [t["name"] for t in (msg.get("result") or {}).get("tools", [])]
            error = error or msg.get("error")
    t_list = (time.perf_counter() - t1) * 1000
    t2 = time.perf_counter()
    assert proc.stdin is not None
    proc.stdin.close()
    try:
        proc.wait(10)
    except subprocess.TimeoutExpired:
        proc.kill()
    t_exit = (time.perf_counter() - t2) * 1000
    stderr = proc.stderr.read().decode("utf-8", "replace")[-300:] if proc.stderr else ""
    reqs = [f"{e['method']} {e['path']} {e['status']} {e['how']}" for e in bench.server(p).entries(label)]
    return {
        "initialize_ms": round(t_init, 1),
        "tools_list_ms": round(t_list, 1),
        "exit_ms": round(t_exit, 1),
        "protocol": (init.get("result") or {}).get("protocolVersion"),
        "tool_count": len(tools or []),
        "roots_asked": roots_asked,
        "error": error,
        "requests": reqs,
        "stderr": stderr,
    }


@register
class McpSuite(Suite):
    name = "mcp"
    summary = "MCP proxy startup: initialize and tools/list, plain and with agy's roots exchange"

    def run(self, bench: Bench, cases: Cases) -> dict[str, Any]:
        rounds = bench.options.rounds or 5
        cwd = cases.perf.cwd or str(bench.workspace)
        out: dict[str, Any] = {"rounds": rounds, "servers": {}}
        for kind in ["upstream"] if bench.hybrid else ["stateless", "stateful"]:
            for p in bench.plugins:
                server = bench.server(p)
                if kind == "upstream":
                    server.mode("hybrid")
                else:
                    server.mode("mock")
                    server.mock(mcp_stateful=kind == "stateful")
            runs: dict[str, dict[str, list[dict[str, Any]]]] = {
                p.name: {"plain": [], "roots": []} for p in bench.plugins
            }
            for i in range(rounds):
                for p in rotate(bench.plugins, i):
                    for style in ("plain", "roots"):
                        label = f"{bench.tag}:mcp:{kind}:{p.name}:{style}:{i}"
                        runs[p.name][style].append(startup(bench, p, cwd, style == "roots", label))
            medians = {
                p.name: {
                    style: {
                        key: round(statistics.median(r[key] for r in xs), 1)
                        for key in ("initialize_ms", "tools_list_ms")
                    }
                    for style, xs in runs[p.name].items()
                }
                for p in bench.plugins
            }
            for p in bench.plugins:
                bench.server(p).mode("mock")
                bench.server(p).mock(mcp_stateful=False)
                m = medians[p.name]
                errors = sum(1 for xs in runs[p.name].values() for r in xs if r["error"])
                bench.log(
                    f"  {kind:9s} {p.name:10s} plain: tools/list {m['plain']['tools_list_ms']:7.1f} ms | "
                    f"roots: tools/list {m['roots']['tools_list_ms']:7.1f} ms | errors {errors}"
                )
            out["servers"][kind] = {"runs": runs, "medians": medians}
        return out

    def render(self, data: dict[str, Any], plugins: list[str], console: Console) -> None:
        t = table(
            f"MCP startup, median of {data['rounds']} runs",
            "Server",
            "Client",
            "Step",
            *plugins,
            "Tools / errors",
            numeric_from=3,
        )
        for kind, block in data["servers"].items():
            for style in ("plain", "roots"):
                for step in ("initialize_ms", "tools_list_ms"):
                    cells = [ms(block["medians"][n][style][step]) for n in plugins]
                    extra = ""
                    if step == "tools_list_ms":
                        extra = " ".join(
                            f"{n}: {sorted({r['tool_count'] for r in block['runs'][n][style]})}/"
                            f"{sum(1 for r in block['runs'][n][style] if r['error'])}"
                            for n in plugins
                        )
                    t.add_row(kind, style, step.removesuffix("_ms").replace("_", "/"), *cells, extra)
        console.print(t)


SUITE = McpSuite
