"""What a live run changes in the real agy's configuration, and putting it back.

agy loads plugins from `~/.gemini/config/plugins/<folder>`. A live run makes these changes, and
`Host.restore` undoes each one and checks the result:

- the `openviking` folder, which must be a symlink (the dev install), points at a copy of the
  plugin under test, or at a stand-in with no hooks while the official plugin runs. Both carry a
  `scripts/ov-agy` that sends every agy session the run did not start to the installed plugin,
  because agy resolves that link each time a hook fires, in sessions that are already open too;
- the official plugin is linked in as `openviking-memory`, the folder its installer uses, while
  it runs;
- hooks named on the command line (Orca's status hook, say) get `"enabled": false` in hooks.json.

`config.json`, where agy keeps plugin switches, is never written; a change to it is reported.
The original files and a manifest go to the run folder before anything changes, and a marker in
the work folder names them, so `ov-bench live-restore` can undo a run that was killed.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import time
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path
from typing import Any

from pydantic import BaseModel, Field

OURS = "openviking"
OFFICIAL = "openviking-memory"
MANIFEST = "manifest.json"
ACTIVE = "live-active.json"

# What agy logs when the account is out of quota or disabled. Matched only on agy's own error and
# warning lines, never on conversation text, which can quote these words.
FATAL = re.compile(
    r"violation of Terms of Service|PERMISSION_DENIED|PermissionDenied|RESOURCE_EXHAUSTED|ResourceExhausted"
    r"|(?:code|HTTP)[ =:]+(?:403|429)\b"
)
# agy logs this on every start in some regions; the model requests that follow work.
BENIGN = re.compile(r"aicode_fallback\.go:\d+\] AICode request for fetch_config failed")
# A model request, logged before it is sent.
_GENERATE = re.compile(r"v1internal:streamGenerateContent")
_SEVERITY = re.compile(r"^[EW]\d{4} ")
_STAMP = re.compile(r"^[EWI](\d{4} \d\d:\d\d:\d\d\.\d+)")
_LOG_NAME = re.compile(r"cli-(\d{8}_\d{6})\.log$")


class HostError(RuntimeError):
    """The machine is not in a state a live run can start from (or be restored to)."""


@dataclass(frozen=True)
class HostPaths:
    agy: Path
    config: Path  # ~/.gemini/config
    cli: Path  # ~/.gemini/antigravity-cli

    @classmethod
    def default(cls) -> HostPaths:
        gemini = Path.home() / ".gemini"
        return cls(Path.home() / ".local" / "bin" / "agy", gemini / "config", gemini / "antigravity-cli")

    @property
    def plugins(self) -> Path:
        return self.config / "plugins"

    @property
    def hooks(self) -> Path:
        return self.config / "hooks.json"

    @property
    def config_json(self) -> Path:
        return self.config / "config.json"

    @property
    def logs(self) -> Path:
        return self.cli / "log"

    @property
    def brain(self) -> Path:
        return self.cli / "brain"

    @property
    def plugin_data(self) -> Path:
        return self.cli / "plugin_data"


class Manifest(BaseModel):
    version: int = 1
    ours_target: str
    official_linked: bool = False
    official_data_existed: bool = True
    hooks_sha: str | None = None
    hooks_written_sha: str | None = None
    disabled_hooks: dict[str, bool | None] = Field(default_factory=dict)
    config_sha: str | None = None


def _sha(path: Path) -> str | None:
    return hashlib.sha256(path.read_bytes()).hexdigest() if path.is_file() else None


def _write_atomic(path: Path, data: bytes) -> None:
    tmp = path.with_name(f".{path.name}.ov-bench-tmp")
    tmp.write_bytes(data)
    if path.exists():
        shutil.copymode(path, tmp)
    os.replace(tmp, path)


def _point(link: Path, target: Path | str) -> None:
    tmp = link.with_name(f".{link.name}.ov-bench-tmp")
    if tmp.is_symlink() or tmp.exists():
        tmp.unlink()
    os.symlink(target, tmp)
    os.replace(tmp, link)


def account_errors(logs: Path, hours: float = 24.0, now: float | None = None) -> list[str]:
    """Quota or permission errors in agy logs started within `hours`, as `file time` (no content).

    A process started earlier can keep writing an old account's errors into its own log, so the
    log's start time, from its name, decides whether it counts. An error counts only when no
    later session made model requests without one: an account that was blocked and works again
    is not held back by its old errors.
    """
    cutoff = (now or time.time()) - hours * 3600
    errors: list[tuple[str, str]] = []  # (sortable time, "file time")
    clean = ""  # time of the last model request in the newest log with requests and no errors
    for log in sorted(logs.glob("cli-*.log")):
        match = _LOG_NAME.search(log.name)
        if not match or datetime.strptime(match[1], "%Y%m%d_%H%M%S").timestamp() < cutoff:
            continue
        year = match[1][:4]
        text = log.read_text(encoding="utf-8", errors="replace")
        found = [(f"{year}{line[1:21]}", line) for line in text.splitlines() if _is_fatal(line)]
        errors += [(when, f"{log.name} {line[1:21].strip()}") for when, line in found]
        requests = [line for line in text.splitlines() if _GENERATE.search(line) and _STAMP.match(line)]
        if requests and not found:
            stamp = _STAMP.match(requests[-1])
            assert stamp is not None
            clean = max(clean, f"{year}{stamp[1]}")
    return [where for when, where in sorted(errors) if when > clean]


def _is_fatal(line: str) -> bool:
    return bool(_SEVERITY.match(line) and FATAL.search(line) and not BENIGN.search(line))


def fatal_lines(text: str, where: str) -> list[str]:
    """`where` and the time of each quota or permission error line in an agy log (no content)."""
    return [f"{where} {line[1:21].strip()}" for line in text.splitlines() if _is_fatal(line)]


def snapshot(folders: list[Path], limit: int = 100_000) -> dict[str, tuple[int, int]]:
    """Size and modification time of each file under `folders`, to see what a run wrote outside its folder."""
    found: dict[str, tuple[int, int]] = {}
    for folder in folders:
        for root, _, files in os.walk(folder):
            for name in files:
                path = os.path.join(root, name)
                try:
                    st = os.lstat(path)
                except OSError:
                    continue
                found[path] = (st.st_size, st.st_mtime_ns)
                if len(found) >= limit:
                    return found
    return found


def changes(before: dict[str, tuple[int, int]], after: dict[str, tuple[int, int]]) -> list[str]:
    """Files that are new or different in `after`, each marked `new` or `changed`."""
    return sorted(
        f"{'changed' if path in before else 'new'} {path}" for path, v in after.items() if before.get(path) != v
    )


class Host:
    def __init__(self, paths: HostPaths, backup: Path, work: Path) -> None:
        self.paths = paths
        self.backup = backup
        self.marker = work / ACTIVE
        self.manifest: Manifest | None = None

    # ---- starting -------------------------------------------------------------------------
    def check(self, disable_hooks: list[str]) -> None:
        ours, official = self.paths.plugins / OURS, self.paths.plugins / OFFICIAL
        if self.marker.exists():
            raise HostError(f"a live run was not restored ({self.marker}); run `ov-bench live-restore` first")
        if not self.paths.agy.is_file():
            raise HostError(f"no agy at {self.paths.agy}")
        if not ours.is_symlink():
            raise HostError(f"{ours} is not a symlink; live runs only swap the dev install's link")
        if not (ours.resolve() / "scripts" / "ov-agy").is_file():
            raise HostError(f"{ours} does not lead to an installed plugin with scripts/ov-agy")
        if official.exists() or official.is_symlink():
            raise HostError(f"{official} exists; uninstall the official plugin before a live run")
        hooks = self._hooks()
        missing = [name for name in disable_hooks if name not in hooks]
        if missing:
            raise HostError(f"no hook named {', '.join(missing)} in {self.paths.hooks}")

    def prepare(self, disable_hooks: list[str]) -> None:
        """Back everything up, write the manifest and the marker, then disable the named hooks."""
        self.check(disable_hooks)
        self.backup.mkdir(parents=True, exist_ok=True)
        for src in (self.paths.hooks, self.paths.config_json):
            if src.is_file():
                shutil.copy2(src, self.backup / f"{src.name}.orig")
        hooks = self._hooks()
        manifest = Manifest(
            ours_target=os.readlink(self.paths.plugins / OURS),
            official_data_existed=(self.paths.plugin_data / OFFICIAL).exists(),
            hooks_sha=_sha(self.paths.hooks),
            disabled_hooks={name: hooks[name].get("enabled") for name in disable_hooks},
            config_sha=_sha(self.paths.config_json),
        )
        self._save(manifest)
        self.marker.write_text(json.dumps({"backup": str(self.backup)}), encoding="utf-8")
        if disable_hooks:
            for name in disable_hooks:
                hooks[name]["enabled"] = False
            _write_atomic(self.paths.hooks, (json.dumps(hooks, indent=2) + "\n").encode())
            manifest.hooks_written_sha = _sha(self.paths.hooks)
            self._save(manifest)

    def installed(self) -> Path:
        """The folder `openviking` pointed at before the run: the plugin other sessions keep using."""
        target = Path(self._manifest().ours_target)
        return (target if target.is_absolute() else self.paths.plugins / target).resolve()

    # ---- switching what agy loads ---------------------------------------------------------
    def use_ours(self, root: Path) -> None:
        self._unlink_official()
        _point(self.paths.plugins / OURS, root)

    def use_official(self, root: Path, stand_in: Path) -> None:
        manifest = self._manifest()
        _point(self.paths.plugins / OURS, stand_in)
        manifest.official_linked = True
        self._save(manifest)
        _point(self.paths.plugins / OFFICIAL, root)

    def _unlink_official(self) -> None:
        link = self.paths.plugins / OFFICIAL
        if link.is_symlink():
            link.unlink()

    # ---- putting it back -------------------------------------------------------------------
    @classmethod
    def resume(cls, paths: HostPaths, work: Path) -> Host:
        """The host of an unrestored run, from the marker in `work`."""
        marker = work / ACTIVE
        if not marker.exists():
            raise HostError(f"no unrestored live run in {work}")
        backup = Path(json.loads(marker.read_text(encoding="utf-8"))["backup"])
        return cls(paths, backup, work)

    def restore(self) -> list[str]:
        """Undo every change; returns what is not exactly as before (empty when all is well).

        Each step runs even when an earlier one fails. The marker stays while a change is still in
        place, so `ov-bench live-restore` can try again and no new live run starts on top of it.
        """
        manifest = self._manifest()
        left: list[str] = []  # changes still in place
        notes: list[str] = []  # nothing left to undo, but worth knowing
        for step in (self._restore_link, self._restore_official, self._restore_hooks):
            try:
                left += step(manifest, notes)
            except OSError as exc:
                left.append(f"{step.__name__.removeprefix('_restore_')}: {exc}")
        if _sha(self.paths.config_json) != manifest.config_sha:
            notes.append(f"{self.paths.config_json} changed during the run (left as it is)")
        if not left:
            self.marker.unlink(missing_ok=True)
        return left + notes

    def _restore_link(self, manifest: Manifest, notes: list[str]) -> list[str]:
        ours = self.paths.plugins / OURS
        if ours.exists() and not ours.is_symlink():
            return [f"{ours} is no longer a symlink; it should point at {manifest.ours_target}"]
        if not ours.is_symlink() or os.readlink(ours) != manifest.ours_target:
            _point(ours, manifest.ours_target)
        if os.readlink(ours) != manifest.ours_target:
            return [f"{ours} points at {os.readlink(ours)}, not {manifest.ours_target}"]
        return []

    def _restore_official(self, manifest: Manifest, notes: list[str]) -> list[str]:
        official = self.paths.plugins / OFFICIAL
        if official.exists() and not official.is_symlink():
            return [f"{official} is a folder the run did not make; remove the official plugin by hand"]
        self._unlink_official()
        official_data = self.paths.plugin_data / OFFICIAL
        if manifest.official_linked and not manifest.official_data_existed and official_data.is_dir():
            shutil.rmtree(official_data)
        return []

    def _restore_hooks(self, manifest: Manifest, notes: list[str]) -> list[str]:
        if not manifest.disabled_hooks:
            return []
        now = _sha(self.paths.hooks)
        if now == manifest.hooks_sha:
            return []
        if now is None:
            notes.append(f"{self.paths.hooks} was deleted during the run (left as it is)")
            return []
        if now == manifest.hooks_written_sha:
            _write_atomic(self.paths.hooks, (self.backup / "hooks.json.orig").read_bytes())
            if _sha(self.paths.hooks) == manifest.hooks_sha:
                return []
            return [f"{self.paths.hooks} differs from its backup after the restore"]
        # Someone else rewrote the file during the run: put back only the switches we flipped.
        hooks = self._hooks()
        for name, enabled in manifest.disabled_hooks.items():
            if name in hooks:
                if enabled is None:
                    hooks[name].pop("enabled", None)
                else:
                    hooks[name]["enabled"] = enabled
        _write_atomic(self.paths.hooks, (json.dumps(hooks, indent=2) + "\n").encode())
        notes.append(
            f"{self.paths.hooks} was changed by someone else during the run; only the enabled flags were reset"
        )
        return []

    # ---- files -------------------------------------------------------------------------------
    def _hooks(self) -> dict[str, Any]:
        if not self.paths.hooks.is_file():
            return {}
        data = json.loads(self.paths.hooks.read_text(encoding="utf-8"))
        if not isinstance(data, dict):
            raise HostError(f"{self.paths.hooks} is not a JSON object")
        return data

    def _manifest(self) -> Manifest:
        if self.manifest is None:
            self.manifest = Manifest.model_validate_json((self.backup / MANIFEST).read_text(encoding="utf-8"))
        return self.manifest

    def _save(self, manifest: Manifest) -> None:
        self.manifest = manifest
        (self.backup / MANIFEST).write_text(manifest.model_dump_json(indent=2), encoding="utf-8")
