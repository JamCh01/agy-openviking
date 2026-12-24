"""`ov-bench quality`: which expected memories each plugin injects, measured with a fake plugin and server."""

import io
import json
import re
import shlex
import sys
import time
from collections.abc import Iterator
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any, cast
from urllib.parse import parse_qs, urlsplit

import pytest
from pydantic import ValidationError
from rich.console import Console
from typer.testing import CliRunner

from ov_bench import cases as case_mod
from ov_bench import cli, plugins, report
from ov_bench.harness import Bench, Options
from ov_bench.models import Question, QuestionFile
from ov_bench.paths import Paths
from ov_bench.plugins import Plugin
from ov_bench.suites import quality
from tests.conftest import UPSTREAM_KEY, serving

HOSTS = "viking://user/u/memories/entities/hosts.md"
BACKUP = "viking://user/u/memories/entities/backup plan.md"
STYLE = "viking://user/u/peers/app/memories/preferences/style.md"
OTHER = "viking://user/u/memories/events/other.md"
GONE = "viking://user/u/memories/entities/gone.md"


# ---- pure parts -----------------------------------------------------------------------------
@pytest.mark.parametrize(
    ("uri", "expected"),
    [
        (HOSTS, "viking://~/memories/entities/hosts.md"),
        (STYLE, "viking://~/peers/app/memories/preferences/style.md"),
        ("viking://~/memories/entities/hosts.md", "viking://~/memories/entities/hosts.md"),
        ("viking://user/memories/entities/hosts.md", "viking://~/memories/entities/hosts.md"),
        ("viking://user/memories/memories/entities/hosts.md", "viking://~/memories/entities/hosts.md"),
        (" viking://resources/docs/ ", "viking://resources/docs"),
    ],
)
def test_canonical_addresses_have_no_user(uri: str, expected: str) -> None:
    assert quality.canonical(uri) == expected


@pytest.mark.parametrize(
    ("expected", "uri", "same"),
    [
        ("viking://~/memories/entities/hosts.md", HOSTS, True),
        ("viking://user/someone/memories/entities/hosts.md", HOSTS, True),
        ("viking://~/peers/app/memories/entities/hosts.md", HOSTS, False),
        ("entities/hosts.md", HOSTS, True),
        ("/hosts.md", HOSTS, True),
        ("osts.md", HOSTS, False),
        ("entities", HOSTS, False),
    ],
)
def test_an_expected_memory_is_an_address_or_the_end_of_its_path(expected: str, uri: str, same: bool) -> None:
    assert quality.matches(expected, uri) is same


def test_places_count_from_one() -> None:
    injected = [quality.canonical(u) for u in (OTHER, HOSTS, BACKUP)]
    assert quality.places(["entities/hosts.md", GONE, OTHER], injected) == [2, None, 1]
    assert quality.places([HOSTS], []) == [None]


def row(qid: str, found: dict[str, list[int | None]], error: str = "", **fields: Any) -> dict[str, Any]:
    done = {
        name: {"rc": 0, "timed_out": False, "ms": 100.0, "chars": 50, "memories": ["m"] * 4, "places": p} | fields
        for name, p in found.items()
    }
    return {"id": qid, "chars": 9, "server_error": error, "plugins": done}


def test_score() -> None:
    rows = [
        row("a", {"head": [3, 1], "base": [None, None]}),
        row("b", {"head": [None, 4], "base": [2, 1]}),
        row("c", {"head": [None], "base": [None]}, ms=300.0, chars=150, timed_out=True, rc=None),
    ]
    head = quality.score(rows, "head")
    assert (head.expected, head.found, head.any, head.all) == (5, 3, 2, 1)
    assert head.first == 2.5  # the first expected memory is at 1 and at 4; the question without one does not count
    assert head.mrr == round((1 + 1 / 4 + 0) / 3, 3)
    assert (head.ms["median"], head.chars, head.memories, head.hook_failures) == (100.0, 50, 4, 1)
    base = quality.score(rows, "base")
    assert (base.found, base.any, base.all, base.first) == (2, 1, 1, 1)
    assert quality.score(rows[2:], "base").first is None


