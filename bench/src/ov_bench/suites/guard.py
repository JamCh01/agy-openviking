"""PreToolUse: which tool calls each plugin's guard sees (its matcher) and what it answers.

Agents sometimes hand a `viking://` URI to a file tool, which cannot open it. The guard should
deny those calls and name the OpenViking MCP tool to use, and let everything else through.
"""

from __future__ import annotations

import json
from typing import Any

from rich.console import Console

from ov_bench import agy
from ov_bench.cases import Cases
from ov_bench.harness import Bench
from ov_bench.suites.base import Suite, register, table

V = "viking://user/bench/memories/profile.md"
MEM = "viking://user/bench/memories"
# (title, tool, args, should the guard deny it?)
CASES: list[tuple[str, str, dict[str, Any] | None, bool]] = [
    ("viking read (CLI)", "read_file", {"Path": V}, True),
    ("viking read (app)", "view_file", {"AbsolutePath": V}, True),
    ("viking write (CLI)", "write_file", {"Path": f"{MEM}/new.md", "Content": "x"}, True),
    ("viking write (app)", "write_to_file", {"TargetFile": f"{MEM}/new.md", "CodeContent": "x"}, True),
    ("viking edit (CLI)", "edit_file", {"Path": V, "Target": "a", "Replacement": "b"}, True),
    (
        "viking edit (app)",
        "replace_file_content",
        {"TargetFile": V, "TargetContent": "a", "ReplacementContent": "b"},
        True,
    ),
    ("viking list (app)", "list_dir", {"DirectoryPath": MEM}, True),
    ("viking find (app)", "find_by_name", {"SearchDirectory": MEM, "Pattern": "*.md"}, True),
    ("viking grep (app)", "grep_search", {"SearchPath": MEM, "Query": "rust"}, True),
    ("viking in an array", "codebase_search", {"Query": "rust", "TargetDirectories": [MEM]}, True),
    ("viking skill write", "write_file", {"Path": "viking://user/bench/skills/demo/SKILL.md", "Content": "x"}, True),
    ("leading spaces", "read_file", {"Path": "  " + V}, True),
    ("upper-case scheme", "read_file", {"Path": V.replace("viking", "VIKING", 1)}, True),
    ("local file", "read_file", {"Path": "/tmp/bench-notes.md"}, False),
    ("URI in file content", "write_to_file", {"TargetFile": "/tmp/bench-a.md", "CodeContent": "see " + V}, False),
    ("URI in a shell command", "run_command", {"CommandLine": "cat " + V}, False),
    ("web search", "search_web", {"query": "OpenViking"}, False),
    (
        "MCP call (transcript name)",
        "call_mcp_tool",
        {"ServerName": "openviking", "ToolName": "read", "Arguments": {"uri": V}},
        False,
    ),
    (
        "MCP call (step-type name)",
        "mcp_tool",
        {"ServerName": "openviking", "ToolName": "read", "Arguments": {"uri": V}},
        False,
    ),
    ("unparsable stdin", "read_file", None, False),
]


def answer(stdout: str) -> tuple[str, str]:
    """(decision, the line of the reason that names the MCP tool)."""
    if not stdout.strip():
        return "(no output)", ""
    try:
        j = json.loads(stdout)
    except ValueError:
        return "(invalid JSON)", ""
    if not isinstance(j, dict) or not j:
        return "{}", ""
    reason = str(j.get("reason", ""))
    lines = reason.splitlines()
    return str(j.get("decision", "?")), (lines[1] if len(lines) > 1 else reason)


@register
class GuardSuite(Suite):
    name = "guard"
    summary = "viking:// URIs passed to file tools are denied, everything else goes ahead"

    def run(self, bench: Bench, cases: Cases) -> dict[str, Any]:
        rows = []
        cwd = str(bench.workspace)
        for title, tool, args, deny in CASES:
            row: dict[str, Any] = {"case": title, "tool": tool, "args": args, "expect": "deny" if deny else "allow"}
            for p in bench.plugins:
                spec = p.hooks.get("PreToolUse")
                if spec is None or not spec.selects(tool):
                    row[p.name] = {"called": False, "decision": "(not run)", "ok": not deny}
                    continue
                raw = b"{not json" if args is None else json.dumps(agy.pre_tool(tool, args, cwd)).encode()
                r = bench.run_hook(p, "PreToolUse", raw)
                decision, hint = answer(r.stdout)
                row[p.name] = {
                    "called": True,
                    "rc": r.rc,
                    "ms": r.ms,
                    "stdout": r.stdout.strip()[:600],
                    "decision": decision,
                    "hint": hint,
                    "ok": (decision == "deny") == deny,
                    "timed_out": r.timed_out,
                }
            rows.append(row)
            bench.log(f"  {title:28s} " + " | ".join(f"{p.name}: {row[p.name]['decision']}" for p in bench.plugins))
        summary = {}
        should = [r for r in rows if r["expect"] == "deny"]
        for p in bench.plugins:
            summary[p.name] = {
                "denied": sum(r[p.name]["decision"] == "deny" for r in should),
                "should_deny": len(should),
                "wrong": [r["case"] for r in rows if not r[p.name]["ok"]],
                "hook_runs": sum(r[p.name]["called"] for r in rows),
                "cases": len(rows),
            }
        return {"rows": rows, "summary": summary}

    def render(self, data: dict[str, Any], plugins: list[str], console: Console) -> None:
        t = table("Guard: what each plugin answers", "Case", "Expected", *plugins, numeric_from=99)
        for row in data["rows"]:
            cells = []
            for name in plugins:
                cell = row[name]
                text = cell["decision"] + (f" → {cell.get('hint', '')}" if cell.get("hint") else "")
                cells.append(text if cell["ok"] else f"[red]{text}[/]")
            t.add_row(row["case"], row["expect"], *cells)
        console.print(t)
        for name in plugins:
            s = data["summary"][name]
            wrong = ", ".join(s["wrong"]) or "none"
            console.print(
                f"  {name}: denied {s['denied']} of {s['should_deny']} viking:// calls; ran for "
                f"{s['hook_runs']} of {s['cases']} calls; wrong: {wrong}"
            )


SUITE = GuardSuite
