from pathlib import Path

from ov_bench import agy


def test_payload_points_at_the_conversation(tmp_path: Path) -> None:
    logs = tmp_path / "brain" / "c1" / ".system_generated" / "logs"
    p = agy.pre_invocation("c1", logs, "/w", "hello", 2, 5)
    assert p["transcriptPath"] == str(logs / "transcript.jsonl")
    assert p["artifactDirectoryPath"] == str(tmp_path / "brain" / "c1")
    assert p["hookEventName"] == "PreInvocation"
    assert (p["invocationNum"], p["initialNumSteps"], p["lastUserInput"]) == (2, 5, "hello")
    assert agy.stop("c1", logs, "/w")["terminationReason"] == "NO_TOOL_CALL"


def test_pre_tool_payload() -> None:
    p = agy.pre_tool("read_file", {"Path": "/x"}, "/w")
    assert p["toolCall"]["name"] == "read_file"
    assert p["toolCall"]["args"] == {"Path": "/x"}
    assert p["hookEventName"] == "PreToolUse"


def test_system_step_wraps_injected_text() -> None:
    step = agy.system_step(3, "<openviking-context>x</openviking-context>")
    assert step["type"] == "SYSTEM_MESSAGE"
    assert step["content"].startswith(agy.SYSTEM_PREFIX)
    assert step["content"].endswith("</SYSTEM_MESSAGE>")


def test_blocks() -> None:
    text = '<openviking-context source="compact">a</openviking-context>\n<openviking-recall>b</openviking-recall>'
    assert agy.blocks(text) == [("openviking-context", "compact"), ("openviking-recall", "")]


def test_memories_in_either_layout() -> None:
    xml = '<memory uri="viking://user/u/memories/a.md" type="x">t</memory><memory uri="viking://r/b.md">'
    assert agy.memories(xml) == {"viking://user/u/memories/a.md", "viking://r/b.md"}
    listed = "- [preferences] viking://user/u/memories/p.md: likes tea\n- [entities] viking://user/u/e.md\n"
    assert agy.memories(listed) == {"viking://user/u/memories/p.md", "viking://user/u/e.md"}
    assert agy.memories("") == set()


def test_memory_list_keeps_the_order_and_whole_names() -> None:
    xml = '<memory uri="viking://user/u/memories/b &amp; c.md" type="x">t</memory>\n<memory uri="viking://user/u/a.md">'
    assert agy.memory_list(xml) == ["viking://user/u/memories/b & c.md", "viking://user/u/a.md"]
    listed = (
        "- [preferences] viking://user/u/memories/plan before coding.md: see viking://user/u/other.md\n"
        "- [entities] viking://user/u/memories/a.md\n"
        "- [resources] viking://resources/docs: read a.md first\n"
        "- [entities] viking://user/u/memories/a.md: again\n"
    )
    assert agy.memory_list(listed) == [
        "viking://user/u/memories/plan before coding.md",
        "viking://user/u/memories/a.md",
        "viking://resources/docs",
    ]
    assert agy.memory_list("") == []
