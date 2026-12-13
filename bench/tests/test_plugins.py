import json
import os
import shutil
import subprocess
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

import pytest

from ov_bench import plugins as plug
from ov_bench.paths import Paths

OV_AGY_MATCHER = ".*(file|dir|grep|glob|notebook|find_by_name|codebase_search|view_code_item).*"


@pytest.mark.parametrize(
    ("spec", "expected"),
    [
        ("head=worktree", ("head", "worktree")),
        ("base=git:v0.3.1", ("base", "git:v0.3.1")),
        ("o=official:/x", ("o", "official:/x")),
    ],
)
def test_parse_spec(spec: str, expected: tuple[str, str]) -> None:
    assert plug.parse_spec(spec) == expected


@pytest.mark.parametrize("spec", ["worktree", "=worktree", "head=", "bad name=worktree", "-x=worktree"])
def test_parse_spec_rejects(spec: str) -> None:
    with pytest.raises(ValueError, match="plugin"):
        plug.parse_spec(spec)


@pytest.mark.parametrize(
    ("tool", "selected"),
    [
        ("read_file", True),
        ("view_file", True),
        ("write_to_file", True),
        ("replace_file_content", True),
        ("list_dir", True),
        ("grep_search", True),
        ("find_by_name", True),
        ("codebase_search", True),
        ("view_code_item", True),
        ("run_command", False),
        ("search_web", False),
        ("call_mcp_tool", False),
        ("mcp_tool", False),
    ],
)
def test_matcher_selects_like_agy(tool: str, selected: bool) -> None:
    assert plug.HookSpec("x", 5, OV_AGY_MATCHER).selects(tool) is selected


@pytest.mark.parametrize("matcher", [None, "", "*"])
def test_empty_matcher_selects_everything(matcher: str | None) -> None:
    assert plug.HookSpec("x", 5, matcher).selects("anything_at_all")


def test_load_ov_agy(fake_plugin_root: Path) -> None:
    p = plug.load_ov_agy("fake", fake_plugin_root, "test")
    assert p.kind == "ov-agy"
    assert p.version == "9.9.9"
    assert set(p.hooks) == {"SessionStart", "PreInvocation", "PreToolUse", "Stop"}
    assert p.hooks["PreToolUse"].matcher is not None
    assert p.hooks["PreToolUse"].timeout_s == 5
    assert p.hooks["Stop"].timeout_s == 0.5
    assert p.mcp_command == ["sh", "${PLUGIN_ROOT}/scripts/mcp"]
    assert p.session_prefix == "agy-"
    assert p.worker_pattern == str(fake_plugin_root / "target" / "release" / "ov-agy")
    assert p.describe()["events"] == sorted(p.hooks)


def test_load_official_substitutes_placeholders(tmp_path: Path) -> None:
    root = tmp_path / "agent-hook-plugin"
    host = root / "hosts" / plug.OFFICIAL_CLIENT
    host.mkdir(parents=True)
    command = "node __OPENVIKING_PLUGIN_ROOT__/scripts/hook.mjs session-start __OPENVIKING_CLIENT_ID__"
    hooks = {
        "openviking-memory": {
            "SessionStart": [{"type": "command", "command": command, "timeout": 30}],
            "PreToolUse": [{"matcher": "*", "hooks": [{"type": "command", "command": "node x.mjs", "timeout": 5}]}],
        }
    }
    (host / "hooks.json").write_text(json.dumps(hooks), encoding="utf-8")
    (root / "plugin.json").write_text(json.dumps({"version": "1.0.4"}), encoding="utf-8")
    p = plug.load_official("official", root, "test")
    assert p.kind == "official"
    assert p.version == "1.0.4"
    assert p.hooks["SessionStart"].command == f"node {root}/scripts/hook.mjs session-start antigravity"
    assert p.hooks["PreToolUse"].selects("run_command")
    assert p.session_prefix == "ag-"
    assert p.worker_pattern == str(root / "scripts" / "hook.mjs")


def test_build_rejects_unknown_sources(tmp_path: Path) -> None:
    paths = Paths(tmp_path / "work", tmp_path)
    with pytest.raises(ValueError, match="unknown plugin source"):
        plug.build("x", "svn:trunk", paths)
    with pytest.raises(RuntimeError, match="fetch-official"):
        plug.build("o", "official", paths)


def _git(repo: Path, *args: str) -> None:
    subprocess.run(["git", *args], cwd=repo, check=True, capture_output=True)


