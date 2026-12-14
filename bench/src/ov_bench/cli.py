"""ov-bench: replay agy hook payloads against ov-agy builds and the official OpenViking plugin."""

import json
import os
import platform
import re
import shutil
import signal
import subprocess
import traceback
from datetime import UTC, datetime
from pathlib import Path
from typing import Annotated, Any, NoReturn

import typer
from pydantic import ValidationError
from rich.console import Console
from rich.markup import escape

from ov_bench import __version__, report, suites
from ov_bench import cases as case_mod
from ov_bench import plugins as plug
from ov_bench import transcripts as tr
from ov_bench.harness import Bench, Options
from ov_bench.live.host import ACTIVE, Host, HostError, HostPaths, account_errors, changes, snapshot
from ov_bench.live.plan import LiveOptions, LiveRun, LiveSuite
from ov_bench.models import CaseFile, PluginInfo, RunMeta, SuiteRecord
from ov_bench.paths import Paths, default_work
from ov_bench.plugins import Plugin
from ov_bench.suites.base import table

app = typer.Typer(no_args_is_help=True, add_completion=False, rich_markup_mode="markdown")
out = Console()
err = Console(stderr=True)

DEFAULT_PLUGINS = ["head=worktree"]
DEFAULT_BRAIN = Path("~/.gemini/antigravity-cli/brain")
TAG = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.-]*")
WORK_PARTS = {"runs", "builds", "cargo-target", "official", "workspace"}

Work = Annotated[
    Path | None,
    typer.Option(
        "--work",
        show_default=False,
        help="State folder for builds, runs and the official plugin. "
        "Default: `$OV_BENCH_WORK`, else ~/.cache/ov-agy-bench.",
    ),
]
Repo = Annotated[
    Path | None,
    typer.Option(
        "--repo", show_default=False, help="The ov-agy checkout to build. Default: the one around the working folder."
    ),
]
PluginSpecs = Annotated[
    list[str] | None,
    typer.Option(
        "--plugin",
        "-p",
        metavar="NAME=SOURCE",
        show_default=False,
        help="A plugin to test; repeat for more, the first is the baseline in ratios. SOURCE is `worktree`, "
        "`git:<ref>`, `bin:<path>`, `official` or `official:<dir>`. Default: head=worktree.",
    ),
]


def die(message: str, code: int = 2) -> NoReturn:
    err.print(f"[red]error:[/] {escape(message)}", highlight=False)
    raise typer.Exit(code)


def _paths(work: Path | None, repo: Path | None = None) -> Paths:
    return Paths(
        work=(work or default_work()).expanduser().resolve(), repo_override=repo.expanduser() if repo else None
    )


def _load() -> list[float]:
    return [round(x, 2) for x in os.getloadavg()]


def _commit(paths: Paths) -> str | None:
    try:
        repo = paths.repo()
        sha = subprocess.run(
            ["git", "rev-parse", "--short=12", "HEAD"], cwd=repo, capture_output=True, text=True, check=True
        ).stdout.strip()
        dirty = subprocess.run(
            ["git", "status", "--porcelain", "--untracked-files=no"],
            cwd=repo,
            capture_output=True,
            text=True,
            check=True,
        ).stdout.strip()
    except (OSError, subprocess.CalledProcessError):
        return None
    return f"{sha}-dirty" if dirty else sha


def _build_all(specs: list[str], paths: Paths) -> list[Plugin]:
    parsed: list[tuple[str, str]] = []
    for spec in specs:
        try:
            parsed.append(plug.parse_spec(spec))
        except ValueError as exc:
            die(str(exc))
    names = [name for name, _ in parsed]
    if len(set(names)) != len(names):
        die(f"plugin names must differ: {', '.join(names)}")
    built = []
    for name, source in parsed:
        with err.status(f"preparing {name} ({source})"):
            try:
                built.append(plug.build(name, source, paths))
            except (OSError, RuntimeError, ValueError, subprocess.CalledProcessError) as exc:
                die(f"cannot prepare {name}: {exc}")
    if any(p.kind == "official" for p in built):
        if shutil.which("node") is None:
            die("the official plugin needs Node.js on PATH")
        err.print(
            "[dim]note: the official plugin is upstream code; its hooks run with Node in the plugin's sandboxed "
            "HOME.[/]"
        )
    return built


