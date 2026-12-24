"""The harness end to end, with a fake plugin whose hooks are a small Python script."""

import io
import json
from collections.abc import Iterator
from pathlib import Path

import httpx
import psutil
import pytest
from rich.console import Console

from ov_bench import agy, plugins
from ov_bench import cases as case_mod
from ov_bench.harness import Bench, Options
from ov_bench.mock.control import RecordingServer
from ov_bench.paths import Paths
from ov_bench.suites.guard import CASES, GuardSuite


def make_bench(tmp_path: Path, root: Path, options: Options | None = None) -> Bench:
    plugin = plugins.load_ov_agy("fake", root, "test")
    log = io.StringIO()
    return Bench(Paths(tmp_path / "work", tmp_path), [plugin], options or Options(), "t1", Console(file=log))


@pytest.fixture
def bench(tmp_path: Path, fake_plugin_root: Path) -> Iterator[Bench]:
    b = make_bench(tmp_path, fake_plugin_root)
    b.start()
    try:
        yield b
    finally:
        b.close()


def test_guard_suite_end_to_end(bench: Bench) -> None:
    data = GuardSuite().run(bench, case_mod.synthetic(bench.workspace))
    summary = data["summary"]["fake"]
    should_deny = sum(deny for *_, deny in CASES)
    assert summary["denied"] == should_deny == summary["should_deny"]
    assert summary["wrong"] == []
    assert summary["hook_runs"] < len(CASES)  # the matcher leaves out run_command and the rest
    shell = next(r for r in data["rows"] if r["tool"] == "run_command")
    assert shell["fake"] == {"called": False, "decision": "(not run)", "ok": True}
    buf = io.StringIO()
    GuardSuite().render(data, ["fake"], Console(file=buf, width=200, color_system=None))
    assert f"denied {should_deny} of {should_deny} viking:// calls" in buf.getvalue()


def test_hooks_run_in_a_sandbox(bench: Bench) -> None:
    p = bench.plugins[0]
    r = bench.run_hook(p, "PreInvocation", {"hookEventName": "PreInvocation"})
    env = json.loads(r.stdout)
    assert env["HOME"] == str(bench.home(p))
    assert env["PLUGIN_ROOT"] == str(p.root)
    assert env["PLUGIN_DATA"] == str(bench.data(p))
    assert env["OPENVIKING_REDACT_SECRETS"] is None
    conf = json.loads((bench.home(p) / ".openviking" / "ovcli.conf").read_text(encoding="utf-8"))
    assert conf["url"] == bench.server(p).url
    assert (bench.home(p) / ".openviking" / "ovcli.conf").stat().st_mode & 0o077 == 0


def test_redact_option_turns_the_switch_on(tmp_path: Path, fake_plugin_root: Path) -> None:
    b = make_bench(tmp_path, fake_plugin_root, Options(redact=True))
    p = b.plugins[0]
    env = json.loads(b.run_hook(p, "PreInvocation", {}).stdout)
    assert env["OPENVIKING_REDACT_SECRETS"] == "1"


def test_each_plugin_can_have_settings_of_its_own(tmp_path: Path, fake_plugin_root: Path) -> None:
    options = Options(env={"fake": {"OPENVIKING_REDACT_SECRETS": "1"}, "other": {"OPENVIKING_REDACT_SECRETS": "0"}})
    b = make_bench(tmp_path, fake_plugin_root, options)
    p = b.plugins[0]
    assert json.loads(b.run_hook(p, "PreInvocation", {}).stdout)["OPENVIKING_REDACT_SECRETS"] == "1"
    p.name = "third"
    assert json.loads(b.run_hook(p, "PreInvocation", {}).stdout)["OPENVIKING_REDACT_SECRETS"] is None


