"""Live mode without the real agy: the host changes and their undo, the dispatcher, the session
driver against a fake agy (tests/fake_agy.py), and the analysis of a finished run."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

import pytest
from rich.console import Console

from ov_bench.harness import DUMMY_KEY
from ov_bench.live import host as h
from ov_bench.live import plan
from ov_bench.live.session import AccountStop, Session, TurnFailed
from ov_bench.plugins import Plugin

FAKE_AGY = Path(__file__).with_name("fake_agy.py")
HOOKS = {
    "orca-status": {"PreToolUse": [{"matcher": "*", "hooks": [{"type": "command", "command": "orca"}]}]},
    "tokensave": {
        "enabled": True,
        "PreToolUse": [{"matcher": "grep", "hooks": [{"type": "command", "command": "ts"}]}],
    },
}


# ---- fixtures ---------------------------------------------------------------------------------
def _script(path: Path, body: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("#!/bin/sh\n" + body, encoding="utf-8")
    path.chmod(0o755)


def _plugin_root(root: Path, says: str) -> Path:
    """A plugin folder whose `scripts/ov-agy` logs who ran it, with which root and data folder."""
    _script(
        root / "scripts" / "ov-agy",
        f'mkdir -p "$OV_TEST_LOGS"\necho "{says}|${{PLUGIN_ROOT:-}}|${{OPENVIKING_PLUGIN_DATA:-}}|$*" >> '
        '"$OV_TEST_LOGS/calls.log"\n',
    )
    (root / ".antigravity-plugin").mkdir(parents=True, exist_ok=True)
    (root / ".antigravity-plugin" / "plugin.json").write_text(json.dumps({"name": "openviking"}), encoding="utf-8")
    hooks = {
        "openviking": {
            "SessionStart": [{"type": "command", "command": "sh ./scripts/ov-agy hook session-start"}],
            "PostInvocation": [{"type": "command", "command": "sh ./scripts/ov-agy hook post-invocation"}],
        }
    }
    (root / "hooks.json").write_text(json.dumps(hooks), encoding="utf-8")
    (root / "skills").mkdir(exist_ok=True)
    (root / "skills" / "SKILL.md").write_text("a skill", encoding="utf-8")
    return root


def _official_root(root: Path) -> Path:
    host = root / "hosts" / "antigravity"
    host.mkdir(parents=True)
    (host / "plugin.json").write_text(json.dumps({"name": "openviking-memory"}), encoding="utf-8")
    command = "sh __OPENVIKING_PLUGIN_ROOT__/hook.sh __OPENVIKING_CLIENT_ID__"
    hooks = {"hooks": {"SessionStart": [{"hooks": [{"type": "command", "command": command}]}]}}
    (host / "hooks.json").write_text(json.dumps(hooks), encoding="utf-8")
    _script(
        root / "hook.sh",
        'mkdir -p "$OV_TEST_LOGS"\necho "official|$OPENVIKING_HOOK_STATE_DIR|$1" >> "$OV_TEST_LOGS/calls.log"\n',
    )
    (root / "servers").mkdir()
    (root / "servers" / "mcp-proxy.mjs").write_text("// not run\n", encoding="utf-8")
    return root


@pytest.fixture
def machine(tmp_path: Path) -> h.HostPaths:
    """agy's folders on a made-up machine: the dev install's link, hooks.json and config.json."""
    installed = _plugin_root(tmp_path / "installed", "installed")
    paths = h.HostPaths(tmp_path / "bin" / "agy", tmp_path / "gemini" / "config", tmp_path / "gemini" / "cli")
    _script(paths.agy, f'exec "{sys.executable}" -I "{FAKE_AGY}" "$@"\n')
    paths.plugins.mkdir(parents=True)
    (paths.plugins / h.OURS).symlink_to(installed)
    paths.hooks.write_text(json.dumps(HOOKS, indent=4), encoding="utf-8")
    paths.config_json.write_text(json.dumps({"plugins": {"openviking": True}}), encoding="utf-8")
    paths.logs.mkdir(parents=True)
    return paths


def _host(paths: h.HostPaths, tmp_path: Path) -> h.Host:
    return h.Host(paths, tmp_path / "run" / "host-backup", tmp_path / "work")


def _state(paths: h.HostPaths) -> tuple[str, bytes, bytes, bool]:
    official = paths.plugins / h.OFFICIAL
    return (
        os.readlink(paths.plugins / h.OURS),
        paths.hooks.read_bytes(),
        paths.config_json.read_bytes(),
        official.exists() or official.is_symlink(),
    )


# ---- host: changes and their undo -----------------------------------------------------------------
def test_prepare_swap_and_restore_put_everything_back(machine: h.HostPaths, tmp_path: Path) -> None:
    before = _state(machine)
    (tmp_path / "work").mkdir()
    host = _host(machine, tmp_path)
    host.prepare(["orca-status"])
    assert json.loads(machine.hooks.read_text())["orca-status"]["enabled"] is False
    assert json.loads(machine.hooks.read_text())["tokensave"]["enabled"] is True
    assert host.marker.exists()
    assert host.installed() == (tmp_path / "installed").resolve()
    host.use_official(tmp_path / "official", tmp_path / "stand-in")
    assert os.readlink(machine.plugins / h.OURS) == str(tmp_path / "stand-in")
    assert os.readlink(machine.plugins / h.OFFICIAL) == str(tmp_path / "official")
    host.use_ours(tmp_path / "router")
    assert not (machine.plugins / h.OFFICIAL).is_symlink()
    (machine.plugin_data / h.OFFICIAL).mkdir(parents=True)  # what agy makes for a plugin it ran
    assert host.restore() == []
    assert _state(machine) == before
    assert not (machine.plugin_data / h.OFFICIAL).exists()
    assert not host.marker.exists()


@pytest.mark.parametrize("problem", ["marker", "not-a-link", "official", "unknown-hook", "no-agy"])
def test_check_refuses_a_machine_it_cannot_restore(machine: h.HostPaths, tmp_path: Path, problem: str) -> None:
    (tmp_path / "work").mkdir()
    hooks = ["orca-status"]
    if problem == "marker":
        (tmp_path / "work" / h.ACTIVE).write_text("{}")
    elif problem == "not-a-link":
        (machine.plugins / h.OURS).unlink()
        (machine.plugins / h.OURS).mkdir()
    elif problem == "official":
        (machine.plugins / h.OFFICIAL).mkdir()
    elif problem == "unknown-hook":
        hooks = ["orca-statuz"]
    else:
        machine.agy.unlink()
    with pytest.raises(h.HostError):
        _host(machine, tmp_path).check(hooks)


def test_a_killed_run_is_restored_from_its_marker(machine: h.HostPaths, tmp_path: Path) -> None:
    before = _state(machine)
    (tmp_path / "work").mkdir()
    host = _host(machine, tmp_path)
    host.prepare(["orca-status"])
    host.use_official(tmp_path / "official", tmp_path / "stand-in")
    del host  # the process died here
    resumed = h.Host.resume(machine, tmp_path / "work")
    assert resumed.restore() == []
    assert _state(machine) == before
    with pytest.raises(h.HostError):
        h.Host.resume(machine, tmp_path / "work")


def test_hooks_rewritten_by_someone_else_keep_their_edits(machine: h.HostPaths, tmp_path: Path) -> None:
    (tmp_path / "work").mkdir()
    host = _host(machine, tmp_path)
    host.prepare(["orca-status"])
    hooks = json.loads(machine.hooks.read_text())
    hooks["new-hook"] = {"enabled": True}
    machine.hooks.write_text(json.dumps(hooks), encoding="utf-8")
    problems = host.restore()
    assert len(problems) == 1
    assert "only the enabled flags" in problems[0]
    after = json.loads(machine.hooks.read_text())
    assert "enabled" not in after["orca-status"]  # it had no flag before the run
    assert after["new-hook"] == {"enabled": True}
    assert not host.marker.exists()  # nothing is left to undo


def test_the_marker_stays_while_a_change_is_still_in_place(machine: h.HostPaths, tmp_path: Path) -> None:
    (tmp_path / "work").mkdir()
    host = _host(machine, tmp_path)
    host.prepare([])
    (machine.plugins / h.OURS).unlink()
    (machine.plugins / h.OURS).mkdir()  # someone put a folder where the link was
    problems = host.restore()
    assert problems
    assert "no longer a symlink" in problems[0]
    assert host.marker.exists()


def test_a_changed_config_json_is_reported_not_reverted(machine: h.HostPaths, tmp_path: Path) -> None:
    (tmp_path / "work").mkdir()
    host = _host(machine, tmp_path)
    host.prepare([])
    machine.config_json.write_text("{}", encoding="utf-8")
    problems = host.restore()
    assert len(problems) == 1
    assert "config.json changed" in problems[0]
    assert machine.config_json.read_text() == "{}"
    assert not host.marker.exists()


def test_account_errors_count_recent_logs_and_error_lines_only(tmp_path: Path) -> None:
    now = time.time()

    def name(age_h: float) -> str:
        return "cli-" + time.strftime("%Y%m%d_%H%M%S", time.localtime(now - age_h * 3600)) + ".log"

    (tmp_path / name(48)).write_text("E1201 10:00:00.000000 1 a.go:1] code 403 PERMISSION_DENIED\n")
    (tmp_path / name(1)).write_text(
        "I1214 10:00:00.000000 1 a.go:1] user wrote: code 429\n"
        "E1214 10:00:01.000000 1 a.go:2] stream failed: code 429 RESOURCE_EXHAUSTED quota\n"
        "W1214 10:00:02.000000 1 a.go:3] ok\n"
    )
    found = h.account_errors(tmp_path, now=now)
    assert found == [f"{name(1)} 1214 10:00:01.000000"]


def test_a_later_clean_session_clears_old_account_errors(tmp_path: Path) -> None:
    now = time.time()

    def log(age_h: float, *lines: str) -> str:
        name = "cli-" + time.strftime("%Y%m%d_%H%M%S", time.localtime(now - age_h * 3600)) + ".log"
        (tmp_path / name).write_text("".join(line + "\n" for line in lines))
        return name

    def at(age_h: float) -> str:
        return time.strftime("%m%d %H:%M:%S", time.localtime(now - age_h * 3600)) + ".000001"

    request = "I{} 1 http_helpers.go:1] URL: https://x.googleapis.com/v1internal:streamGenerateContent Trace: 0x1"
    tos = "transport error (PermissionDenied, HTTP 403): disabled for violation of Terms of Service."
    blocked = log(6, f"E{at(6)} 1 errorreport.go:287] {tos}")
    assert h.account_errors(tmp_path, now=now) == [f"{blocked} {at(6)}"]
    # every start logs this in some regions, and the requests after it work
    region = "PERMISSION_DENIED (code 403): Your location is not eligible for this service"
    log(5, f"W{at(5)} 1 aicode_fallback.go:117] AICode request for fetch_config failed ({region})")
    assert h.account_errors(tmp_path, now=now) == [f"{blocked} {at(6)}"]
    log(4, request.format(at(4)), request.format(at(3.9)))  # the account works again
    assert h.account_errors(tmp_path, now=now) == []
    quota = log(2, f"E{at(2)} 1 session.go:306] stream failed: ResourceExhausted (HTTP 429): quota")
    assert h.account_errors(tmp_path, now=now) == [f"{quota} {at(2)}"]


def test_snapshot_changes_name_new_and_changed_files(tmp_path: Path) -> None:
    (tmp_path / "a").write_text("1")
    before = h.snapshot([tmp_path, tmp_path / "missing"])
    (tmp_path / "a").write_text("22")
    (tmp_path / "sub").mkdir()
    (tmp_path / "sub" / "b").write_text("new")
    assert h.changes(before, h.snapshot([tmp_path])) == [f"changed {tmp_path / 'a'}", f"new {tmp_path / 'sub' / 'b'}"]


# ---- the dispatcher -------------------------------------------------------------------------
def _hook(folder: Path, env: dict[str, str]) -> subprocess.CompletedProcess[str]:
    """Run a hook the way agy does: `sh -c` from the plugin folder, with PLUGIN_ROOT set to it."""
    full = {"PATH": os.environ["PATH"], "PLUGIN_ROOT": str(folder), **env}
    return subprocess.run(
        ["sh", "-c", "sh ./scripts/ov-agy hook stop"], cwd=folder, env=full, capture_output=True, text=True, check=False
    )


def _calls(logs: Path) -> list[str]:
    path = logs / "calls.log"
    return path.read_text().splitlines() if path.exists() else []


def test_the_dispatcher_runs_the_build_under_test_only_in_live_sessions(tmp_path: Path) -> None:
    installed = _plugin_root(tmp_path / "installed", "installed")
    variant = Plugin("head", "ov-agy", _plugin_root(tmp_path / "head", "head"), "worktree")
    routed = plan.router(variant, tmp_path / "run", installed)
    logs = tmp_path / "logs"
    assert json.loads((routed / "hooks.json").read_text()) == json.loads((variant.root / "hooks.json").read_text())
    assert (routed / "skills" / "SKILL.md").read_text() == "a skill"
    assert not (routed / "target").exists()

    # another agy session, open before the run: the installed plugin, as if nothing had changed
    assert _hook(routed, {"OV_TEST_LOGS": str(logs)}).returncode == 0
    # a session the run started for `head`: its build, its data folder, whatever agy set
    live = {"OV_TEST_LOGS": str(logs), "OV_BENCH_LIVE": "1", "OV_BENCH_ROOT": str(variant.root)}
    live |= {"OV_BENCH_PLUGIN_DATA": str(tmp_path / "data"), "OPENVIKING_PLUGIN_DATA": "/real/plugin_data"}
    assert _hook(routed, live).returncode == 0
    # a session the run started for the official plugin: nothing at all
    official = {"OV_TEST_LOGS": str(logs), "OV_BENCH_LIVE": "1", "OV_BENCH_OFFICIAL": "1"}
    done = _hook(routed, official)
    assert (done.returncode, done.stdout) == (0, "")
    assert _calls(logs) == [
        f"installed|{installed}||hook stop",
        f"head|{variant.root}|{tmp_path / 'data'}|hook stop",
    ]


def test_the_stand_in_has_no_hooks_but_keeps_open_sessions_working(tmp_path: Path) -> None:
    installed = _plugin_root(tmp_path / "installed", "installed")
    root = plan.stand_in(tmp_path / "run", installed)
    assert sorted(p.name for p in root.iterdir()) == [".antigravity-plugin", "scripts"]
    assert json.loads((root / ".antigravity-plugin" / "plugin.json").read_text())["name"] == "openviking"
    assert _hook(root, {"OV_TEST_LOGS": str(tmp_path / "logs")}).returncode == 0
    assert _calls(tmp_path / "logs") == [f"installed|{installed}||hook stop"]


def test_the_official_plugin_acts_only_in_its_own_sessions(tmp_path: Path) -> None:
    p = Plugin("official", "official", _official_root(tmp_path / "upstream"), "official")
    root = plan.official_plugin(p, tmp_path / "run")
    hooks = json.loads((root / "hooks.json").read_text())
    command = hooks["hooks"]["SessionStart"][0]["hooks"][0]["command"]
    assert command == plan.GUARD + f"sh {p.root}/hook.sh antigravity"
    mcp = json.loads((root / "mcp_config.json").read_text())["mcpServers"]["openviking"]
    assert mcp["args"][1].startswith('[ -n "${OV_BENCH_OFFICIAL:-}" ] || exit 1;')
    logs = tmp_path / "logs"
    env = {"PATH": os.environ["PATH"], "OV_TEST_LOGS": str(logs), "OV_BENCH_LIVE": "1"}
    subprocess.run(["sh", "-c", command], env=env, check=True)  # a live session for our plugin
    assert _calls(logs) == []
    env |= {"OV_BENCH_OFFICIAL": "1", "OPENVIKING_HOOK_STATE_DIR": "/s"}
    subprocess.run(["sh", "-c", command], env=env, check=True)
    assert _calls(logs) == ["official|/s|antigravity"]


def test_variant_env_keeps_both_plugins_out_of_the_real_openviking_folder(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("OPENVIKING_URL", "https://real.invalid")
    monkeypatch.setenv("OPENVIKING_API_KEY", "real-key")
    server = type("S", (), {"port": 4321, "url": "http://127.0.0.1:4321"})()
    ours = plan.Variant(Plugin("head", "ov-agy", tmp_path / "root", "worktree"), tmp_path / "head", server, server, {})
    official = plan.Variant(
        Plugin("official", "official", tmp_path / "o", "official"), tmp_path / "o", server, server, {}
    )
    (tmp_path / "head").mkdir()
    (tmp_path / "o").mkdir()
    a, b = ours.env(server, DUMMY_KEY, redact=True), official.env(server, DUMMY_KEY)
    for env, folder in ((a, tmp_path / "head"), (b, tmp_path / "o")):
        assert "OPENVIKING_URL" not in env
        assert "OPENVIKING_API_KEY" not in env
        assert env["OV_BENCH_LIVE"] == "1"
        assert env["AGY_CLI_DISABLE_AUTO_UPDATE"] == "true"
        assert env["OPENVIKING_HOME"].startswith(str(folder))
        conf = json.loads(Path(env["OPENVIKING_CLI_CONFIG_FILE"]).read_text())
        assert conf["url"] == "http://127.0.0.1:4321"
        assert conf["api_key"] == DUMMY_KEY
        assert Path(env["OPENVIKING_CLI_CONFIG_FILE"]).stat().st_mode & 0o077 == 0
    assert a["OV_BENCH_ROOT"] == str(tmp_path / "root")
    assert a["OV_BENCH_PLUGIN_DATA"] == a["OPENVIKING_PLUGIN_DATA"] == str(tmp_path / "head" / "data")
    assert a["OPENVIKING_REDACT_SECRETS"] == "1"
    assert "OV_BENCH_OFFICIAL" not in a
    assert "OV_BENCH_ROOT" not in b
    assert b["OV_BENCH_OFFICIAL"] == "1"
    for key in (
        "OPENVIKING_CONFIG_FILE",
        "OPENVIKING_HOOK_STATE_DIR",
        "OPENVIKING_PENDING_DIR",
        "OPENVIKING_STATE_DIR",
    ):
        assert b[key].startswith(str(tmp_path / "o"))


# ---- the session driver ---------------------------------------------------------------------------
def _session(machine: h.HostPaths, tmp_path: Path, mode: str = "", timeout: float = 30) -> Session:
    env = {**os.environ, "FAKE_AGY": mode, "FAKE_AGY_BRAIN": str(machine.brain)}
    return Session(machine.agy, tmp_path, env, tmp_path / "out", "main", turn_timeout_s=timeout)


def test_a_session_runs_its_turns_in_one_process(machine: h.HostPaths, tmp_path: Path) -> None:
    session = _session(machine, tmp_path, "quote")
    with session:
        first = session.send("one", "Reply with just the word: one.")
        second = session.send("two", "第二个问题")
    assert first.result["result"] == "ok 1"
    assert second.result["result"] == "ok 2"
    assert (first.events, second.events) == (3, 2)  # agy's init event comes with the first turn
    assert session.conversation_id is not None
    assert session.conversation_id.startswith("conv-")
    assert session.exit_code == 0
    sent = [json.loads(line) for line in session.events_path.read_text().splitlines()]
    assert [e["event"] for e in sent] == ["init", "step_update", "result", "step_update", "result"]


@pytest.mark.parametrize(("mode", "error"), [("fatal-log", AccountStop), ("quota-result", AccountStop)])
def test_a_quota_error_stops_the_session_at_once(
    machine: h.HostPaths, tmp_path: Path, mode: str, error: type[Exception]
) -> None:
    session = _session(machine, tmp_path, mode)
    started = time.monotonic()
    with pytest.raises(error), session:
        session.send("one", "hello")
    assert time.monotonic() - started < 20
    assert session._proc is not None
    assert session._proc.poll() is not None  # killed, not left running


def test_an_error_result_fails_the_turn(machine: h.HostPaths, tmp_path: Path) -> None:
    session = _session(machine, tmp_path, "error-result")
    with pytest.raises(TurnFailed, match="the model refused"), session:
        session.send("one", "hello")


def test_a_log_line_is_judged_once_it_is_complete(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    session = Session(Path("/nonexistent"), tmp_path, {}, tmp_path, "s")
    session._proc = type("P", (), {"poll": lambda self: None})()
    monkeypatch.setattr(session, "kill", lambda: None)
    session.log_path.write_text("I1214 10:00:00.000000 1 a.go:1] fine\nE1214 10:00:01.000000 1 a.go:2] request ")
    session._check_logs()
    with session.log_path.open("a") as fh:
        fh.write("failed: code 429\n")
    with pytest.raises(AccountStop, match="10:00:01"):
        session._check_logs()


# ---- a whole run, offline ------------------------------------------------------------------------
def test_a_live_run_with_a_fake_agy_restores_the_machine(
    machine: h.HostPaths, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    logs = tmp_path / "calls"
    monkeypatch.setenv("FAKE_AGY_BRAIN", str(machine.brain))
    monkeypatch.setenv("FAKE_AGY_PLUGINS", str(machine.plugins))
    monkeypatch.setenv("OV_TEST_LOGS", str(logs))
    (tmp_path / "work").mkdir()
    before = _state(machine)
    head = Plugin("head", "ov-agy", _plugin_root(tmp_path / "builds" / "head", "head"), "worktree")
    official = Plugin("official", "official", _official_root(tmp_path / "builds" / "official"), "official")
    host = _host(machine, tmp_path)
    options = plan.LiveOptions(agy=machine.agy, max_launches=6, turn_timeout_s=30, quiet_s=0.05)
    lines: list[str] = []
    runner = plan.LiveRun([head, official], host, tmp_path / "run", options, lines.append)
    try:
        host.prepare(["orca-status"])
        runner.setup()
        runner.run()
    finally:
        runner.close()
        problems = host.restore()
    assert problems == []
    assert _state(machine) == before
    assert runner.stopped is None
    assert runner.launches == 6  # main, restart and switch for each
    calls = _calls(logs)
    assert not [c for c in calls if c.startswith("installed|")]
    ours = [c for c in calls if c.startswith("head|")]
    assert ours
    assert {c.split("|")[1] for c in ours} == {str(head.root)}
    assert {c.split("|")[2] for c in ours} == {str(tmp_path / "run" / "live" / "head" / "data")}
    theirs = [c for c in calls if c.startswith("official|")]
    assert len(theirs) == 3  # SessionStart of its three sessions, and nothing in ours
    data: dict[str, Any] = runner.result()
    assert [(s["plugin"], s["session"]) for s in data["sessions"]] == [
        ("head", "main"), ("official", "main"), ("official", "restart"), ("head", "restart"),
        ("head", "switch"), ("official", "switch"),
    ]  # fmt: skip
    assert len(data["sessions"][0]["turns"]) == len(plan.main_steps(plan.secrets()))
    assert (tmp_path / "run" / "live" / "head" / "main.transcript.jsonl").is_file()
    facts = data["plugins"]["head"]
    assert facts["session_start"]["injected"][0]["memories"] == 1
    assert facts["calls"] == {"read_file": 9}
    console = Console(record=True, width=240)
    plan.LiveSuite().render(json.loads(json.dumps(data)), ["head", "official"], console)
    assert "Recall in the real agy" in console.export_text()


def test_a_run_stops_at_the_launch_cap(machine: h.HostPaths, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("FAKE_AGY_BRAIN", str(machine.brain))
    (tmp_path / "work").mkdir()
    head = Plugin("head", "ov-agy", _plugin_root(tmp_path / "builds" / "head", "head"), "worktree")
    host = _host(machine, tmp_path)
    options = plan.LiveOptions(agy=machine.agy, max_launches=1, turn_timeout_s=30, quiet_s=0.05)
    runner = plan.LiveRun([head], host, tmp_path / "run", options, lambda _: None)
    try:
        host.prepare([])
        runner.setup()
        runner.run()
    finally:
        runner.close()
        assert host.restore() == []
    assert runner.launches == 1
    assert runner.stopped == "--max-launches 1 reached"


# ---- reading a finished run --------------------------------------------------------------------
def test_transcript_facts_tie_blocks_and_calls_to_their_turn() -> None:
    steps: list[dict[str, Any]] = [
        {"step_index": 0, "type": "SYSTEM_MESSAGE", "content": '<openviking-context source="start"><memory x/>'},
        {"step_index": 1, "type": "USER_INPUT", "source": "USER_EXPLICIT", "content": "long"},
        {"step_index": 2, "type": "SYSTEM_MESSAGE", "content": "<openviking-recall><memory a/><memory b/>"},
        {
            "step_index": 3,
            "type": "PLANNER_RESPONSE",
            "tool_calls": [
                {"name": "read_file", "args": {"Path": "viking://user/x.md"}},
                {"name": "run_command", "args": {"CommandLine": "ls"}},
            ],
        },
        {
            "step_index": 4,
            "type": "GENERIC",
            "status": "ERROR",
            "content": "tool call denied by pre-tool hook: use MCP",
        },
        {"step_index": 5, "type": "GENERIC", "status": "DONE", "content": "a b"},
        {"step_index": 6, "type": "USER_INPUT", "source": "USER_EXPLICIT", "content": "/compact"},
        {"step_index": 7, "type": "CHECKPOINT", "content": "summary"},
    ]
    facts = plan.transcript_facts(steps, ["long", "compact"])
    assert [(b["turn"], b["memories"], b["source"]) for b in facts["injected"]] == [
        ("start", 1, "start"), ("long", 2, ""),
    ]  # fmt: skip
    assert [(c["tool"], c["viking"], c["denied"], c["status"]) for c in facts["calls"]] == [
        ("read_file", True, True, "ERROR"), ("run_command", False, False, "DONE"),
    ]  # fmt: skip
    assert facts["checkpoints"] == ["compact"]


def test_logged_messages_read_single_and_batch_posts() -> None:
    rows = [
        {"method": "POST", "status": 200, "path": "/api/v1/sessions/agy-c1/messages", "label": "main:long",
         "body": {"role": "user", "content": "one"}},
        {"method": "POST", "status": 200, "path": "/api/v1/sessions/agy-c1/messages/batch", "label": "main:back",
         "body": {"messages": [{"role": "user", "content": "two"}, {"role": "assistant", "content": "ok"}]}},
        {"method": "POST", "status": 503, "path": "/api/v1/sessions/agy-c1/messages", "body": {"content": "lost"}},
        {"method": "GET", "status": 200, "path": "/api/v1/sessions/agy-c1/messages", "body": None},
    ]  # fmt: skip
    got = plan.logged_messages(rows)
    assert [(m["content"], m["_label"]) for m in got["agy-c1"]] == [
        ("one", "main:long"), ("two", "main:back"), ("ok", "main:back"),
    ]  # fmt: skip


def test_hook_failures_name_the_hook_without_its_output(tmp_path: Path) -> None:
    log = tmp_path / "a.log"
    log.write_text(
        'E1214 02:00:54.1 1 hooks.go:9] hook "jsonhook__openviking_3_0" failed: JSON hook "x" failed: '
        "signal: killed, stderr: private text\n"
        "I1214 02:00:55.1 1 input.go:1] HandleUserInput called with text: hello\n"
    )
    assert plan.hook_failures(log) == ["openviking: signal: killed"]


def test_secrets_report_counts_what_left_the_machine(tmp_path: Path) -> None:
    s = plan.secrets()
    rows = [
        {"path": "/api/v1/search/search", "body": {"query": f"pw {s.hidden[0]}"}},
        {"path": "/api/v1/sessions/x/messages", "body": {"content": s.hidden[4]}},
    ]
    (tmp_path / "data").mkdir()
    (tmp_path / "data" / "q.jsonl").write_text(s.hidden[1])
    report = plan.secrets_report(rows, [{"content": s.keep[0]}], s, tmp_path / "data")
    assert report == {"to_server": 2, "in_queries": 1, "on_disk": 1, "kept": 1, "of": 6, "of_keep": 5}