def test_question_files_are_checked() -> None:
    good = {"id": "a", "question": "where?", "expect": ["hosts.md"]}
    assert QuestionFile.model_validate({"questions": [good]}).questions[0].cwd == ""
    for bad, message in (
        ({"questions": []}, "at least 1"),
        ({"questions": [good, good]}, "used twice: a"),
        ({"questions": [good | {"expect": []}]}, "at least 1"),
        ({"questions": [good | {"expect": [" "]}]}, "empty"),
        ({"questions": [good | {"question": " \n"}]}, "empty"),
        ({"questions": [good | {"expected": ["x"]}]}, "xpected"),
        ({"questions": [good | {"id": "a\nb"}]}, "id"),
    ):
        with pytest.raises(ValidationError, match=message):
            QuestionFile.model_validate(bad)


# ---- a server with memories, and a plugin that asks it ------------------------------------------
@dataclass
class Memories:
    url: str
    answers: dict[str, Any] = field(default_factory=dict)  # by query: addresses, an HTTP status or seconds to wait
    seen: list[tuple[str, Any]] = field(default_factory=list)
    has_stat: bool = True  # an older server has no such endpoint

    @property
    def queries(self) -> list[str]:
        return [what["query"] for path, what in self.seen if path.startswith("/api/v1/search/")]


class _Server(ThreadingHTTPServer):
    daemon_threads = True
    memories: Memories


class _Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, format: str, *args: Any) -> None:
        """Quiet."""

    def _send(self, status: int, payload: Any) -> None:
        data = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self) -> None:
        url = urlsplit(self.path)
        uri = parse_qs(url.query)["uri"][0]
        state = cast(_Server, self.server).memories
        state.seen.append((url.path, uri))
        if not state.has_stat:
            self._send(404, {"detail": "Not Found"})
        elif uri == GONE:
            self._send(404, {"status": "error", "error": {"code": "NOT_FOUND", "message": "gone"}})
        else:
            self._send(200, {"status": "ok"})

    def do_POST(self) -> None:
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        state = cast(_Server, self.server).memories
        state.seen.append((self.path, body))
        answer = state.answers.get(body["query"], [])
        if isinstance(answer, int):
            self._send(answer, {"status": "error", "error": {"code": "UNAVAILABLE", "message": "busy"}})
            return
        if isinstance(answer, float):
            time.sleep(answer)
            answer = [HOSTS]
        entries = [{"uri": uri} for uri in answer][: body["limit"]]
        self._send(200, {"status": "ok", "result": {"entries": entries}})


@pytest.fixture
def memories() -> Iterator[Memories]:
    server = _Server(("127.0.0.1", 0), _Handler)
    server.memories = Memories(f"http://127.0.0.1:{server.server_address[1]}")
    with serving(server):
        yield server.memories


RECALL_HOOK = r"""
import html, json, os, pathlib, sys, urllib.request

prompt = json.load(sys.stdin)["lastUserInput"]
if "#nomem" in prompt:
    sys.exit()
conf = json.loads((pathlib.Path(os.environ["HOME"]) / ".openviking" / "ovcli.conf").read_text())
limit = int(os.environ.get("OPENVIKING_RECALL_LIMIT", "10"))
body = json.dumps({"query": prompt, "limit": limit, "session_id": "agy-x"}).encode()
request = urllib.request.Request(conf["url"] + "/api/v1/search/search", body, {"Content-Type": "application/json"})
try:
    with urllib.request.urlopen(request, timeout=0.5) as reply:
        found = [e["uri"] for e in json.load(reply)["result"]["entries"]]
except OSError:
    found = []
text = "\n".join(f'<memory uri="{html.escape(uri)}">\nx\n</memory>' for uri in found)
print(json.dumps({"injectSteps": [{"systemMessage": {"systemMessage": text}}]} if text else {}))
"""


