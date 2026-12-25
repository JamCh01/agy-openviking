"""The plugins under test: ov-agy builds and the official OpenViking agent-hook plugin.

Hook commands, matchers and timeouts come from each plugin's own hook config, the way agy reads
them. A plugin is named on the command line as NAME=SOURCE:

    worktree        build this checkout (tracked files as they are on disk)
    git:<ref>       build a commit, tag or branch of this repository
    bin:<path>      a prebuilt ov-agy binary, with this checkout's plugin files
    official        the official plugin fetched by `ov-bench fetch-official`
    official:<dir>  the official plugin's `examples/agent-hook-plugin` folder

Builds go to the bench work folder, never to this checkout's `target/`, which agy may be
running from.
"""

from __future__ import annotations

import contextlib
import fcntl
import hashlib
import json
import re
import shutil
import subprocess
import tarfile
import tempfile
import time
from collections.abc import Iterator
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from ov_bench.paths import Paths

# What agy installs from this repository, besides the binary.
PLUGIN_FILES = (".antigravity-plugin", "hooks.json", "mcp_config.json", "scripts", "rules", "skills", "agents")
OFFICIAL_REPO = "https://github.com/volcengine/OpenViking.git"
# The upstream commit to compare with: OpenViking v0.6.0, with agent-hook-plugin 1.0.10.
OFFICIAL_REF = "b8340cc3dbd13414f71f79cd7104233f03887222"
OFFICIAL_SUBDIR = "examples/agent-hook-plugin"
OFFICIAL_CLIENT = "antigravity"
EVENTS = ("SessionStart", "PreInvocation", "PostInvocation", "PreToolUse", "Stop")


@dataclass
class HookSpec:
    command: str
    timeout_s: float
    matcher: str | None = None

    def selects(self, tool: str) -> bool:
        """Whether agy would run this hook for `tool` (an empty or `*` matcher selects all)."""
        if self.matcher in (None, "", "*"):
            return True
        return re.fullmatch(self.matcher, tool) is not None


@dataclass
class Plugin:
    name: str
    kind: str  # "ov-agy" or "official"
    root: Path
    source: str
    hooks: dict[str, HookSpec] = field(default_factory=dict)
    mcp_command: list[str] = field(default_factory=list)
    mcp_env: dict[str, str] = field(default_factory=dict)
    version: str = ""

    @property
    def session_prefix(self) -> str:
        """The OpenViking session id is this prefix plus agy's conversation id."""
        return "agy-" if self.kind == "ov-agy" else "ag-"

    @property
    def worker_pattern(self) -> str:
        """A command-line fragment of this plugin's background processes, for pgrep."""
        if self.kind == "ov-agy":
            return str(self.root / "target" / "release" / "ov-agy")
        return str(self.root / "scripts" / "hook.mjs")

    def describe(self) -> dict[str, Any]:
        return {
            "name": self.name,
            "kind": self.kind,
            "source": self.source,
            "version": self.version,
            "events": sorted(self.hooks),
        }


def _hooks_from(group: dict[str, Any], substitute: dict[str, str]) -> dict[str, HookSpec]:
    out: dict[str, HookSpec] = {}
    for event in EVENTS:
        entries = group.get(event) or []
        for entry in entries:
            inner = entry.get("hooks") if isinstance(entry.get("hooks"), list) else [entry]
            for hook in inner:
                if hook.get("type") != "command":
                    continue
                command = str(hook["command"])
                for old, new in substitute.items():
                    command = command.replace(old, new)
                out[event] = HookSpec(command, float(hook.get("timeout", 30)), entry.get("matcher"))
                break
            if event in out:
                break
    return out


def load_ov_agy(name: str, root: Path, source: str) -> Plugin:
    config = json.loads((root / "hooks.json").read_text(encoding="utf-8"))
    group = next(iter(config.values()))
    mcp = json.loads((root / "mcp_config.json").read_text(encoding="utf-8"))["mcpServers"]
    server = next(iter(mcp.values()))
    manifest = json.loads((root / ".antigravity-plugin" / "plugin.json").read_text(encoding="utf-8"))
    return Plugin(
        name=name,
        kind="ov-agy",
        root=root,
        source=source,
        hooks=_hooks_from(group, {}),
        mcp_command=[server["command"], *server.get("args", [])],
        mcp_env=dict(server.get("env", {})),
        version=str(manifest.get("version", "")),
    )