def _settings(path: Path | None) -> dict[str, Any]:
    if path is None:
        return {}
    try:
        conf = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        die(f"cannot read {path}: {exc}")
    settings = conf.get("plugin") if isinstance(conf, dict) else None
    if not isinstance(settings, dict):
        die(f"{path} has no `plugin` object to copy")
    return settings


@app.command()
def run(
    names: Annotated[
        list[str] | None,
        typer.Argument(metavar="[SUITE]...", show_default=False, help="Suites to run, in this order. Default: all."),
    ] = None,
    plugin: PluginSpecs = None,
    cases_file: Annotated[
        Path | None,
        typer.Option(
            "--cases",
            exists=True,
            dir_okay=False,
            show_default=False,
            help="A case file naming real agy conversations (see cases.example.json). Default: synthetic sessions.",
        ),
    ] = None,
    upstream: Annotated[
        str,
        typer.Option(
            show_default=False,
            help="A real OpenViking server for recall and MCP, reached through a proxy that forwards "
            "read-only calls only. Needs --key-file.",
        ),
    ] = "",
    key_file: Annotated[
        Path | None,
        typer.Option(
            exists=True,
            dir_okay=False,
            show_default=False,
            help="A JSON file with an `api_key` field, such as ovcli.conf, for --upstream. "
            "Only the proxy reads it; the key is never printed or saved.",
        ),
    ] = None,
    settings_from: Annotated[
        Path | None,
        typer.Option(
            exists=True,
            dir_okay=False,
            show_default=False,
            help="Copy the `plugin` settings (not the URL or the key) from this ovcli.conf.",
        ),
    ] = None,
    rounds: Annotated[
        int, typer.Option(min=0, help="Samples per measurement in perf and mcp; 0 keeps their defaults (20 and 5).")
    ] = 0,
    redact: Annotated[bool, typer.Option("--redact", help="Run ov-agy with redactSecrets on in every suite.")] = False,
    tag: Annotated[
        str | None, typer.Option(show_default=False, help="Name of the run. Default: the start time.")
    ] = None,
    debug: Annotated[bool, typer.Option("--debug", help="Write ov-agy debug logs into the run folder.")] = False,
    work: Work = None,
    repo: Repo = None,
) -> None:
    """Build the plugins, replay the suites against each, and save the results."""
    paths = _paths(work, repo)
    names = names or list(suites.ORDER)
    unknown = [n for n in names if n not in suites.ORDER]
    if unknown:
        die(f"unknown suite {', '.join(unknown)}; there are {', '.join(suites.ORDER)}")
    if len(set(names)) != len(names):
        die("a suite is named twice")
    if bool(upstream) != bool(key_file):
        die("--upstream and --key-file go together")
    if upstream and not re.match(r"https?://", upstream):
        die("--upstream must be an http:// or https:// URL")
    now = datetime.now(UTC)
    tag = tag or now.astimezone().strftime("%Y%m%d-%H%M%S")
    if not TAG.fullmatch(tag) or tag == report.LATEST:
        die(f"run name {tag!r} may hold letters, digits, '.', '_' and '-', and cannot be {report.LATEST!r}")
    if (paths.runs / tag).exists():
        die(f"a run named {tag} exists; pick another --tag")
    settings = _settings(settings_from)
    try:
        cases = case_mod.load(cases_file, paths.workspace) if cases_file else case_mod.synthetic(paths.workspace)
    except KeyError as exc:  # includes ExcludedTranscript
        die(str(exc.args[0]) if exc.args else repr(exc))
    except (OSError, ValueError) as exc:  # includes pydantic's ValidationError
        die(f"cannot load {cases_file}: {exc}")
    built = _build_all(plugin or DEFAULT_PLUGINS, paths)
    meta = RunMeta(
        tag=tag,
        created=now,
        tool_version=__version__,
        repo_commit=_commit(paths),
        plugins=[PluginInfo(root=str(p.root), **p.describe()) for p in built],
        suites=names,
        cases=cases.source,
        upstream=upstream or None,
        settings_from=str(settings_from) if settings_from else None,
        redact=redact,
        rounds=rounds,
        python=platform.python_version(),
        platform=platform.platform(),
        load_before=_load(),
    )
    options = Options(
        upstream=upstream,
        key_file=str(key_file.resolve()) if key_file else "",
        settings=settings,
        redact=redact,
        rounds=rounds,
        debug=debug,
    )
    bench = Bench(paths, built, options, tag, err)
    report.save_meta(bench.run_dir, meta)
    report.link_latest(paths.runs, tag)
    report.render_meta(meta, out)
    failed: list[str] = []
    completed = False
    try:
        bench.start()
        for name in names:
            suite = suites.get(name)
            for p in bench.plugins:
                bench.reset_plugin(p)
            err.rule(f"[bold]{name}[/]: {suite.summary}", align="left")
            started = datetime.now(UTC)
            data: dict[str, Any] = {}
            error = None
            try:
                data = suite.run(bench, cases)
            except Exception as exc:  # one failed suite should not stop the others
                error = "".join(traceback.format_exception(exc))[-6000:]
                failed.append(name)
            record = SuiteRecord(
                suite=name,
                started=started,
                finished=datetime.now(UTC),
                plugins=[p.name for p in built],
                data=data,
                error=error,
            )
            report.save_record(bench.run_dir, record)
            report.render_record(record, out)
        completed = True
    finally:
        bench.close()
        meta.load_after = _load()
        meta.finished = datetime.now(UTC) if completed else None
        report.save_meta(bench.run_dir, meta)
    err.print(f"saved to {bench.run_dir}; `ov-bench report {tag}` prints it again", highlight=False)
    if failed:
        die(f"{len(failed)} suite(s) failed: {', '.join(failed)}", code=1)