def recall_plugin(root: Path, name: str) -> Plugin:
    """A plugin whose PreInvocation hook searches for the prompt and injects what it gets."""
    if not root.exists():
        (root / "scripts").mkdir(parents=True)
        (root / ".antigravity-plugin").mkdir()
        (root / "scripts" / "hook.py").write_text(RECALL_HOOK, encoding="utf-8")
        hook = {"type": "command", "command": f"{shlex.quote(sys.executable)} -I ./scripts/hook.py", "timeout": 5}
        (root / "hooks.json").write_text(json.dumps({"fake": {"PreInvocation": [hook]}}), encoding="utf-8")
        mcp = {"mcpServers": {"fake": {"command": "true"}}}
        (root / "mcp_config.json").write_text(json.dumps(mcp), encoding="utf-8")
        (root / ".antigravity-plugin" / "plugin.json").write_text('{"version": "9.9.9"}', encoding="utf-8")
    return plugins.load_ov_agy(name, root, "test")


@pytest.fixture
def key_file(tmp_path: Path) -> Path:
    path = tmp_path / "ovcli.conf"
    path.write_text(json.dumps({"api_key": UPSTREAM_KEY}), encoding="utf-8")
    return path


@pytest.fixture
def bench(tmp_path: Path, memories: Memories, key_file: Path) -> Iterator[Bench]:
    options = Options(upstream=memories.url, key_file=str(key_file), env={"narrow": {"OPENVIKING_RECALL_LIMIT": "1"}})
    both = [recall_plugin(tmp_path / "plugin", name) for name in ("wide", "narrow")]
    b = Bench(Paths(tmp_path / "work", tmp_path), both, options, "t1", Console(file=io.StringIO()))
    b.start()
    try:
        yield b
    finally:
        b.close()


def ask(bench: Bench, *questions: Question) -> dict[str, Any]:
    cases = case_mod.synthetic(bench.workspace)
    cases.questions = list(questions)
    return json.loads(json.dumps(quality.QualitySuite().run(bench, cases)))  # type: ignore[no-any-return]


def question(qid: str, text: str, *expect: str) -> Question:
    return Question(id=qid, question=text, expect=list(expect))


def plain(text: str) -> str:
    """The cells of printed tables, with spaces between them."""
    return re.sub(r"[│ ]+", " ", text)


def rendered(data: dict[str, Any], names: list[str]) -> str:
    buf = io.StringIO()
    quality.QualitySuite().render(data, names, Console(file=buf, width=200, color_system=None))
    return plain(buf.getvalue())


def test_every_plugin_gets_the_same_questions(bench: Bench, memories: Memories) -> None:
    memories.answers = {"where does it run?": [OTHER, HOSTS, BACKUP], "how do I write?": [STYLE]}
    data = ask(
        bench,
        question("hosts", "where does it run?", "entities/hosts.md", BACKUP, GONE),
        question("style", "how do I write?", STYLE),
        question("nothing", "what else?", HOSTS),
        question("old", "is it gone?", GONE),
    )
    assert data["stopped"] is None
    assert [r["id"] for r in data["questions"]] == ["hosts", "style", "nothing"]
    hosts, style, nothing = data["questions"]
    assert hosts["expect"] == ["entities/hosts.md", BACKUP]
    assert hosts["plugins"]["wide"]["memories"] == [quality.canonical(u) for u in (OTHER, HOSTS, BACKUP)]
    assert hosts["plugins"]["wide"]["places"] == [2, 3]
    assert hosts["plugins"]["narrow"]["places"] == [None, None]
    assert [style["plugins"][n]["places"] for n in ("wide", "narrow")] == [[1], [1]]
    assert [nothing["plugins"][n]["places"] for n in ("wide", "narrow")] == [[None], [None]]
    # Memories the server no longer has do not count, and a question without any other is not asked.
    assert data["gone"] == [quality.canonical(GONE)]
    assert data["not_asked"] == ["old"]
    # One search after the other, each round starting with another plugin, and without a session.
    searches = [what for path, what in memories.seen if path == "/api/v1/search/search"]
    assert [(s["query"], s["limit"]) for s in searches] == [
        ("where does it run?", 10),
        ("where does it run?", 1),
        ("how do I write?", 1),
        ("how do I write?", 10),
        ("what else?", 10),
        ("what else?", 1),
    ]
    assert all("session_id" not in s for s in searches)
    looked_up = sorted(what for path, what in memories.seen if path == "/api/v1/fs/stat")
    assert looked_up == sorted({BACKUP, GONE, STYLE, HOSTS})  # each address once; the end of a path is not looked up


