import json
from pathlib import Path

import pytest
from rich.console import Console
from typer.testing import CliRunner

from ov_bench import __version__, cli, report
from ov_bench import transcripts as tr
from tests.test_report import GUARD, meta, record

runner = CliRunner()


@pytest.fixture(autouse=True)
def wide_consoles(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(cli, "out", Console(width=200, color_system=None))
    monkeypatch.setattr(cli, "err", Console(width=200, color_system=None, stderr=True))


@pytest.fixture
def work(tmp_path: Path) -> Path:
    return tmp_path / "work"


def invoke(*args: str) -> tuple[int, str]:
    result = runner.invoke(cli.app, list(args))
    return result.exit_code, result.output


def test_version_and_suites() -> None:
    assert invoke("--version") == (0, f"ov-bench {__version__}\n")
    code, text = invoke("suites")
    assert code == 0
    for name in ("guard", "recall", "perf", "mcp", "capture", "compact", "outage", "switch", "redaction"):
        assert name in text


@pytest.mark.parametrize(
    ("args", "message"),
    [
        (["run", "nosuch"], "unknown suite nosuch"),
        (["run", "guard", "guard"], "named twice"),
        (["run", "--upstream", "https://ov.example.test"], "go together"),
        (["run", "--tag", "latest"], "cannot be 'latest'"),
        (["run", "--tag", "../escape"], "may hold letters"),
    ],
)
def test_run_rejects_bad_arguments(work: Path, args: list[str], message: str) -> None:
    code, text = invoke(*args, "--work", str(work))
    assert code == 2
    assert message in text
    assert not (work / "runs").exists()


def test_live_needs_the_account_risk_accepted_before_anything_else(work: Path) -> None:
    # Only the refusal is tested here: past it, `live` changes the real agy configuration.
    code, text = invoke("live", "-p", "head=worktree", "--work", str(work))
    assert code == 2
    assert "--accept-account-risk" in text
    assert not work.exists()


def test_live_restore_without_an_unrestored_run(work: Path) -> None:
    work.mkdir(parents=True)
    code, text = invoke("live-restore", "--work", str(work))
    assert code == 2
    assert "no unrestored live run" in text


def test_clean_keeps_the_backups_of_an_unrestored_live_run(work: Path) -> None:
    work.mkdir(parents=True)
    (work / "live-active.json").write_text("{}", encoding="utf-8")
    code, text = invoke("clean", "--all", "--yes", "--work", str(work))
    assert code == 2
    assert "live-restore" in text
    assert (work / "live-active.json").exists()


def test_run_refuses_an_existing_tag(work: Path) -> None:
    report.save_meta(work / "runs" / "r1", meta())
    code, text = invoke("run", "--tag", "r1", "--work", str(work))
    assert code == 2
    assert "exists" in text


def test_report_and_runs(work: Path) -> None:
    code, text = invoke("report", "--work", str(work))
    assert code == 2
    assert "no run 'latest'" in text
    run_dir = work / "runs" / "r1"
    report.save_meta(run_dir, meta())
    report.save_record(run_dir, record(data=GUARD))
    report.link_latest(work / "runs", "r1")
    code, text = invoke("report", "--work", str(work))
    assert code == 0
    assert "denied 1 of 1 viking:// calls" in text
    code, text = invoke("report", "r1", "--json", "--work", str(work))
    assert code == 0
    parsed = json.loads(text)
    assert parsed["meta"]["tag"] == "r1"
    assert parsed["suites"]["guard"]["data"] == GUARD
    code, text = invoke("report", "--suite", "perf", "--work", str(work))
    assert code == 2
    assert "no suite perf" in text
    code, text = invoke("runs", "--work", str(work))
    assert code == 0
    assert "r1" in text
    assert "head=worktree" in text


def test_transcripts_lists_counts_but_never_text(tmp_path: Path) -> None:
    brain = tmp_path / "brain"
    for cid, seed in (("aaaa1111-x", 1), ("bbbb2222-y", 2)):
        t = tr.with_secrets("s", seed=seed, cwd="/w")
        logs = brain / cid / ".system_generated" / "logs"
        logs.mkdir(parents=True)
        (logs / "transcript_full.jsonl").write_text("".join(t.full), encoding="utf-8")
    cases = tmp_path / "cases.json"
    cases.write_text(json.dumps({"exclude": ["bbbb2222"]}), encoding="utf-8")
    code, text = invoke("transcripts", "--brain", str(brain), "--cases", str(cases))
    assert code == 0
    assert "aaaa1111" in text
    assert "bbbb2222" in text
    assert "excluded" in text
    for value in tr.with_secrets("s", seed=1, cwd="/w").secrets:
        assert value not in text
    assert "staging" not in text


def test_clean(work: Path) -> None:
    report.save_meta(work / "runs" / "r1", meta())
    (work / "builds" / "x").mkdir(parents=True)
    code, text = invoke("clean", "--work", str(work))
    assert code == 2
    assert "choose" in text
    code, _ = invoke("clean", "--runs", "--yes", "--work", str(work))
    assert code == 0
    assert not (work / "runs").exists()
    assert (work / "builds").exists()
    (work / "notes.txt").write_text("mine", encoding="utf-8")
    code, text = invoke("clean", "--all", "--yes", "--work", str(work))
    assert code == 2
    assert "did not make" in text
    assert (work / "notes.txt").exists()
    (work / "notes.txt").unlink()
    code, _ = invoke("clean", "--all", "--yes", "--work", str(work))
    assert code == 0
    assert not work.exists()
