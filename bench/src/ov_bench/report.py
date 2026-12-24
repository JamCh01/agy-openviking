"""Saved runs: where they live, how they are read back, and how they print.

A run folder holds `meta.json` (`RunMeta`) and one `suites/<name>.json` (`SuiteRecord`) per
suite, next to the plugins' homes, data folders and server logs. Those hold copies of what the
plugins sent, so a run folder is as private as the transcripts it replayed.
"""

from __future__ import annotations

import contextlib
import os
from datetime import datetime
from pathlib import Path

from pydantic import ValidationError
from rich.console import Console
from rich.rule import Rule

from ov_bench import suites
from ov_bench.models import SCHEMA_VERSION, RunMeta, SuiteRecord
from ov_bench.suites.base import table

META = "meta.json"
LATEST = "latest"


class RunNotFound(LookupError):
    pass


def record_path(run_dir: Path, suite: str) -> Path:
    return run_dir / "suites" / f"{suite}.json"


def _write(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_text(text, encoding="utf-8")
    tmp.replace(path)


def save_meta(run_dir: Path, meta: RunMeta) -> None:
    _write(run_dir / META, meta.model_dump_json(indent=2))


def save_record(run_dir: Path, record: SuiteRecord) -> None:
    _write(record_path(run_dir, record.suite), record.model_dump_json(indent=2))


def link_latest(runs: Path, tag: str) -> None:
    link = runs / LATEST
    with contextlib.suppress(FileNotFoundError):
        link.unlink()
    os.symlink(tag, link)


def resolve(runs: Path, tag: str = LATEST) -> Path:
    path = runs / tag
    if not (path / META).exists():
        raise RunNotFound(f"no run {tag!r} in {runs}")
    return path.resolve()


def load_meta(run_dir: Path) -> RunMeta:
    meta = RunMeta.model_validate_json((run_dir / META).read_text(encoding="utf-8"))
    if meta.schema_version != SCHEMA_VERSION:
        raise ValueError(
            f"{run_dir} was written with schema {meta.schema_version}; this ov-bench reads {SCHEMA_VERSION}"
        )
    return meta


def load_record(run_dir: Path, suite: str) -> SuiteRecord | None:
    path = record_path(run_dir, suite)
    if not path.exists():
        return None
    return SuiteRecord.model_validate_json(path.read_text(encoding="utf-8"))


def list_runs(runs: Path) -> list[tuple[Path, RunMeta | None]]:
    """Every run folder, oldest first; `None` for one whose meta cannot be read."""
    out: list[tuple[Path, RunMeta | None]] = []
    if not runs.exists():
        return out
    for path in sorted(p for p in runs.iterdir() if p.is_dir() and not p.is_symlink()):
        try:
            out.append((path, load_meta(path)))
        except (OSError, ValueError, ValidationError):
            out.append((path, None))
    out.sort(key=lambda item: item[1].created.timestamp() if item[1] else 0.0)
    return out


def _duration(start: datetime, end: datetime | None) -> str:
    if end is None:
        return "unfinished"
    seconds = int((end - start).total_seconds())
    return f"{seconds // 60} min {seconds % 60:02d} s" if seconds >= 60 else f"{seconds} s"


def render_meta(meta: RunMeta, console: Console) -> None:
    t = table(f"Run {meta.tag}", "Plugin", "Kind", "Version", "Source", numeric_from=99)
    settings = any(p.env for p in meta.plugins)
    if settings:
        t.add_column("Settings", overflow="fold")
    for p in meta.plugins:
        own = [" ".join(f"{k}={v}" for k, v in p.env.items())] if settings else []
        t.add_row(p.name, p.kind, p.version or "-", p.source, *own)
    console.print(t)
    load = " / ".join(f"{x:.1f}" for x in meta.load_before)
    after = " / ".join(f"{x:.1f}" for x in meta.load_after) if meta.load_after else "-"
    server = "the real server through the read-only proxy" if meta.upstream else "the mock"
    console.print(
        f"  started {meta.created:%Y-%m-%d %H:%M}, took {_duration(meta.created, meta.finished)}; "
        f"cases: {meta.cases}; recall against {server}; redaction {'on' if meta.redact else 'off'}; "
        f"load average {load} before, {after} after",
        highlight=False,
    )
    console.print(
        f"  ov-bench {meta.tool_version}, checkout {meta.repo_commit or 'unknown'}, Python {meta.python}, "
        f"{meta.platform}",
        highlight=False,
    )


def render_record(record: SuiteRecord, console: Console) -> None:
    suite = suites.REGISTRY.get(record.suite)
    summary = f": {suite.summary}" if suite else ""
    console.print(Rule(f"{record.suite}{summary}", align="left"))
    if record.error:
        console.print(f"[red]failed[/] after {_duration(record.started, record.finished)}:", highlight=False)
        console.print(record.error, markup=False, highlight=False)
        return
    if suite is None:
        console.print(f"[yellow]no suite named {record.suite!r} in this ov-bench; use --json[/]")
        return
    try:
        suite().render(record.data, record.plugins, console)
    except (KeyError, TypeError, ValueError, IndexError) as exc:
        console.print(f"[yellow]cannot print this record ({type(exc).__name__}: {exc}); use --json[/]")


def render_run(run_dir: Path, console: Console, only: str | None = None) -> int:
    """Print a run; returns how many of its suites failed."""
    meta = load_meta(run_dir)
    render_meta(meta, console)
    failed = 0
    for name in meta.suites:
        if only and name != only:
            continue
        record = load_record(run_dir, name)
        if record is None:
            console.print(Rule(name, align="left"))
            console.print("  [dim]not run[/]")
            continue
        failed += record.error is not None
        render_record(record, console)
    return failed