def test_the_report_names_questions_but_never_their_text(bench: Bench, memories: Memories) -> None:
    memories.answers = {"where does it run?": [OTHER, HOSTS, BACKUP], "how do I write?": [STYLE]}
    data = ask(
        bench,
        question("hosts", "where does it run?", HOSTS, BACKUP),
        question("style", "how do I write?", STYLE),
        question("old", "is it gone?", GONE),
    )
    text = rendered(data, ["wide", "narrow"])
    assert "2 questions, 3 expected memories" in text
    for line in (
        "Expected memories injected 3 (100%) 1 (33%)",
        "Questions with at least one 2 1",
        "Questions with all of them 2 1",
        "Place of the first one, median 1.5 1",
        "Mean reciprocal rank 0.75 0.50",
        "Memories injected, median 2 1",
    ):
        assert line in text
    assert "hosts 2 of 2, first at 2 0 of 2" in text
    assert "style" not in text  # both found the same
    assert "1 expected memory is no longer on the server" in text
    assert "not asked: old" in text
    for private in ("where does it run", "how do I write", "is it gone"):
        assert private not in text
        assert private not in json.dumps(data)
    alone = rendered(data, ["narrow"])
    assert "hosts 0 of 2" in alone  # with one plugin, the questions it did not answer in full


def test_a_question_the_server_failed_counts_for_no_plugin(bench: Bench, memories: Memories) -> None:
    memories.answers = {"a": [HOSTS], "b": 503, "c": 404, "d": [HOSTS]}
    data = ask(bench, *(question(f"q-{x}", x, HOSTS) for x in "abcd"))
    assert [r["server_error"] for r in data["questions"]] == ["", "HTTP 503", "", ""]
    # The other plugin's search would only have added to the load.
    assert memories.queries == ["a", "a", "b", "c", "c", "d", "d"]
    assert data["stopped"] is None
    text = rendered(data, ["wide", "narrow"])
    assert "3 questions, 3 expected memories" in text  # the 404 is an answer: the plugin found nothing
    assert "left out because the server failed: q-b (HTTP 503)" in text
    assert "wide: no search was answered for 1 of 3 questions (HTTP 404)" in text


def test_a_wrong_key_is_no_bad_quality(bench: Bench, memories: Memories) -> None:
    memories.answers = {"a": 401, "b": 403, "c": 401, "d": [HOSTS]}
    data = ask(bench, *(question(f"q-{x}", x, HOSTS) for x in "abcd"))
    assert memories.queries == ["a", "b", "c"]
    assert "HTTP 401" in data["stopped"]


def test_a_plugin_that_does_not_search(bench: Bench, memories: Memories) -> None:
    memories.answers = {"where?": [HOSTS], "#nomem where?": [HOSTS]}
    data = ask(bench, question("open", "where?", HOSTS), question("private", "#nomem where?", HOSTS))
    text = rendered(data, ["wide", "narrow"])
    assert memories.queries == ["where?", "where?"]
    assert "wide: no search was answered for 1 of 2 questions (none was sent)" in text


