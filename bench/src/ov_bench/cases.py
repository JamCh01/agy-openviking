"""What the suites replay: synthetic sessions by default, real agy conversations from a case file.

A case file is JSON validated by `ov_bench.models.CaseFile`; every key is optional and falls back
to the synthetic set. See `cases.example.json`. Keep real case files out of git: they name real
conversations and folders.
"""

from __future__ import annotations

from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from ov_bench import agy
from ov_bench import transcripts as tr
from ov_bench.models import CaseFile, ConversationRef, Question

FOLLOW_UP = "Is the previous task finished? Summarize the progress so far and the next step."
PERF_PROMPT = "Search memory: which server is this project deployed to?"
PERF_LINES = 20


@dataclass
class RecallCase:
    id: str
    prompt: str
    cwd: str
    first_step: dict[str, Any]


@dataclass
class Cases:
    recall: list[RecallCase]
    capture: list[tr.Transcript]
    compact: tr.Transcript
    compact_follow_up: str
    outage: tr.Transcript
    perf: tr.Transcript
    perf_prompt: str
    secrets: tr.Transcript
    source: str
    questions: list[Question] = field(default_factory=list)


def _workspace(root: Path, name: str) -> str:
    path = root / name
    (path / "src").mkdir(parents=True, exist_ok=True)
    readme = path / "README.md"
    if not readme.exists():
        readme.write_text(f"# {name}\n\nA folder the benchmark uses as an agy workspace.\n", encoding="utf-8")
    return str(path)


def _head(t: tr.Transcript, lines: int = PERF_LINES) -> tr.Transcript:
    return tr.Transcript("perf", t.full[:lines], tr.subset(t.short, t.full[:lines]), cwd=t.cwd)


def synthetic(workspace: Path) -> Cases:
    app, lib, svc = (_workspace(workspace, n) for n in ("bench-app", "bench-lib", "bench-service"))
    prompts = [
        ("short-en", "How does the upload client retry failed requests?", app),
        ("short-cjk", "搜索一下记忆，看看这个项目部署在哪台服务器上", lib),
        ("mid-2k", tr.synthetic_prompt(11, 2200), svc),
        ("long-8k", tr.synthetic_prompt(12, 8448), app),
        ("long-10k", tr.synthetic_prompt(13, 10169), lib),
        ("cjk-1400", tr.synthetic_prompt(14, 1400, cjk=True), svc),
        ("tiny", "确认", app),
    ]
    medium = tr.synthetic("medium", seed=2, turns=6, cwd=lib)
    return Cases(
        recall=[RecallCase(cid, text, cwd, agy.user_step(0, text)) for cid, text, cwd in prompts],
        capture=[
            tr.synthetic("small", seed=1, turns=1, cwd=app, rounds=(6, 9)),
            medium,
            tr.synthetic("large", seed=3, turns=11, cwd=svc, rounds=(3, 7)),
        ],
        compact=tr.synthetic("compaction", seed=4, turns=3, cwd=svc, rounds=(4, 8), checkpoint_turn=1),
        compact_follow_up=FOLLOW_UP,
        outage=medium,
        perf=_head(medium),
        perf_prompt=PERF_PROMPT,
        secrets=tr.with_secrets("secrets", seed=5, cwd=app),
        source="synthetic",
    )


def load(path: Path, workspace: Path) -> Cases:
    spec = CaseFile.model_validate_json(path.read_text(encoding="utf-8"))
    cases = synthetic(workspace)
    brain = spec.brain.expanduser()

    def real(ref: ConversationRef) -> tr.Transcript:
        t = tr.load_real(brain, ref.conversation, spec.exclude, cwd=ref.cwd)
        t.name = ref.id or t.name
        return t

    if spec.recall is not None:
        cases.recall = []
        for item in spec.recall:
            t = tr.load_real(brain, item.conversation, spec.exclude, cwd=item.cwd)
            step = tr.nth_user_step(t.full, item.nth)
            cases.recall.append(
                RecallCase(item.id, tr.user_request_text(step["content"]), item.cwd, dict(step, step_index=0))
            )
    if spec.capture is not None:
        cases.capture = [real(item) for item in spec.capture]
    if spec.compact is not None:
        cases.compact = real(
            ConversationRef(conversation=spec.compact.conversation, cwd=spec.compact.cwd, id=spec.compact.id)
        )
        if tr.checkpoint_index(cases.compact.full) is None:
            raise ValueError(f"compact conversation {spec.compact.conversation} has no CHECKPOINT step")
        cases.compact_follow_up = spec.compact.follow_up or FOLLOW_UP
    if spec.outage is not None:
        cases.outage = real(spec.outage)
    if spec.perf is not None:
        perf = real(ConversationRef(conversation=spec.perf.conversation, cwd=spec.perf.cwd, id=spec.perf.id))
        cases.perf = _head(perf)
        cases.perf_prompt = spec.perf.prompt or PERF_PROMPT
    cases.source = str(path)
    return cases
