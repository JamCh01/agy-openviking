"""Where the bench keeps its state, and where the ov-agy checkout is."""

from __future__ import annotations

import os
import re
from dataclasses import dataclass
from pathlib import Path


def default_work() -> Path:
    """`$OV_BENCH_WORK`, else the user cache folder. Runs there hold copies of memories and transcripts."""
    if os.environ.get("OV_BENCH_WORK"):
        return Path(os.environ["OV_BENCH_WORK"]).expanduser()
    cache = os.environ.get("XDG_CACHE_HOME") or str(Path.home() / ".cache")
    return Path(cache) / "ov-agy-bench"


def is_ov_agy_checkout(path: Path) -> bool:
    manifest = path / "Cargo.toml"
    if not manifest.is_file():
        return False
    return re.search(r'^name\s*=\s*"ov-agy"', manifest.read_text(encoding="utf-8"), re.M) is not None


def find_repo(start: Path | None = None) -> Path:
    """The ov-agy checkout containing `start` (default: the working folder), else the one holding this package."""
    candidates = [start or Path.cwd(), Path(__file__).resolve()]
    for candidate in candidates:
        for folder in [candidate, *candidate.parents]:
            if is_ov_agy_checkout(folder):
                return folder
    raise FileNotFoundError("no ov-agy checkout found; pass --repo")


@dataclass(frozen=True)
class Paths:
    work: Path
    repo_override: Path | None = None

    def repo(self) -> Path:
        """The ov-agy checkout to build: `--repo`, else the one around the working folder."""
        return self.repo_override.resolve() if self.repo_override else find_repo()

    @property
    def runs(self) -> Path:
        return self.work / "runs"

    @property
    def builds(self) -> Path:
        return self.work / "builds"

    @property
    def cargo_target(self) -> Path:
        return self.work / "cargo-target"

    @property
    def official(self) -> Path:
        return self.work / "official"

    @property
    def workspace(self) -> Path:
        return self.work / "workspace"

    def run(self, tag: str) -> Path:
        return self.runs / tag