def test_a_server_without_stat_has_every_memory(bench: Bench, memories: Memories) -> None:
    memories.has_stat = False
    memories.answers = {"a": [HOSTS]}
    data = ask(bench, question("a", "a", HOSTS))
    assert data["gone"] == []
    assert data["questions"][0]["plugins"]["wide"]["places"] == [1]


def test_the_run_stops_when_the_server_keeps_failing(bench: Bench, memories: Memories) -> None:
    memories.answers = {"a": 503, "b": 429, "c": [HOSTS], "d": 503, "e": 503, "f": 500, "g": [HOSTS]}
    data = ask(bench, *(question(f"q-{x}", x, HOSTS) for x in "abcdefg"))
    assert memories.queries == ["a", "b", "c", "c", "d", "e", "f"]
    assert "3 questions in a row" in data["stopped"]
    assert "stopped early" in rendered(data, ["wide", "narrow"])


def test_a_search_the_plugin_gave_up_on_is_still_waited_for(bench: Bench, memories: Memories) -> None:
    memories.answers = {"slow": 2.0}
    bench.plugins = bench.plugins[:1]
    result = ask(bench, question("slow", "slow", HOSTS))["questions"][0]["plugins"]["wide"]
    assert result["places"] == [None]  # the hook had stopped waiting
    assert [s["status"] for s in result["searches"]] == [200]
    assert result["searches"][0]["ms"] >= 1900
    assert result["ms"] < 1900


def test_quality_needs_a_server(tmp_path: Path) -> None:
    b = Bench(Paths(tmp_path / "work", tmp_path), [], Options(), "t1", Console(file=io.StringIO()))
    with pytest.raises(RuntimeError, match="ov-bench quality"):
        ask(b, question("a", "a", HOSTS))


# ---- the command -----------------------------------------------------------------------------
@dataclass
class Command:
    tmp: Path
    server: Memories
    key_file: Path

    def write(self, *questions: dict[str, Any]) -> Path:
        path = self.tmp / "questions.json"
        path.write_text(json.dumps({"questions": list(questions)}), encoding="utf-8")
        return path

    def run(self, questions: Path, *args: str) -> tuple[int, str]:
        command = ["quality", str(questions), "--upstream", self.server.url, "--key-file", str(self.key_file)]
        result = CliRunner().invoke(cli.app, [*command, "--work", str(self.tmp / "work"), *args])
        return result.exit_code, result.output


@pytest.fixture
def command(tmp_path: Path, memories: Memories, key_file: Path, monkeypatch: pytest.MonkeyPatch) -> Command:
    monkeypatch.setattr(cli, "out", Console(width=200, color_system=None))
    monkeypatch.setattr(cli, "err", Console(width=200, color_system=None, stderr=True))

    def build(specs: list[str], paths: Paths) -> list[Plugin]:
        return [recall_plugin(tmp_path / "plugin", plugins.parse_spec(spec)[0]) for spec in specs]

    monkeypatch.setattr(cli, "_build_all", build)
    return Command(tmp_path, memories, key_file)