def load_official(name: str, root: Path, source: str) -> Plugin:
    host = root / "hosts" / OFFICIAL_CLIENT
    config = json.loads((host / "hooks.json").read_text(encoding="utf-8"))
    group = next(iter(config.values()))
    hooks = _hooks_from(group, {"__OPENVIKING_PLUGIN_ROOT__": str(root), "__OPENVIKING_CLIENT_ID__": OFFICIAL_CLIENT})
    manifest = json.loads((root / "plugin.json").read_text(encoding="utf-8"))
    # Its installer registers this MCP server for Antigravity.
    return Plugin(
        name=name,
        kind="official",
        root=root,
        source=source,
        hooks=hooks,
        mcp_command=["node", str(root / "servers" / "mcp-proxy.mjs")],
        mcp_env={"OPENVIKING_HOOK_SOURCE": OFFICIAL_CLIENT},
        version=str(manifest.get("version", "")),
    )


# ---- building ov-agy -----------------------------------------------------------------------
def _run(cmd: list[str], cwd: Path, env: dict[str, str] | None = None) -> str:
    proc = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        raise RuntimeError(f"{' '.join(cmd)} failed in {cwd}:\n{proc.stderr[-3000:]}")
    return proc.stdout


def _cargo_build(src: Path, target_dir: Path) -> Path:
    """Build `src` in release mode into `target_dir`, a target folder that builds of other trees share.

    Cargo tells what is fresh by file times, measured against whatever tree was built in that folder
    last. A commit unpacked by `git archive` carries its commit time and a checkout the times of its
    last edits, so either can look older than the previous build and get its binary. The crate's own
    artifacts are therefore removed first, and only the dependencies are reused.
    """
    target_dir = target_dir.resolve()
    if target_dir.is_relative_to((src / "target").resolve()):
        raise RuntimeError(f"refusing to build into {target_dir}: agy may be running binaries from there")
    flags = ["--release", "--target-dir", str(target_dir)]
    metadata = json.loads(_run(["cargo", "metadata", "--no-deps", "--format-version", "1"], cwd=src))
    members = [arg for package in metadata["packages"] for arg in ("-p", package["name"])]
    _run(["cargo", "clean", *flags, *members], cwd=src)
    started = time.time()
    _run(["cargo", "build", *flags, "--locked"], cwd=src)
    binary = target_dir / "release" / "ov-agy"
    if not binary.exists():
        raise RuntimeError(f"cargo did not produce {binary}")
    if binary.stat().st_mtime < started:
        raise RuntimeError(f"cargo reused an ov-agy binary older than this build in {target_dir}")
    return binary


def _assemble(files_from: Path, binary: Path, root: Path) -> None:
    if root.exists():
        shutil.rmtree(root)
    root.mkdir(parents=True)
    for item in PLUGIN_FILES:
        src = files_from / item
        if src.is_dir():
            shutil.copytree(src, root / item)
        elif src.exists():
            shutil.copy2(src, root / item)
    (root / "target" / "release").mkdir(parents=True)
    shutil.copy2(binary, root / "target" / "release" / "ov-agy")


@contextlib.contextmanager
def _locked(folder: Path) -> Iterator[None]:
    """Hold `folder`'s lock, so two runs or test workers never build into the same place at once."""
    folder.mkdir(parents=True, exist_ok=True)
    with (folder / ".lock").open("a") as fh:
        fcntl.flock(fh, fcntl.LOCK_EX)
        try:
            yield
        finally:
            fcntl.flock(fh, fcntl.LOCK_UN)


def _built(root: Path) -> bool:
    # The binary is copied last, so a build that stopped half way does not count.
    return (root / "target" / "release" / "ov-agy").exists()


def _worktree_digest(repo: Path) -> str:
    """A hash of the checkout's files as they are on disk, so an unchanged checkout is not rebuilt.

    Tracked and untracked files count, ignored ones and the bench itself do not.
    """
    files = _run(["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"], cwd=repo).split("\0")
    h = hashlib.sha256()
    for rel in sorted({f for f in files if f and not f.startswith("bench/")}):
        path = repo / rel
        h.update(rel.encode())
        if path.is_file():
            h.update(path.read_bytes())
    return h.hexdigest()[:16]