@app.command("live")
def live(
    plugin: PluginSpecs = None,
    accept_account_risk: Annotated[
        bool,
        typer.Option(
            "--accept-account-risk",
            help="Required. Live runs make real model requests with the signed-in agy account, and agy "
            "accounts have been disabled after scripted runs.",
        ),
    ] = False,
    agy: Annotated[
        Path | None, typer.Option(show_default=False, help="The agy CLI. Default: ~/.local/bin/agy.")
    ] = None,
    upstream: Annotated[
        str | None, typer.Option(show_default=False, help="A real server the recall turns read from (read-only).")
    ] = None,
    key_file: Annotated[
        Path | None, typer.Option(show_default=False, help="JSON with the api_key for --upstream; an ovcli.conf works.")
    ] = None,
    settings_from: Annotated[
        Path | None, typer.Option(show_default=False, help="Copy the `plugin` settings of this ovcli.conf.")
    ] = None,
    disable_hook: Annotated[
        list[str] | None,
        typer.Option("--disable-hook", show_default=False, help="A hooks.json entry to switch off during the run."),
    ] = None,
    max_launches: Annotated[int, typer.Option(min=1, help="Never start more agy processes than this.")] = 12,
    pause: Annotated[
        float, typer.Option(min=0, help="Seconds to wait before each turn and launch, to keep the requests unhurried.")
    ] = 10.0,
    tag: Annotated[
        str | None, typer.Option(show_default=False, help="Name of the run. Default: live- and the start time.")
    ] = None,
    work: Work = None,
    repo: Repo = None,
) -> None:
    """Run the plugins inside the real agy and save the results (read the README's live section first)."""
    if not accept_account_risk:
        die("live runs use your agy account for real model requests; pass --accept-account-risk to go ahead")
    if bool(upstream) != bool(key_file):
        die("--upstream and --key-file go together")
    if upstream and not re.match(r"https?://", upstream):
        die("--upstream must be an http:// or https:// URL")
    paths = _paths(work, repo)
    now = datetime.now(UTC)
    tag = tag or "live-" + now.astimezone().strftime("%Y%m%d-%H%M%S")
    if not TAG.fullmatch(tag) or tag == report.LATEST or (paths.runs / tag).exists():
        die(f"pick another --tag than {tag!r}")
    defaults = HostPaths.default()
    host_paths = HostPaths(agy.expanduser() if agy else defaults.agy, defaults.config, defaults.cli)
    errors = account_errors(host_paths.logs)
    if errors:
        die("agy logged quota or permission errors in the last 24 hours, so no live run: " + "; ".join(errors[:3]))
    hooks_off = list(disable_hook or [])
    run_dir = paths.run(tag)
    host = Host(host_paths, run_dir / "host-backup", paths.work)
    try:
        host.check(hooks_off)
    except HostError as exc:
        die(str(exc))
    settings = _settings(settings_from)
    built = _build_all(plugin or DEFAULT_PLUGINS, paths)
    meta = RunMeta(
        tag=tag,
        created=now,
        tool_version=__version__,
        repo_commit=_commit(paths),
        plugins=[PluginInfo(root=str(p.root), **p.describe()) for p in built],
        suites=[LiveSuite.name],
        cases="live sessions",
        upstream=upstream or None,
        settings_from=str(settings_from) if settings_from else None,
        python=platform.python_version(),
        platform=platform.platform(),
        load_before=_load(),
    )
    run_dir.mkdir(parents=True, exist_ok=True)
    report.save_meta(run_dir, meta)
    report.link_latest(paths.runs, tag)
    report.render_meta(meta, out)
    options = LiveOptions(
        agy=host_paths.agy,
        upstream=upstream or "",
        key_file=str(key_file.expanduser().resolve()) if key_file else "",
        settings=settings,
        max_launches=max_launches,
        pause_s=pause,
    )
    # Other agy sessions and plugins write here too, so what changes is a lead, not proof.
    watched = [Path.home() / ".openviking", host_paths.plugin_data]
    before = snapshot(watched)
    previous = signal.signal(signal.SIGTERM, _interrupt)
    started = datetime.now(UTC)
    runner = LiveRun(built, host, run_dir, options, lambda line: err.print(line, highlight=False, markup=False))
    problems: list[str] = []
    try:
        host.prepare(hooks_off)
        runner.setup()
        runner.run()
    except KeyboardInterrupt:
        runner.stopped = "interrupted"
    finally:
        runner.close()
        problems = host.restore() if host.manifest is not None else []
        signal.signal(signal.SIGTERM, previous)
    data = runner.result()
    data["host_problems"] = problems
    data["changed_outside_the_run"] = changes(before, snapshot(watched))
    record = SuiteRecord(
        suite=LiveSuite.name, started=started, finished=datetime.now(UTC), plugins=[p.name for p in built], data=data
    )
    report.save_record(run_dir, record)
    meta.finished, meta.load_after = datetime.now(UTC), _load()
    report.save_meta(run_dir, meta)
    report.render_record(record, out)
    for problem in problems:
        err.print(f"[red]agy's configuration:[/] {escape(problem)}", highlight=False)
    outside = data["changed_outside_the_run"]
    if outside:
        err.print(f"{len(outside)} files changed outside the run folder (other sessions write there too):")
        for line in outside[:20]:
            err.print(f"  {line}", highlight=False, markup=False)
    err.print(f"saved to {run_dir}; `ov-bench report {tag}` prints it again", highlight=False)
    if (paths.work / ACTIVE).exists():
        die("agy's configuration is not fully restored; fix what is listed, then run `ov-bench live-restore`")
    if runner.stopped:
        die(f"stopped early: {runner.stopped}", code=130 if runner.stopped == "interrupted" else 1)