def test_the_command_compares_two_settings_and_saves_the_run(command: Command) -> None:
    command.server.answers = {"where does it run?": [OTHER, HOSTS]}
    path = command.write({"id": "hosts", "question": "where does it run?", "expect": [HOSTS], "cwd": str(command.tmp)})
    settings = ("--env", "narrow:OPENVIKING_RECALL_LIMIT=1", "--env", "narrow:OPENVIKING_RECALL_REWRITE=a=b")
    code, text = command.run(path, "-p", "wide=worktree", "-p", "narrow=worktree", *settings, "--tag", "q1")
    assert code == 0, text
    assert "hosts 1 of 1, first at 2 0 of 1" in plain(text)
    assert "OPENVIKING_RECALL_LIMIT=1 OPENVIKING_RECALL_REWRITE=a=b" in text
    assert "where does it run" not in text
    assert UPSTREAM_KEY not in text
    run_dir = command.tmp / "work" / "runs" / "q1"
    meta = report.load_meta(run_dir)
    assert meta.suites == ["quality"]
    assert meta.cases == str(path)
    assert [p.env for p in meta.plugins] == [
        {},
        {"OPENVIKING_RECALL_LIMIT": "1", "OPENVIKING_RECALL_REWRITE": "a=b"},
    ]
    record = report.load_record(run_dir, "quality")
    assert record is not None
    assert record.error is None
    result = CliRunner().invoke(cli.app, ["report", "q1", "--work", str(command.tmp / "work")])
    assert result.exit_code == 0
    assert "hosts 1 of 1, first at 2 0 of 1" in plain(result.output)


def test_the_command_fails_when_it_stopped_early(command: Command) -> None:
    command.server.answers = dict.fromkeys("abcd", 503)
    path = command.write(*({"id": x, "question": x, "expect": [HOSTS]} for x in "abcd"))
    code, text = command.run(path, "--tag", "q1")
    assert code == 1
    assert "3 questions in a row" in text
    assert report.load_record(command.tmp / "work" / "runs" / "q1", "quality") is not None


@pytest.mark.parametrize(
    ("fields", "args", "message"),
    [
        ({}, ["--env", "head"], "is not NAME:KEY=VALUE"),
        ({}, ["--env", "head:OPENVIKING_RECALL_LIMIT"], "is not NAME:KEY=VALUE"),
        ({}, ["--env", "other:OPENVIKING_RECALL_LIMIT=1"], "no plugin is named other"),
        ({}, ["--env", "head:OPENVIKING_URL=http://127.0.0.1:1"], "OPENVIKING_URL"),
        ({}, ["--env", "head:OPENVIKING_API_KEY=typed-value"], "OPENVIKING_API_KEY"),
        ({}, ["--env", "OPENVIKING_API_KEY=typed-value"], "is not NAME:KEY=VALUE"),
        ({}, ["--env", "other:OPENVIKING_API_KEY=typed-value"], "no plugin is named other"),
        ({}, ["--env", "head:OPENVIKING_PLUGIN_DATA=/x"], "OPENVIKING_PLUGIN_DATA"),
        ({}, ["--env", "head:PATH=/x"], "PATH"),
        ({"cwd": "/no/such/folder"}, [], "a: no folder"),
        ({"cwd": "."}, [], "a: no folder"),  # the hook runs in the plugin's folder
        ({"expect": []}, [], "expect"),
        ({}, ["--tag", "latest"], "cannot be 'latest'"),
        ({}, ["--upstream", "ov.example.test"], "http:// or https://"),
    ],
)
def test_the_command_rejects(command: Command, fields: dict[str, Any], args: list[str], message: str) -> None:
    path = command.write({"id": "a", "question": "a private question", "expect": [HOSTS]} | fields)
    code, text = command.run(path, *args)
    assert code == 2
    assert message in text
    assert "a private question" not in text
    assert "typed-value" not in text  # it may be a key
    assert not (command.tmp / "work" / "runs").exists()
    assert command.server.seen == []


def test_a_problem_with_the_file_quotes_no_question(command: Command) -> None:
    question = {"id": "a", "question": "a private question", "expect": [HOSTS]}
    for questions, message in (
        ([question, question], "used twice: a"),
        ([question | {"id": "b", "question": ["a private question"]}], "questions.0.question"),
    ):
        code, text = command.run(command.write(*questions))
        assert code == 2
        assert message in text
        assert "private question" not in text


def test_the_example_file_is_valid() -> None:
    example = Path(__file__).resolve().parents[1] / "questions.example.json"
    assert QuestionFile.model_validate_json(example.read_text(encoding="utf-8")).questions
