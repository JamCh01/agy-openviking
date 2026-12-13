import json
from collections.abc import Mapping
from pathlib import Path

import pytest
from pydantic import ValidationError

from ov_bench import cases as case_mod
from ov_bench import transcripts as tr
from ov_bench.models import CaseFile


def test_case_file_defaults() -> None:
    spec = CaseFile.model_validate_json("{}")
    assert spec.exclude == []
    assert spec.recall is None
    assert str(spec.brain).endswith("antigravity-cli/brain")


@pytest.mark.parametrize(
    "body",
    [
        {"surprise": 1},
        {"recall": [{"conversation": "abcd1234", "nth": 1}]},  # a recall case needs an id
        {"recall": [{"id": "x", "conversation": "abcd1234", "nth": 0}]},
        {"capture": [{"conversation": "ab"}]},  # too short to be a useful prefix
        {"compact": {"conversation": "abcd1234", "unknown": True}},
    ],
)
def test_case_file_rejects(body: dict[str, object]) -> None:
    with pytest.raises(ValidationError):
        CaseFile.model_validate(body)


def test_example_case_file_is_valid() -> None:
    example = Path(__file__).resolve().parents[1] / "cases.example.json"
    spec = CaseFile.model_validate_json(example.read_text(encoding="utf-8"))
    assert spec.recall is not None
    assert spec.exclude


def test_synthetic_cases_cover_every_suite(tmp_path: Path) -> None:
    cases = case_mod.synthetic(tmp_path)
    lengths = {c.id: len(c.prompt) for c in cases.recall}
    assert lengths["long-8k"] == 8448
    assert lengths["long-10k"] == 10169
    assert len(cases.capture) == 3
    assert tr.checkpoint_index(cases.compact.full) is not None
    assert len(tr.cut_points(cases.outage.full)) >= 5
    assert cases.secrets.secrets
    assert cases.source == "synthetic"
    for case in cases.recall:
        assert Path(case.cwd, "README.md").is_file()


def _conversation(brain: Path, cid: str, t: tr.Transcript) -> None:
    logs = brain / cid / ".system_generated" / "logs"
    logs.mkdir(parents=True)
    (logs / "transcript_full.jsonl").write_text("".join(t.full), encoding="utf-8")
    (logs / "transcript.jsonl").write_text("".join(t.short), encoding="utf-8")


@pytest.fixture
def brain(tmp_path: Path) -> Path:
    root = tmp_path / "brain"
    _conversation(root, "aaaa0000-1111", tr.synthetic("a", seed=1, turns=6, cwd="/w"))
    _conversation(root, "bbbb0000-2222", tr.synthetic("b", seed=2, turns=3, cwd="/w", checkpoint_turn=1))
    _conversation(root, "cccc0000-3333", tr.synthetic("c", seed=3, turns=2, cwd="/w"))
    return root


def _case_file(tmp_path: Path, body: Mapping[str, object]) -> Path:
    path = tmp_path / "cases.json"
    path.write_text(json.dumps(body), encoding="utf-8")
    return path


def test_load_real_cases(tmp_path: Path, brain: Path) -> None:
    body = {
        "brain": str(brain),
        "exclude": ["cccc0000"],
        "recall": [{"id": "second", "conversation": "aaaa0000", "nth": 2, "cwd": "/w"}],
        "capture": [{"id": "big", "conversation": "aaaa0000"}],
        "compact": {"conversation": "bbbb0000", "follow_up": "next?"},
        "outage": {"conversation": "aaaa0000"},
    }
    cases = case_mod.load(_case_file(tmp_path, body), tmp_path / "ws")
    assert [c.id for c in cases.recall] == ["second"]
    second = tr.nth_user_step(tr.load_real(brain, "aaaa0000").full, 2)
    assert cases.recall[0].prompt == tr.user_request_text(second["content"])
    assert cases.recall[0].first_step["step_index"] == 0
    assert [t.name for t in cases.capture] == ["big"]
    assert cases.compact_follow_up == "next?"
    assert len(cases.perf.full) == case_mod.PERF_LINES  # not given: stays synthetic
    assert cases.source.endswith("cases.json")


def test_load_refuses_an_excluded_conversation(tmp_path: Path, brain: Path) -> None:
    body = {"brain": str(brain), "exclude": ["cccc0000"], "outage": {"conversation": "cccc0000-3333"}}
    with pytest.raises(tr.ExcludedTranscript):
        case_mod.load(_case_file(tmp_path, body), tmp_path / "ws")


def test_compaction_case_needs_a_checkpoint(tmp_path: Path, brain: Path) -> None:
    body = {"brain": str(brain), "compact": {"conversation": "aaaa0000"}}
    with pytest.raises(ValueError, match="CHECKPOINT"):
        case_mod.load(_case_file(tmp_path, body), tmp_path / "ws")