def build(name: str, source: str, paths: Paths) -> Plugin:
    """The plugin `source` names, building or fetching what is missing (see the module docstring)."""
    builds, target_dir = paths.builds, paths.cargo_target
    if source == "worktree":
        repo = paths.repo()
        digest = _worktree_digest(repo)
        root = builds / f"worktree-{digest}" / "plugin"
        with _locked(builds):
            if not _built(root):
                _assemble(repo, _cargo_build(repo, target_dir), root)
        return load_ov_agy(name, root, f"worktree {digest}")
    if source.startswith("git:"):
        repo, ref = paths.repo(), source[4:]
        sha = _run(["git", "rev-parse", "--verify", f"{ref}^{{commit}}"], cwd=repo).strip()
        base = builds / sha[:12]
        root = base / "plugin"
        with _locked(builds):
            if not _built(root):
                src = base / "src"
                if src.exists():
                    shutil.rmtree(src)
                src.mkdir(parents=True)
                with tempfile.TemporaryFile() as tar:
                    subprocess.run(["git", "archive", "--format=tar", sha], cwd=repo, stdout=tar, check=True)
                    tar.seek(0)
                    with tarfile.open(fileobj=tar) as archive:
                        archive.extractall(src, filter="data")
                _assemble(src, _cargo_build(src, target_dir), root)
        return load_ov_agy(name, root, f"git {ref} ({sha[:12]})")
    if source.startswith("bin:"):
        repo = paths.repo()
        binary = Path(source[4:]).expanduser().resolve()
        digest = hashlib.sha256(binary.read_bytes()).hexdigest()[:16]
        root = builds / f"bin-{digest}" / "plugin"
        with _locked(builds):
            if not _built(root):
                _assemble(repo, binary, root)
        return load_ov_agy(name, root, f"binary {binary} ({digest})")
    if source == "official" or source.startswith("official:"):
        root = Path(source[9:]).expanduser().resolve() if ":" in source else official_dir(paths)
        if not (root / "hosts" / OFFICIAL_CLIENT / "hooks.json").exists():
            raise RuntimeError(f"no official plugin at {root}; run `ov-bench fetch-official` or pass official:<dir>")
        return load_official(name, root, f"official {root}")
    raise ValueError(f"unknown plugin source {source!r}")


# ---- the official plugin ---------------------------------------------------------------------
def official_dir(paths: Paths, ref: str = OFFICIAL_REF) -> Path:
    return paths.official / ref[:12] / OFFICIAL_SUBDIR


def fetch_official(paths: Paths, ref: str = OFFICIAL_REF) -> Path:
    """A sparse, shallow checkout of upstream's agent-hook-plugin at `ref`.

    This is upstream's code; the hooks run it with Node when a suite includes `official`.
    """
    checkout = paths.official / ref[:12]
    with _locked(paths.official):
        if (checkout / OFFICIAL_SUBDIR / "hosts" / OFFICIAL_CLIENT / "hooks.json").exists():
            return checkout / OFFICIAL_SUBDIR
        if checkout.exists():
            shutil.rmtree(checkout)
        checkout.mkdir(parents=True)
        _run(["git", "init", "-q"], cwd=checkout)
        _run(["git", "remote", "add", "origin", OFFICIAL_REPO], cwd=checkout)
        _run(["git", "sparse-checkout", "set", "--no-cone", f"/{OFFICIAL_SUBDIR}/"], cwd=checkout)
        _run(["git", "fetch", "-q", "--depth", "1", "--filter=blob:none", "origin", ref], cwd=checkout)
        _run(["git", "checkout", "-q", "FETCH_HEAD"], cwd=checkout)
    return checkout / OFFICIAL_SUBDIR


def parse_spec(spec: str) -> tuple[str, str]:
    name, sep, source = spec.partition("=")
    if not sep or not name or not source:
        raise ValueError(f"plugin spec {spec!r} is not NAME=SOURCE")
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]*", name):
        raise ValueError(f"plugin name {name!r} may hold letters, digits, '.', '_' and '-'")
    return name, source
