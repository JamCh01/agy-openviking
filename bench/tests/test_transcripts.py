import json
import re
from pathlib import Path

import pytest

from ov_bench import agy
from ov_bench import transcripts as tr

CREATED_AT = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$")


def test_synthetic_sessions_are_deterministic() -> None:
    a = tr.synthetic("a", seed=7, turns=3, cwd="/w")
    b = tr.synthetic("b", seed=7, turns=3, cwd="/w")
    c = tr.synthetic("c", seed=8, turns=3, cwd="/w")
    assert a.full == b.full
    assert a.short == b.short
    assert a.full != c.full


def test_synthetic_steps_look_like_agy() -> None:
    t = tr.synthetic("s", seed=1, turns=4, cwd="/w")
    steps = t.steps()
    assert [s["step_index"] for s in steps] == list(range(len(steps)))
    assert all(CREATED_AT.match(s["created_at"]) for s in steps)
    assert {s["type"] for s in steps} <= {"USER_INPUT", "PLANNER_RESPONSE", "GENERIC", "CHECKPOINT"}
    assert sum(tr.is_user_prompt(s) for s in steps) == 4
    calls = [c for s in steps for c in s.get("tool_calls", [])]
    assert calls
    assert all(set(c) == {"name", "args"} for c in calls)
    # the last turn leaves a background command running
    assert any(s["status"] == "RUNNING" for s in steps)


def test_cut_points_end_each_turn() -> None:
    t = tr.synthetic("s", seed=2, turns=5, cwd="/w")
    cuts = tr.cut_points(t.full)
    assert len(cuts) == 5
    assert cuts[-1] == len(t.full)
    assert cuts == sorted(cuts)
    for c in cuts[:-1]:
        assert tr.is_user_prompt(json.loads(t.full[c]))


def test_checkpoint_lands_inside_its_turn() -> None:
    t = tr.synthetic("s", seed=4, turns=3, cwd="/w", checkpoint_turn=1)
    ck = tr.checkpoint_index(t.full)
    assert ck is not None
    steps = t.steps()
    assert steps[ck]["type"] == "CHECKPOINT"
    assert steps[ck]["source"] == "SYSTEM"
    users = [i for i, s in enumerate(steps) if tr.is_user_prompt(s)]
    assert users[1] < ck < users[2]
    assert any(s["type"] == "PLANNER_RESPONSE" for s in steps[ck + 1 : users[2]])
    assert tr.checkpoint_index(tr.synthetic("n", seed=4, turns=2, cwd="/w").full) is None


def test_short_transcript_cuts_long_fields_but_never_user_input() -> None:
    long_text = "x" * (tr.SHORT_FIELD_LIMIT + 10)
    steps = [
        agy.user_step(0, long_text),
        {"step_index": 1, "source": "MODEL", "type": "GENERIC", "status": "DONE", "content": long_text},
        {"step_index": 2, "source": "MODEL", "type": "GENERIC", "status": "DONE", "content": "short"},
    ]
    full, short = tr.as_lines(steps)
    cut = [json.loads(line) for line in short]
    assert len(cut[0]["content"]) > tr.SHORT_FIELD_LIMIT
    assert "truncated_fields" not in cut[0]
    assert cut[1]["truncated_fields"] == ["content"]
    assert len(cut[1]["content"]) == tr.SHORT_FIELD_LIMIT
    assert cut[2]["truncated_fields"] == []
    assert json.loads(full[1])["content"] == long_text


def test_subset_keeps_the_steps_of_a_prefix() -> None:
    t = tr.synthetic("s", seed=3, turns=3, cwd="/w")
    prefix = t.full[:7]
    kept = tr.subset(t.short, prefix)
    assert [json.loads(line)["step_index"] for line in kept] == list(range(7))


def test_write_leaves_a_half_written_line(tmp_path: Path) -> None:
    t = tr.synthetic("s", seed=1, turns=2, cwd="/w")
    tr.write(tmp_path, t.full[:3], t.short[:3], partial_tail='{"step_index": 3, "sou')
    text = (tmp_path / "transcript_full.jsonl").read_text(encoding="utf-8")
    assert text.endswith('{"step_index": 3, "sou')
    assert (tmp_path / "transcript.jsonl").read_text(encoding="utf-8") == "".join(t.short[:3])
    tr.append(tmp_path, [agy.user_step(9, "next")])
    last = (tmp_path / "transcript.jsonl").read_text(encoding="utf-8").splitlines()[-1]
    assert json.loads(last)["step_index"] == 9


def test_user_request_text() -> None:
    assert tr.user_request_text("<USER_REQUEST>\n  fix it \n</USER_REQUEST>") == "fix it"
    assert tr.user_request_text(" plain ") == "plain"
    assert tr.user_request_text(None) == ""


def test_nth_user_step() -> None:
    t = tr.synthetic("s", seed=5, turns=3, cwd="/w")
    second = tr.nth_user_step(t.full, 2)
    assert tr.is_user_prompt(second)
    assert second["step_index"] > 0
    with pytest.raises(KeyError):
        tr.nth_user_step(t.full, 4)


def test_secrets_session_holds_secrets_and_look_alikes() -> None:
    t = tr.with_secrets("secrets", seed=5, cwd="/w")
    text = "".join(t.full)
    assert len(t.secrets) == 7
    for value in [*t.secrets, *t.keep]:
        assert json.dumps(value)[1:-1] in text


@pytest.mark.parametrize(("chars", "cjk"), [(2200, False), (8448, False), (10169, False), (1400, True)])
def test_synthetic_prompt_has_the_asked_length(chars: int, cjk: bool) -> None:
    prompt = tr.synthetic_prompt(11, chars, cjk=cjk)
    assert len(prompt) == chars
    assert prompt == tr.synthetic_prompt(11, chars, cjk=cjk)


def _brain(root: Path, cid: str, with_short: bool = True) -> tr.Transcript:
    t = tr.synthetic(cid[:4], seed=1, turns=2, cwd="/w")
    logs = root / cid / ".system_generated" / "logs"
    logs.mkdir(parents=True)
    (logs / "transcript_full.jsonl").write_text("".join(t.full), encoding="utf-8")
    if with_short:
        (logs / "transcript.jsonl").write_text("".join(t.short), encoding="utf-8")
    return t


def test_load_real_by_prefix(tmp_path: Path) -> None:
    t = _brain(tmp_path, "aaaa1111-0000")
    _brain(tmp_path, "aaaa2222-0000", with_short=False)
    loaded = tr.load_real(tmp_path, "aaaa1", cwd="/w")
    assert loaded.full == t.full
    assert loaded.short == t.short
    assert loaded.name == "aaaa1111"
    only_full = tr.load_real(tmp_path, "aaaa2")
    assert only_full.short == only_full.full
    with pytest.raises(KeyError, match="2 conversations"):
        tr.load_real(tmp_path, "aaaa")
    with pytest.raises(KeyError, match="0 conversations"):
        tr.load_real(tmp_path, "bbbb")


def test_load_real_refuses_excluded_conversations(tmp_path: Path) -> None:
    _brain(tmp_path, "cccc3333-0000")
    with pytest.raises(tr.ExcludedTranscript):
        tr.load_real(tmp_path, "cccc3333-0000", exclude=["cccc3333"])
    with pytest.raises(tr.ExcludedTranscript):
        tr.load_real(tmp_path, "cccc", exclude=["cccc3333"])
