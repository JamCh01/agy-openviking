"""Validated inputs (the case file) and the records a run writes."""

from __future__ import annotations

from collections import Counter
from datetime import datetime
from pathlib import Path
from typing import Annotated, Any, Self

from pydantic import AfterValidator, BaseModel, ConfigDict, Field, model_validator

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


def _not_blank(text: str) -> str:
    if not text.strip():
        raise ValueError("must not be empty")
    return text


Text = Annotated[str, AfterValidator(_not_blank)]


class Question(_Strict):
    """A message to agy and the memories recall should inject for it."""

    id: str = Field(pattern=r"^[\w.-]+$", max_length=80, description="a short name; reports print it, never the text")
    question: Text
    expect: list[Text] = Field(min_length=1, description="memory addresses, or the end of their path")
    cwd: str = Field(default="", description="the workspace folder, which tells recall the project")
    note: str = Field(default="", description="for you, such as where the question comes from")


class QuestionFile(_Strict):
    """What `ov-bench quality` asks."""

    questions: list[Question] = Field(min_length=1)

    @model_validator(mode="after")
    def _different_ids(self) -> Self:
        twice = [name for name, count in Counter(q.id for q in self.questions).items() if count > 1]
        if twice:
            raise ValueError(f"question ids used twice: {', '.join(twice)}")
        return self


class PluginInfo(BaseModel):
    name: str
    kind: str
    source: str
    version: str
    root: str
    events: list[str]
    env: dict[str, str] = Field(default_factory=dict)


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
