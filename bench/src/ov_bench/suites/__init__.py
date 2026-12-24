"""Benchmark suites, in the order `ov-bench run` runs them."""

from __future__ import annotations

from ov_bench.suites import capture, compact, guard, mcp, outage, perf, quality, recall, redaction, switch
from ov_bench.suites.base import REGISTRY, Suite

ORDER = [m.SUITE.name for m in (guard, recall, perf, mcp, capture, compact, outage, switch, redaction)]
QUALITY = quality.SUITE.name  # needs a question file and a real server, so `ov-bench quality` runs it


def get(name: str) -> Suite:
    try:
        return REGISTRY[name]()
    except KeyError:
        raise KeyError(f"unknown suite {name!r}; known: {', '.join(ORDER)}") from None


__all__ = ["ORDER", "QUALITY", "REGISTRY", "Suite", "get"]