def test_hook_timeout(bench: Bench) -> None:
    p = bench.plugins[0]
    r = bench.run_hook(p, "Stop", {})
    assert r.timed_out
    assert r.rc is None
    assert r.ms < 5000
    missing = bench.run_hook(p, "PostInvocation", {})
    assert missing.skipped
    assert missing.rc is None


def test_injected_text_and_session_ids(bench: Bench) -> None:
    p = bench.plugins[0]
    cid, logs = bench.conversation(p, "case")
    assert logs.is_dir()
    assert logs.parts[-3:] == (cid, ".system_generated", "logs")
    r = bench.run_hook(p, "SessionStart", agy.session_start(cid, logs, str(bench.workspace), "hi"))
    assert agy.blocks(r.injected()) == [("openviking-context", "start")]
    assert bench.session_id(p, cid) == f"agy-{cid}"


def test_reset_plugin_wipes_state_and_server(bench: Bench) -> None:
    p = bench.plugins[0]
    server = bench.server(p)
    (bench.data(p) / "queue.jsonl").write_text("x\n", encoding="utf-8")
    httpx.post(f"{server.url}/api/v1/sessions/agy-x/messages", json={"role": "user", "content": "hi"})
    server.mode("mock")
    server.mock(memories=5)
    assert server.session("agy-x")
    bench.reset_plugin(p)
    assert not (bench.data(p) / "queue.jsonl").exists()
    assert server.messages() == {}
    assert server.ctl("mock", {})["memories"] == 0
    assert (bench.home(p) / ".openviking" / "ovcli.conf").exists()


def test_workers_skips_a_process_that_ends_while_it_looks(bench: Bench, monkeypatch: pytest.MonkeyPatch) -> None:
    p = bench.plugins[0]

    class Process:
        def __init__(self, pid: int, cmdline: list[str] | Exception) -> None:
            self.pid, self._cmdline = pid, cmdline

        def cmdline(self) -> list[str]:
            if isinstance(self._cmdline, Exception):
                raise self._cmdline
            return self._cmdline

    # psutil raises SystemError on macOS when a process ends while it reads the command line.
    listed = [
        Process(1, SystemError("returned a result with an exception set")),
        Process(2, psutil.NoSuchProcess(2)),
        Process(3, psutil.AccessDenied(3)),
        Process(4, [p.worker_pattern, "worker"]),
        Process(5, ["other"]),
    ]
    monkeypatch.setattr(psutil, "process_iter", lambda: iter(listed))
    assert bench.workers(p) == [4]


def test_wait_idle_returns_once_quiet(bench: Bench) -> None:
    waited = bench.wait_idle(bench.plugins[0], quiet_s=0.3, max_s=5)
    assert waited is not None
    assert waited < 2


def test_settle_waits_for_a_request_whose_client_gave_up(tmp_path: Path) -> None:
    server = RecordingServer(tmp_path / "s.jsonl").start()
    try:
        server.mock(search_latency="1500")
        with pytest.raises(httpx.TimeoutException):
            httpx.post(f"{server.url}/api/v1/search/search", json={"query": "slow"}, timeout=0.1)
        assert not server.settle(max_s=0.2)
        assert server.entries() == []
        assert server.settle(max_s=5)
        assert len(server.entries()) == 1
    finally:
        server.close()


def test_recording_server_keeps_its_port(tmp_path: Path) -> None:
    server = RecordingServer(tmp_path / "s.jsonl").start()
    try:
        port = server.port
        server.label("before")
        httpx.get(f"{server.url}/health")
        server.stop()
        assert not server.running
        server.start()
        assert server.port == port
        server.label("after")
        httpx.get(f"{server.url}/health")
        assert [e["label"] for e in server.entries()] == ["before", "after"]
        assert len(server.entries(label="after")) == 1
        start = server.position()
        httpx.get(f"{server.url}/health")
        assert len(server.entries(start=start)) == 1
        assert len(server.entries()) == 3
        assert len(server.entries(prefix="bef")) == 1
    finally:
        server.close()