def _interrupt(signum: int, frame: object) -> None:
    raise KeyboardInterrupt(f"signal {signum}")


@app.command("live-restore")
def live_restore(work: Work = None) -> None:
    """Undo the configuration changes of a live run that was killed before it could restore them."""
    paths = _paths(work)
    try:
        problems = Host.resume(HostPaths.default(), paths.work).restore()
    except HostError as exc:
        die(str(exc))
    for problem in problems:
        err.print(f"[red]not restored:[/] {escape(problem)}")
    if problems:
        die("restored with problems", code=1)
    out.print("agy's configuration is back as it was before the live run")


@app.command("report")
def report_cmd(
    tag: Annotated[str, typer.Argument(help="A run name, or latest.")] = report.LATEST,
    suite: Annotated[str | None, typer.Option(show_default=False, help="Print only this suite.")] = None,
    as_json: Annotated[bool, typer.Option("--json", help="Print the saved records as JSON.")] = False,
    work: Work = None,
) -> None:
    """Print a saved run."""
    paths = _paths(work)
    try:
        run_dir = report.resolve(paths.runs, tag)
        meta = report.load_meta(run_dir)
    except (report.RunNotFound, ValueError) as exc:
        die(str(exc))
    if suite is not None and suite not in meta.suites:
        die(f"run {meta.tag} has no suite {suite}; it ran {', '.join(meta.suites)}")
    if as_json:
        records = {}
        for name in meta.suites:
            record = report.load_record(run_dir, name)
            if record is not None and suite in (None, name):
                records[name] = record.model_dump(mode="json")
        typer.echo(json.dumps({"meta": meta.model_dump(mode="json"), "suites": records}, indent=2, ensure_ascii=False))
        return
    if report.render_run(run_dir, out, only=suite):
        raise typer.Exit(1)


