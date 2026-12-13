"""Validated inputs (the case file) and the records a run writes."""

from __future__ import annotations

from datetime import datetime
from pathlib import Path
from typing import Any

from pydantic import BaseModel, ConfigDict, Field

SCHEMA_VERSION = 1


class _Strict(BaseModel):
    model_config = ConfigDict(extra="forbid")


class _Ref(_Strict):
    conversation: str = Field(min_length=4, description="agy conversation id or a unique prefix of it")
    cwd: str = Field("", description="the workspace folder the session ran in")


class ConversationRef(_Ref):
    id: str | None = Field(None, description="a short name for reports")


class RecallRef(_Ref):
    id: str = Field(description="a short name for reports")
    nth: int = Field(1, ge=1, description="which user prompt of the conversation to replay")


class CompactRef(ConversationRef):
    follow_up: str | None = Field(None, description="the user's next prompt after the compaction")


class PerfRef(ConversationRef):
    prompt: str | None = None


class CaseFile(_Strict):
    """Real agy conversations to replay instead of the synthetic ones; every key is optional."""

    brain: Path = Path("~/.gemini/antigravity-cli/brain")
    exclude: list[str] = Field(default_factory=list, description="conversation id prefixes never to load")
    recall: list[RecallRef] | None = None
    capture: list[ConversationRef] | None = None
    compact: CompactRef | None = None
    outage: ConversationRef | None = None
    perf: PerfRef | None = None


class PluginInfo(BaseModel):
    name: str
    kind: str
    source: str
    version: str
    root: str
    events: list[str]


class RunMeta(BaseModel):
    schema_version: int = SCHEMA_VERSION
    tag: str
    created: datetime
    tool_version: str
    repo_commit: str | None
    plugins: list[PluginInfo]
    suites: list[str]
    cases: str
    upstream: str | None = None
    settings_from: str | None = None
    redact: bool = False
    rounds: int = 0
    python: str
    platform: str
    load_before: list[float]
    load_after: list[float] | None = None
    finished: datetime | None = None


class SuiteRecord(BaseModel):
    schema_version: int = SCHEMA_VERSION
    suite: str
    started: datetime
    finished: datetime
    plugins: list[str]
    data: dict[str, Any] = Field(default_factory=dict)
    error: str | None = None