def test_worktree_digest_follows_the_plugin_sources(tmp_path: Path) -> None:
    repo = tmp_path / "repo"
    (repo / "src").mkdir(parents=True)
    (repo / "bench").mkdir()
    (repo / "src" / "main.rs").write_text("fn main() {}\n", encoding="utf-8")
    (repo / "bench" / "tool.py").write_text("x = 1\n", encoding="utf-8")
    (repo / ".gitignore").write_text("ignored.txt\n", encoding="utf-8")
    _git(repo, "init", "-q")
    _git(repo, "add", ".")
    first = plug._worktree_digest(repo)
    assert plug._worktree_digest(repo) == first
    (repo / "bench" / "tool.py").write_text("x = 2\n", encoding="utf-8")
    (repo / "ignored.txt").write_text("noise\n", encoding="utf-8")
    assert plug._worktree_digest(repo) == first
    (repo / "src" / "new.rs").write_text("// untracked\n", encoding="utf-8")
    second = plug._worktree_digest(repo)
    assert second != first
    (repo / "src" / "main.rs").write_text("fn main() { }\n", encoding="utf-8")
    assert plug._worktree_digest(repo) not in (first, second)


def _toy_crate(root: Path, says: str, extra_module: bool = False) -> Path:
    """A crate named like ov-agy whose binary prints `says`."""
    (root / "src").mkdir(parents=True)
    (root / "Cargo.toml").write_text(
        '[package]\nname = "ov-agy"\nversion = "0.0.0"\nedition = "2021"\n', encoding="utf-8"
    )
    main = f'fn main() {{ println!("{says}"); }}\n'
    if extra_module:
        (root / "src" / "extra.rs").write_text("pub fn unused() {}\n", encoding="utf-8")
        main = "mod extra;\n" + main
    (root / "src" / "main.rs").write_text(main, encoding="utf-8")
    subprocess.run(["cargo", "generate-lockfile", "--offline"], cwd=root, check=True, capture_output=True)
    return root


def _says(binary: Path) -> str:
    return subprocess.run([str(binary)], check=True, capture_output=True, text=True).stdout.strip()


@pytest.mark.skipif(shutil.which("cargo") is None, reason="needs cargo")
def test_builds_of_two_trees_in_one_target_never_share_a_binary(tmp_path: Path) -> None:
    # A commit unpacked by `git archive` keeps its commit time, and a checkout keeps the times of
    # its last edits: either can be older than the tree built before it in the shared target.
    target = tmp_path / "target"
    first = _toy_crate(tmp_path / "first", "first")
    second = _toy_crate(tmp_path / "second", "second", extra_module=True)
    assert _says(plug._cargo_build(first, target)) == "first"
    old = time.time() - 30 * 86400
    for path in second.rglob("*"):
        os.utime(path, (old, old))
    assert _says(plug._cargo_build(second, target)) == "second"
    assert _says(plug._cargo_build(first, target)) == "first"


def test_cargo_build_refuses_the_checkouts_own_target(tmp_path: Path) -> None:
    # agy may be running <checkout>/target/release/ov-agy; a build never cleans or writes there.
    with pytest.raises(RuntimeError, match="refusing"):
        plug._cargo_build(tmp_path, tmp_path / "target")
    with pytest.raises(RuntimeError, match="refusing"):
        plug._cargo_build(tmp_path, tmp_path / "target" / "bench")


def test_cargo_build_rejects_a_reused_binary(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    target = tmp_path / "target-elsewhere"
    stale = target / "release" / "ov-agy"
    stale.parent.mkdir(parents=True)
    stale.write_bytes(b"old")
    old = time.time() - 3600
    os.utime(stale, (old, old))
    commands: list[list[str]] = []

    def fake_run(cmd: list[str], cwd: Path, env: dict[str, str] | None = None) -> str:
        commands.append(cmd)
        return json.dumps({"packages": [{"name": "ov-agy"}, {"name": "helper"}]}) if "metadata" in cmd else ""

    monkeypatch.setattr(plug, "_run", fake_run)
    with pytest.raises(RuntimeError, match="older than this build"):
        plug._cargo_build(tmp_path / "src", target)
    clean, build = commands[1], commands[2]
    assert clean[:2] == ["cargo", "clean"]
    assert clean[clean.index("--target-dir") + 1] == str(target.resolve())
    assert [clean[i + 1] for i, arg in enumerate(clean) if arg == "-p"] == ["ov-agy", "helper"]
    assert build[:2] == ["cargo", "build"]
    assert "--locked" in build
    assert build[build.index("--target-dir") + 1] == str(target.resolve())


def test_concurrent_builds_share_one_folder(tmp_path: Path, fake_plugin_root: Path) -> None:
    binary = tmp_path / "ov-agy"
    binary.write_bytes(b"#!/bin/sh\necho fake\n")
    paths = Paths(tmp_path / "work", fake_plugin_root)
    with ThreadPoolExecutor(4) as pool:
        built = list(pool.map(lambda i: plug.build(f"p{i}", f"bin:{binary}", paths), range(4)))
    assert len({p.root for p in built}) == 1
    root = built[0].root
    assert (root / "target" / "release" / "ov-agy").read_bytes() == binary.read_bytes()
    assert (root / "hooks.json").is_file()