@app.command()
def runs(work: Work = None) -> None:
    """List saved runs."""
    paths = _paths(work)
    t = table("Runs", "Name", "Started", "Took", "Plugins", "Suites", "Failed", numeric_from=99)
    for path, meta in report.list_runs(paths.runs):
        if meta is None:
            t.add_row(path.name, "[yellow]unreadable[/]", "", "", "", "")
            continue
        failed = [n for n in meta.suites if (r := report.load_record(path, n)) is not None and r.error]
        took = f"{(meta.finished - meta.created).total_seconds() / 60:.1f} min" if meta.finished else "unfinished"
        t.add_row(
            meta.tag,
            f"{meta.created.astimezone():%Y-%m-%d %H:%M}",
            took,
            ", ".join(f"{p.name}={p.source}" for p in meta.plugins),
            " ".join(meta.suites),
            ", ".join(failed) or "-",
        )
    out.print(t)


@app.command()
def build(plugin: PluginSpecs = None, work: Work = None, repo: Repo = None) -> None:
    """Build or fetch the plugins a run would use, without running anything."""
    paths = _paths(work, repo)
    built = _build_all(plugin or DEFAULT_PLUGINS, paths)
    t = table("Plugins", "Name", "Kind", "Version", "Source", "Hooks", "Root", numeric_from=99)
    for p in built:
        t.add_row(p.name, p.kind, p.version or "-", p.source, " ".join(sorted(p.hooks)), str(p.root))
    out.print(t)


@app.command("fetch-official")
def fetch_official(
    ref: Annotated[str, typer.Option(help="The upstream commit to fetch.")] = plug.OFFICIAL_REF,
    work: Work = None,
) -> None:
    """Fetch the official agent-hook plugin: a sparse, shallow checkout of upstream OpenViking."""
    paths = _paths(work)
    with err.status(f"fetching {plug.OFFICIAL_SUBDIR} at {ref[:12]}"):
        try:
            path = plug.fetch_official(paths, ref)
        except RuntimeError as exc:
            die(str(exc))
    out.print(str(path), highlight=False)
    err.print("This is upstream code: a run that includes it runs its hooks and MCP proxy with Node.")
    if ref != plug.OFFICIAL_REF:
        err.print(f"Test it with -p official=official:{path}", highlight=False)


