"""The suite interface and registry."""

from __future__ import annotations

from abc import ABC, abstractmethod
from typing import Any, ClassVar, TypeVar

from rich.console import Console
from rich.table import Table

from ov_bench.cases import Cases
from ov_bench.harness import Bench


class Suite(ABC):
    """One scenario: `run` replays it against every plugin, `render` prints its result."""

    name: ClassVar[str]
    summary: ClassVar[str]

    @abstractmethod
    def run(self, bench: Bench, cases: Cases) -> dict[str, Any]:
        """Replay the scenario; the result must be JSON-ready."""

    @abstractmethod
    def render(self, data: dict[str, Any], plugins: list[str], console: Console) -> None:
        """Print the result of `run` as tables."""


REGISTRY: dict[str, type[Suite]] = {}
S = TypeVar("S", bound=type[Suite])


def register(cls: S) -> S:
    if cls.name in REGISTRY:
        raise ValueError(f"suite {cls.name!r} registered twice")
    REGISTRY[cls.name] = cls
    return cls


def table(title: str, *columns: str, numeric_from: int = 1) -> Table:
    t = Table(title=title, title_justify="left", header_style="bold", show_lines=False, pad_edge=False)
    for i, column in enumerate(columns):
        t.add_column(column, justify="right" if i >= numeric_from else "left", overflow="fold")
    return t


def ms(value: float | None) -> str:
    return "-" if value is None else f"{value:,.0f} ms" if value >= 100 else f"{value:.1f} ms"


def yes(flag: bool | None) -> str:
    return "-" if flag is None else ("[green]yes[/]" if flag else "[red]no[/]")
