"""This checkout's ov-agy, built and run through the guard, capture and redaction suites.

Slow: the first run builds ov-agy in release mode. Run with `pytest -m integration`.
"""

import io
import shutil
import uuid
from collections.abc import Iterator

import pytest
from rich.console import Console

from ov_bench import cases as case_mod
from ov_bench import plugins
from ov_bench.harness import Bench, Options
from ov_bench.paths import Paths, default_work
from ov_bench.suites.capture import CaptureSuite
from ov_bench.suites.guard import GuardSuite
from ov_bench.suites.redaction import RedactionSuite

# One worker runs them all, so the module's build and bench are shared.
pytestmark = [pytest.mark.integration, pytest.mark.xdist_group("ov-agy-build")]


@pytest.fixture(scope="module")
def bench() -> Iterator[Bench]:
    if shutil.which("cargo") is None:
        pytest.skip("needs cargo")
    paths = Paths(default_work())  # builds are reused between runs
    head = plugins.build("head", "worktree", paths)
    b = Bench(paths, [head], Options(), f"pytest-{uuid.uuid4().hex[:8]}", Console(file=io.StringIO()))
    b.start()
    try:
        yield b
    finally:
        b.close()
        shutil.rmtree(b.run_dir, ignore_errors=True)


@pytest.fixture(scope="module")
def cases(bench: Bench) -> case_mod.Cases:
    return case_mod.synthetic(bench.workspace)


def test_guard(bench: Bench, cases: case_mod.Cases) -> None:
    bench.reset_plugin(bench.plugins[0])
    summary = GuardSuite().run(bench, cases)["summary"]["head"]
    assert summary["wrong"] == []
    assert summary["denied"] == summary["should_deny"]


def test_capture(bench: Bench, cases: case_mod.Cases) -> None:
    bench.reset_plugin(bench.plugins[0])
    data = CaptureSuite().run(bench, cases)
    for row in data["transcripts"]:
        r = row["head"]
        assert r["bulk"]["messages"] > 0, row["id"]
        assert r["bulk_server"]["rejected"] == [], row["id"]
        assert r["turns_server"]["rejected"] == [], row["id"]
        assert r["repeat_added"] == 0, row["id"]
        assert r["bulk_equals_turns"], row["id"]
        assert r["turns"]["duplicate_turn_role"] == {}, row["id"]
        assert r["bulk"]["with_created_at"] == r["bulk"]["messages"], row["id"]


def test_redaction(bench: Bench, cases: case_mod.Cases) -> None:
    data = RedactionSuite().run(bench, cases)["plugins"]["head"]
    off, on = data["off"], data["on"]
    total = off["secrets"]
    assert off["secrets_to_server"] == total  # off by default: nothing is scrubbed
    assert off["markers"] == 0
    assert off["lost"] == []
    assert on["secrets_to_server"] == 0
    assert on["secrets_in_queries"] == 0
    assert on["secrets_on_disk"] == 0
    assert on["lost"] == []
    assert on["messages_sent"] == off["messages_sent"]