@app.command()
def transcripts(
    brain: Annotated[Path, typer.Option(help="agy's conversation folder.")] = DEFAULT_BRAIN,
    limit: Annotated[int, typer.Option(min=1, help="How many conversations to list, newest first.")] = 30,
    cases_file: Annotated[
        Path | None,
        typer.Option(
            "--cases",
            exists=True,
            dir_okay=False,
            show_default=False,
            help="Mark the conversations this case file excludes.",
        ),
    ] = None,
) -> None:
    """List agy conversations to pick cases from: sizes and step counts, never their text."""
    folder = brain.expanduser()
    if not folder.is_dir():
        die(f"no agy conversations in {folder}")
    exclude: list[str] = []
    if cases_file is not None:
        try:
            exclude = CaseFile.model_validate_json(cases_file.read_text(encoding="utf-8")).exclude
        except (OSError, ValidationError) as exc:
            die(f"cannot read {cases_file}: {exc}")
    found = [p for p in folder.iterdir() if (p / ".system_generated" / "logs" / "transcript_full.jsonl").is_file()]
    found.sort(key=lambda p: (p / ".system_generated" / "logs" / "transcript_full.jsonl").stat().st_mtime, reverse=True)
    t = table(
        f"agy conversations in {folder}",
        "Id",
        "Last step",
        "Steps",
        "Prompts",
        "Tool calls",
        "Checkpoints",
        "Size",
        "Note",
        numeric_from=2,
    )
    for path in found[:limit]:
        log = path / ".system_generated" / "logs" / "transcript_full.jsonl"
        steps = prompts = calls = checkpoints = 0
        last = ""
        with log.open(encoding="utf-8", errors="replace") as fh:
            for line in fh:
                try:
                    step = json.loads(line)
                except ValueError:
                    continue
                steps += 1
                prompts += tr.is_user_prompt(step)
                calls += len(step.get("tool_calls") or [])
                checkpoints += step.get("type") == "CHECKPOINT"
                last = str(step.get("created_at") or last)
        excluded = any(path.name.startswith(x) for x in exclude if x)
        t.add_row(
            path.name[:8],
            last.replace("T", " ").rstrip("Z"),
            str(steps),
            str(prompts),
            str(calls),
            str(checkpoints),
            f"{log.stat().st_size / 1024:,.0f} KB",
            "excluded" if excluded else "",
        )
    out.print(t)


@app.command()
def clean(
    runs_: Annotated[bool, typer.Option("--runs", help="Delete saved runs.")] = False,
    builds: Annotated[bool, typer.Option("--builds", help="Delete ov-agy builds and the cargo target.")] = False,
    official: Annotated[bool, typer.Option("--official", help="Delete the fetched official plugin.")] = False,
    everything: Annotated[bool, typer.Option("--all", help="Delete the whole work folder.")] = False,
    yes: Annotated[bool, typer.Option("--yes", "-y", help="Do not ask first.")] = False,
    work: Work = None,
) -> None:
    """Delete saved runs, builds or the official plugin from the work folder."""
    paths = _paths(work)
    if not paths.work.exists():
        err.print(f"nothing to delete: {paths.work} does not exist", highlight=False)
        return
    if (paths.work / ACTIVE).exists():
        die("a live run was not restored and its backups are in the work folder; run `ov-bench live-restore` first")
    if everything:
        strays = sorted(p.name for p in paths.work.iterdir() if p.name not in WORK_PARTS)
        if strays:
            die(f"{paths.work} holds files ov-bench did not make ({', '.join(strays[:5])}); delete it by hand")
        targets = [paths.work]
    else:
        targets = (
            ([paths.runs] if runs_ else [])
            + ([paths.builds, paths.cargo_target] if builds else [])
            + ([paths.official] if official else [])
        )
    targets = [t for t in targets if t.exists()]
    if not (runs_ or builds or official or everything):
        die("choose --runs, --builds, --official or --all")
    if not targets:
        err.print("nothing to delete")
        return
    for target in targets:
        size = sum(f.stat().st_size for f in target.rglob("*") if f.is_file() and not f.is_symlink())
        err.print(f"  {target}  ({size / 1e6:,.0f} MB)", highlight=False)
    if not yes and not typer.confirm("Delete these?"):
        raise typer.Exit(1)
    for target in targets:
        shutil.rmtree(target)
    err.print("deleted")


@app.command("suites")
def list_suites() -> None:
    """List the suites, in the order `run` runs them."""
    t = table("Suites", "Name", "What it checks", numeric_from=99)
    for name in suites.ORDER:
        t.add_row(name, suites.REGISTRY[name].summary)
    out.print(t)


def _version(value: bool) -> None:
    if value:
        typer.echo(f"ov-bench {__version__}")
        raise typer.Exit


@app.callback()
def main(
    version: Annotated[
        bool, typer.Option("--version", callback=_version, is_eager=True, help="Print the version.")
    ] = False,
) -> None:
    """Replay agy hook payloads against ov-agy builds and the official OpenViking plugin.

    Each plugin gets its own sandboxed HOME, data folder and recording server, so nothing touches
    ~/.gemini or ~/.openviking. Run folders hold copies of what the plugins sent: keep them private.
    """
