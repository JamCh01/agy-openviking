# ov-agy bench

`ov-bench` replays agy hook payloads against ov-agy builds and the official OpenViking agent-hook
plugin. It compares what each one sends to OpenViking, what it injects into the conversation, and
how long its hooks take. It is how the before and after numbers for ov-agy changes are measured.

```sh
cd bench
uv sync
uv run ov-bench suites                      # what can run
uv run ov-bench fetch-official              # optional: the official plugin, for comparison
uv run ov-bench run -p head=worktree -p base=git:main -p official=official
uv run ov-bench report                      # print the latest run again
```

It needs Rust (to build ov-agy), git, and Node.js if `official` is among the plugins. Nothing
`ov-bench run` runs touches `~/.gemini`, `~/.openviking` or the checkout's `target/` folder, which
agy may be running from. `ov-bench live` is the exception: it changes agy's configuration for the
length of a run (see [Live runs](#live-runs-in-the-real-agy-ov-bench-live)).

## How a run works

- **Plugins as agy runs them.** Hooks run as `sh -c <command>` from the plugin folder, with
  `PLUGIN_ROOT` and `PLUGIN_DATA` set and the payload on stdin, and are killed after the hook's
  timeout. Commands, matchers and timeouts come from the plugin's own `hooks.json`.
- **One sandbox per plugin.** Each plugin gets its own HOME, with an `ovcli.conf` pointing at its
  own recording server, and its own data folder. Plugin state is wiped before each suite.
- **A recording server instead of OpenViking.** It stands in for OpenViking v0.5.8. It records
  every request and rejects session writes the real server would reject. Searches get canned
  memories after a delay modelled on production (800 ms, plus 450 ms per 1,000 query characters),
  and MCP can run stateless or stateful.
- **Fair timing.** Every sample round runs each plugin once, starting with a different plugin each
  round, so machine load falls on all of them alike. Each plugin gets warm-up rounds first.
- **Builds stay in the work folder**, with their own `CARGO_TARGET_DIR`. A build is reused while its
  source is unchanged.

## Plugins

`-p NAME=SOURCE`, repeatable. The first plugin is the baseline that ratios are taken against.

| SOURCE | What it tests |
| --- | --- |
| `worktree` | this checkout as it is on disk, including uncommitted changes |
| `git:<ref>` | a commit, tag or branch of this repository, built from `git archive` |
| `bin:<path>` | a prebuilt `ov-agy` binary, with this checkout's plugin files |
| `official` | the official plugin fetched by `ov-bench fetch-official` |
| `official:<dir>` | the official plugin's `examples/agent-hook-plugin` folder |

`ov-bench build -p ...` prepares the plugins without running anything. The official plugin is
upstream code. Its hooks and MCP proxy run with Node, inside the same sandboxed HOME.

## Suites

| Suite | What it checks |
| --- | --- |
| `guard` | `viking://` URIs passed to file tools are denied with a pointer to the MCP tool; everything else goes ahead |
| `recall` | session start, and recall on the first prompt of a turn, for prompts of 2 to 10,169 characters; later calls of the turn must not search |
| `perf` | median and p90 hook time against a mock that answers at once (`--rounds`, default 20) |
| `mcp` | MCP proxy startup: `initialize` and `tools/list`, plain and with agy's roots exchange (`--rounds`, default 5) |
| `capture` | Stop sends each transcript once, the same in bulk as turn by turn, with nothing rejected |
| `compact` | after a CHECKPOINT in the middle of a turn, memory is injected again and the session is committed |
| `outage` | messages captured while the server is down arrive once, in order, after it comes back |
| `switch` | messages queued for one server and key never reach another server or account |
| `redaction` | with ov-agy's `redactSecrets` on, made-up secrets stay off the server, the disk queue and recall queries, while look-alikes survive |

`ov-bench run guard recall` runs just those suites. A failed suite is recorded with its traceback,
and the run moves on to the next suite.

## Cases

By default every suite replays synthetic sessions. They come from a seeded generator, so every run
replays the same ones. They include short and long prompts (CJK too), sessions with tool calls and
a command left running, a CHECKPOINT in the middle of a turn, and a session full of made-up
credentials.

To replay real agy conversations, pass `--cases FILE`. The format is in
[`cases.example.json`](cases.example.json), and every key is optional. `ov-bench transcripts`
lists conversations with step counts and sizes, never their text, to help you pick. List any
conversation that holds a credential under `exclude`; ov-bench refuses to load those. Keep real
case files outside the repository, for example in `~/.config/ov-agy-bench/cases.json`.

## A real server (`--upstream`)

`--upstream URL --key-file FILE` sends the recall and MCP suites' reads to a real OpenViking
server. The key file is JSON with an `api_key` field, such as `ovcli.conf`. Only the recording
server's process reads the key. The key is never printed or saved.

The proxy forwards read-only calls only:

- searches, with their `session_id` removed;
- `GET` reads of content, the file system, skills and health;
- MCP `initialize` and `tools/list`.

Everything else is answered locally, so no session, message, commit or tool call reaches the
server. The redaction suite always runs against the mock.

Each connection a plugin opens to the proxy gets a connection of its own to the real server. The
times of a hook therefore include connecting, as in normal use. Round trips differ from one
connection to the next, by tens of milliseconds on a distant server, and this way the difference
falls on all plugins alike.

## Recall quality (`ov-bench quality`)

`ov-bench quality` asks every plugin the same questions and compares which of the expected memories
recall injects, at which place in the list, and how long the hook takes. The questions are yours and
the memories are on your server, so it needs a question file, `--upstream` and `--key-file`:

```sh
uv run ov-bench quality ~/.config/ov-agy-bench/questions.json -p base=git:main -p head=worktree \
    --upstream https://ov.example.test --key-file ~/.openviking/ovcli.conf
```

The format is in [`questions.example.json`](questions.example.json). A question has an `id`, the
text of the message, and in `expect` the memories recall should inject for it, each by its
`viking://` address or by the end of its path. `cwd` is the workspace folder, which tells recall the
project. Without it the question comes from an empty folder.

To compare two sets of settings, name one source twice and give a plugin its own with `--env`:

```sh
uv run ov-bench quality questions.json -p now=worktree -p more=worktree \
    --env more:OPENVIKING_RECALL_MAX_TOKENS=6000 --upstream … --key-file …
```

`--env` takes recall settings only. Others could lead a hook past the read-only proxy.

How the questions are asked and counted:

- Each question starts a conversation of its own and runs only the `PreInvocation` hook. The
  plugins take turns, starting with a different one each time, and one search runs at a time.
- An expected memory that is no longer on the server does not count.
- A question for which the server refused the key or failed (401, 403, 429 or 5xx) counts for no
  plugin. After three such questions in a row the run stops and exits 1.
- The mean reciprocal rank is 1 when the first expected memory always comes first, 0.5 when it
  always comes second, and 0 when none is ever injected.

`ov-bench questions FILE` collects candidates from the agy conversations on this machine: messages
for which the model itself opened one to ten memories with the MCP `read` tool. Those are the
expected ones. It leaves out subagents, conversations whose folder is gone, messages with the
private marker, conversations whose capture is off, such as forgotten ones, and those on the
`exclude` list of `--cases FILE`. It prints counts, never the text.

Read that file before you use it. Every question goes to the server as a search, so delete what
should not go there. Delete questions that name nothing to look for, such as "go on". What the model
opened is also only a guess at what it needed: recall had already offered it some of these memories,
and the `note` of each question says how many.

## Live runs in the real agy (`ov-bench live`)

`ov-bench live` runs the plugins inside the real agy CLI instead of replaying hook payloads. It
uses the signed-in agy account for real model requests, and agy accounts have been disabled after
scripted runs, so it refuses to start without `--accept-account-risk`. It also refuses when an agy
log started in the last 24 hours holds a quota or permission error. During the run it stops at the
first such error and never retries: a 403 or 429, `RESOURCE_EXHAUSTED`, `PERMISSION_DENIED` or a
Terms of Service notice, in agy's log, on its stderr or in a turn's result.

```sh
uv run ov-bench live -p base=git:main -p head=worktree -p official=official \
    --upstream https://ov.example.test --key-file ~/.openviking/ovcli.conf \
    --disable-hook orca-status --accept-account-risk
```

Each plugin runs these sessions, one agy process each, and the plugins take turns between them:

- **main**: an 8,448-character prompt that asks for a file read, a `viking://` read and a shell
  command; a 10,169-character prompt; a short CJK prompt; `/compact` and a follow-up; a turn with
  made-up secrets; two turns while the server is down and one after it is back;
- **restart**: a new process against the same server, then one more turn while it is down;
- **switch**: a new process against a second server with another API key;
- **redact**: for ov-agy builds that have `redactSecrets`, the made-up secrets again with it on.

For three plugins that is 37 turns in 10 launches. `--max-launches` caps the launches, and
`--pause` (10 s by default) spaces out the turns.

What a live run changes in agy's configuration:

- `~/.gemini/config/plugins/openviking` must be a symlink, as in a dev install. During the run it
  points at a copy of the plugin under test, or at a stand-in without hooks while the official
  plugin runs. agy follows that link each time a hook fires, also in sessions that are already
  open. So both copies carry a `scripts/ov-agy` that sends every session the run did not start to
  the installed plugin. A session you start during the run still loads the copy's hooks, or no
  hooks under the stand-in, until you restart it.
- The official plugin is linked in as `plugins/openviking-memory` while it runs. Its commands
  only act in the sessions that test it.
- Each hook named with `--disable-hook` gets `"enabled": false` in `~/.gemini/config/hooks.json`.
  Orca's `orca-status` answers `ask` for every tool, and agy 1.5.27 and later deny that in print
  mode.
- `config.json` is never written. A change to it during the run is reported.

The original files and a manifest go to the run folder before anything changes, and a marker goes
to the work folder. When the run ends, even on an error, Ctrl-C or SIGTERM, it puts everything
back and checks the result. If the process is killed, `ov-bench live-restore` restores from the
marker. While the marker exists, `ov-bench clean` keeps the work folder and no new live run
starts.

Each plugin gets its own recording servers, data folder and `ovcli.conf`. The sessions run with
your environment minus its `OPENVIKING_*` settings. `OPENVIKING_HOME` and both plugins' state
folders point into the run folder. With `--upstream`, only the recall turns of the main session
read from the real server, through the read-only proxy. The made-up secrets turn and everything
after it use the mock. A run's `live/<plugin>/` folder holds each session's agy log, events,
stderr and a copy of its transcript.

## Results

A run is saved in `<work>/runs/<name>/`, where `<work>` is `$OV_BENCH_WORK` or
`~/.cache/ov-agy-bench`. Its contents:

- `meta.json`: the plugins, versions, cases, machine and load;
- `suites/<suite>.json`: each suite's result, in a versioned JSON envelope;
- `logs/`: each recording server's request log, plus debug logs with `--debug`;
- each plugin's home and data folders.

`runs/latest` points at the newest run.

```sh
uv run ov-bench runs                        # list saved runs
uv run ov-bench report 20261214-101500      # print one again
uv run ov-bench report --suite recall --json | jq '.suites.recall.data.cases[0]'
uv run ov-bench clean --runs                # delete saved runs (asks first)
```

**Keep run folders private.** They hold copies of the replayed prompts and transcripts, and of
everything the plugins sent and got back, which for real cases and questions means real
conversations and memories. The work folder is outside the repository by default. Don't commit it
or attach it to an issue.

## Development

```sh
uv run ruff check && uv run ruff format --check
uv run mypy
uv run pytest                               # unit tests, a few seconds
uv run pytest -m integration                # builds ov-agy and runs guard, capture and redaction
```

Tests run in parallel with pytest-xdist, on up to four workers. Pass `-n0` to run them in one
process, for example to stop in a debugger. Tests that share state, like the integration tests'
build, carry the same `xdist_group` mark, which keeps them on one worker.
