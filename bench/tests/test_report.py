import io
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any

import pytest
from rich.console import Console

from ov_bench import report
from ov_bench.models import PluginInfo, RunMeta, SuiteRecord

T0 = datetime(2026, 1, 5, 9, 0, tzinfo=UTC)
GUARD: dict[str, Any] = {
    "rows": [
        {
            "case": "viking read (CLI)",
            "tool": "read_file",
            "args": {},
            "expect": "deny",
            "head": {"called": True, "decision": "deny", "hint": "use read", "ok": True},
        }
    ],
    "summary": {"head": {"denied": 1, "should_deny": 1, "wrong": [], "hook_runs": 1, "cases": 1}},
}


def meta(tag: str = "r1", created: datetime = T0, suites: list[str] | None = None) -> RunMeta:
    return RunMeta(
        tag=tag,
        created=created,
        tool_version="0.1.0",
        repo_commit="abc",
        plugins=[PluginInfo(name="head", kind="ov-agy", source="worktree", version="0.3.1", root="/p", events=[])],
        suites=suites or ["guard"],
        cases="synthetic",
        python="3.13",
        platform="test",
        load_before=[1.0, 1.0, 1.0],
    )


def record(suite: str = "guard", data: dict[str, Any] | None = None, error: str | None = None) -> SuiteRecord:
    return SuiteRecord(
        suite=suite, started=T0, finished=T0 + timedelta(seconds=3), plugins=["head"], data=data or {}, error=error
    )


def console() -> tuple[Console, io.StringIO]:
    buf = io.StringIO()
    return Console(file=buf, width=200, color_system=None), buf


def test_round_trip_and_latest(tmp_path: Path) -> None:
    runs = tmp_path / "runs"
    report.save_meta(runs / "r1", meta())
    report.save_record(runs / "r1", record(data=GUARD))
    report.link_latest(runs, "r1")
    path = report.resolve(runs)
    assert path == (runs / "r1").resolve()
    assert report.load_meta(path) == meta()
    loaded = report.load_record(path, "guard")
    assert loaded is not None
    assert loaded.data == GUARD
    assert report.load_record(path, "recall") is None
    report.save_meta(runs / "r2", meta("r2"))
    report.link_latest(runs, "r2")
    assert report.resolve(runs).name == "r2"
    with pytest.raises(report.RunNotFound):
        report.resolve(runs, "r3")


def test_schema_version_is_checked(tmp_path: Path) -> None:
    old = meta()
    old.schema_version = 0
    report.save_meta(tmp_path, old)
    with pytest.raises(ValueError, match="schema"):
        report.load_meta(tmp_path)


def test_list_runs_oldest_first(tmp_path: Path) -> None:
    runs = tmp_path / "runs"
    report.save_meta(runs / "b", meta("b", T0))
    report.save_meta(runs / "a", meta("a", T0 + timedelta(hours=1)))
    (runs / "broken").mkdir()
    (runs / "broken" / report.META).write_text("{", encoding="utf-8")
    report.link_latest(runs, "a")
    listed = report.list_runs(runs)
    assert [p.name for p, _ in listed] == ["broken", "b", "a"]
    assert listed[0][1] is None


def test_render_run(tmp_path: Path) -> None:
    report.save_meta(tmp_path, meta(suites=["guard", "recall", "perf"]))
    report.save_record(tmp_path, record(data=GUARD))
    report.save_record(tmp_path, record("perf", error="Traceback: boom"))
    c, buf = console()
    failed = report.render_run(tmp_path, c)
    text = buf.getvalue()
    assert failed == 1
    assert "Run r1" in text
    assert "denied 1 of 1 viking:// calls" in text
    assert "not run" in text  # recall has no record
    assert "Traceback: boom" in text


def test_render_record_survives_bad_data() -> None:
    c, buf = console()
    report.render_record(record(data={"rows": "not rows"}), c)
    report.render_record(record("nosuch"), c)
    text = buf.getvalue()
    assert "cannot print this record" in text
    assert "no suite named 'nosuch'" in text
