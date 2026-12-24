import json

import pytest

from ov_bench import suites
from ov_bench.harness import HookResult, rotate
from ov_bench.live import plan as live_plan  # registers the live suite
from ov_bench.suites import capture, guard, perf, recall, redaction


def test_registry_matches_the_run_order() -> None:
    assert (live_plan.SUITE, suites.QUALITY) == ("live", "quality")
    assert {"live", "quality"} <= set(suites.REGISTRY)
    assert sorted(suites.ORDER) == sorted(set(suites.REGISTRY) - {"live", "quality"})  # these have their own commands
    assert suites.ORDER[0] == "guard"
    for name in suites.ORDER:
        suite = suites.get(name)
        assert suite.name == name
        assert suite.summary
    with pytest.raises(KeyError, match="unknown suite"):
        suites.get("nosuch")


def test_rotate() -> None:
    assert rotate(["a", "b", "c"], 0) == ["a", "b", "c"]
    assert rotate(["a", "b", "c"], 4) == ["b", "c", "a"]
    assert rotate([], 3) == []


def test_hook_result_injected_text() -> None:
    steps = [{"systemMessage": {"systemMessage": "one"}}, {"systemMessage": {"systemMessage": "two"}}]
    assert HookResult(0, 1.0, json.dumps({"injectSteps": steps}), "").injected() == "one\ntwo"
    assert HookResult(0, 1.0, "", "").injected() == ""
    assert HookResult(0, 1.0, "not json", "").json == "<invalid json>"


@pytest.mark.parametrize(
    ("stdout", "expected"),
    [
        ("", ("(no output)", "")),
        ("{oops", ("(invalid JSON)", "")),
        ("{}", ("{}", "")),
        ('{"decision": "deny", "reason": "no\\nuse read"}', ("deny", "use read")),
        ('{"decision": "allow"}', ("allow", "")),
    ],
)
def test_guard_answer(stdout: str, expected: tuple[str, str]) -> None:
    assert guard.answer(stdout) == expected


def test_guard_cases_expect_denials_for_viking_uris_only() -> None:
    for title, _tool, args, deny in guard.CASES:
        if args is None:
            assert not deny
            continue
        text = json.dumps(args).lower()
        if deny:
            assert "viking://" in text, title


def test_perf_stats() -> None:
    s = perf.stats([5.0, 1.0, 3.0, 2.0, 4.0, 10.0, 6.0, 7.0, 8.0, 9.0])
    assert s == {"median": 5.5, "p90": 9.0, "min": 1.0, "max": 10.0, "n": 10}


def test_recall_jaccard() -> None:
    assert recall.jaccard(set(), set()) == 1.0
    assert recall.jaccard({"a", "b"}, {"b", "c"}) == 0.33


def test_capture_summary_and_signature() -> None:
    msgs = [
        {"role": "user", "turn_id": "t1", "created_at": "x", "parts": [{"type": "text", "text": "hello"}]},
        {
            "role": "assistant",
            "turn_id": "t1",
            "parts": [
                {"type": "text", "text": "ok"},
                {
                    "type": "tool",
                    "tool_id": "c1",
                    "tool_name": "read_file",
                    "tool_status": "completed",
                    "tool_output": "12345",
                },
            ],
        },
        {"role": "assistant", "turn_id": "t1", "parts": [{"type": "text", "text": "again"}]},
    ]
    s = capture.summarize(msgs)
    assert s["messages"] == 3
    assert s["parts"] == {"text": 3, "tool": 1}
    assert s["tool_output_chars"] == 5
    assert s["with_created_at"] == 1
    assert s["duplicate_turn_role"] == {"t1:assistant": 2}
    assert capture.signature(msgs[1]) == ("assistant", "t1", (("text", "ok"), ("tool", "c1")))


def test_redaction_matches_text_inside_json() -> None:
    sent = json.dumps([{"parts": [{"text": 'x = form.get("password")\nnext'}]}], ensure_ascii=False)
    assert redaction.contains(sent, 'form.get("password")')
    assert redaction.contains(sent, "x = form")
    assert not redaction.contains(sent, "form.get('password')")
