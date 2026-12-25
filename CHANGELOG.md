# Changelog

All notable changes to this project are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

A release sets its version in `Cargo.toml` and `.antigravity-plugin/plugin.json`, moves the
`Unreleased` notes under a `## [X.Y.Z] - YYYY-MM-DD` heading, and pushes the `vX.Y.Z` tag.
CI fails when the plugin version has no section here, and the release workflow publishes
that section as the GitHub release notes.

## [Unreleased]

## [0.5.1] - 2026-12-25

Recall now waits for a server that takes longer than 3.8 s, and a server with a self-signed
certificate works. From 0.5.0, `ov-agy update` installs this version:

```bash
~/.gemini/config/plugins/openviking/scripts/ov-agy update
```

Version 0.4.1 and earlier cannot update themselves. They need the install command once more:

```bash
agy plugin install https://github.com/JamCh01/agy-openviking
```

These changes ran in tests and in replays of synthetic sessions, not yet in a live agy
conversation.

### Changed

- Recall waits longer for a slow server. A short prompt gave up after 3.8 s and now has the
  15 s of a long one. For five minutes after a recall that timed out, or until the server
  answers one, short prompts wait 3.8 s as before, so a server that hangs does not hold up
  every prompt. `recallTimeoutMs`, when set, limits short prompts at all times.
- `ov-bench` compares with agent-hook-plugin 1.0.10, which came with OpenViking 0.6.0. With
  `--upstream`, every connection a plugin opens gets a connection of its own to the real
  server, so the times of a hook include connecting.

### Fixed

- A server with a self-signed certificate works once `OPENVIKING_CA_CERTS` or the system
  store names that certificate. `openssl req -x509` marks its certificates as CAs, and those
  were refused whatever was trusted. The certificate still has to name the server's host in
  its `subjectAltName` and has to be within its dates.
- `ov-agy doctor` tells a certificate for another host and one outside its dates from one
  that nothing trusts, and says what to do about each. It used to advise adding a CA for all
  three.
- On Linux, `ov-agy status` and `ov-agy doctor` could show another agy product right after
  `ov-agy forget --yes`, because its marks in all products got the same file time.

## [0.5.0] - 2026-12-25

Version 0.4.1 and earlier cannot update themselves. To get this version, run the install
command once more:

```bash
agy plugin install https://github.com/JamCh01/agy-openviking
```

After that, a line in agy says when there is a newer version, and `ov-agy update` installs
it.

There are more new commands: `ov-agy recall` shows what a recall finds, `learned` what a
conversation left in memory, `retry` repeats failed extractions, `forget` deletes what
OpenViking keeps of a conversation, and `import` sends it conversations from before the
plugin was installed. `#nomem` in a message keeps that turn private. Intel Macs no longer get
a prebuilt binary.

Checked with agy CLI 1.6.4 and OpenViking 0.6.0. `forget --yes` and `import --yes` have only
run against a stand-in server so far. Without `--yes`, both only show what they would do.

### Added

- `ov-agy status` and `ov-agy doctor` take `--host cli|desktop|ide|all` to look at another
  agy product. `all` gives each product a block of its own, or a section in the doctor. For
  a product the plugin has not run in, they print one line on stderr and exit 2. `status`
  names the product of its data directory, as `host` in JSON.
- `ov-agy statusline` prints one line for the status bar of agy's CLI, such as
  `OpenViking capturing · recall 4 memories, 0.8 s · queue 12`. It reads local files only.
  The README shows the entry to add to the CLI's `settings.json`.
- `ov-agy redact FILE` (`-` for stdin) prints a text as `redactSecrets` leaves it in a
  captured message, whether the setting is on or off, and counts the replaced values by kind
  on stderr. It never shows a value it replaced, sends nothing and writes no file. It exits
  2 for input that cannot be read, is not UTF-8 or is larger than 16 MiB.
- `ov-agy forget <id>` deletes what OpenViking keeps of one conversation: its session, the
  sessions of its subagents and their entries in the offline queue. It also stops the capture
  of that conversation in every agy product on this machine. Without `--yes` it only shows
  what it would delete, and without an id it takes the running conversation or lists the
  recent ones.
- With `--memories`, `ov-agy forget` also deletes the memories the conversation created. One
  that may hold something from another conversation stays, and the output lists it. That goes
  for all of them when OpenViking shortened, merged or deleted a memory while it processed
  the conversation.
- The `/ov-forget` skill shows that preview, asks what to delete and runs the command the
  preview printed.
- `#nomem` in a message makes its turn private: until your next message nothing is recalled,
  sent or queued, and subagents started in it are not captured. A line after the answer
  confirms it, and the status line shows `private turn`. `privateMarker` or
  `OPENVIKING_PRIVATE_MARKER` sets another marker or switches it off; repository files cannot.
- Event tags: `eventTags`, `capture.event_tags` in a repository file or
  `OPENVIKING_EVENT_TAGS` put `key=value` tags on the event memories of a session, and the MCP
  `search` tool can filter by them. `{branch}` is the checked-out branch.
- Experimental recall after a failed command, off by default. With `recallOnError: true` in
  your personal settings or `OPENVIKING_RECALL_ON_ERROR=1`, a command that exits with a
  non-zero code and prints an error message makes the next model call search the experience
  memories for the command and its error lines. At most three that mention the same terms
  are injected. The search has 2 seconds, runs once per failure and at most five times per
  conversation, never in a subagent or a private turn, and injects nothing when it fails.
- `ov-agy status` and `ov-agy doctor` show the private marker, the event tags and whether
  recall after a failed command is on.
- `ov-agy recall [question]` searches as the recall hook would for a message with this text.
  It shows the query, the hits with their scores and origins, what was left out and the time
  it took. `--show` adds the text agy would get, and `--json` prints everything as one object.
  It leaves no session on the server and writes no file.
- `ov-agy learned <id>` shows for each commit of a conversation which memories OpenViking
  added, changed and deleted, or why it could not extract any. `--diff` adds the changed
  lines. Without an id it takes the running conversation or lists the recent ones. When the
  server no longer has the session, it says why that can be, as `forget` does: it was deleted
  there, by hand or by the cleanup of old sessions that OpenViking 0.6.0 can run on request
  (`directory_expire`), or the settings name another server.
- `ov-agy doctor` has a section on memory extraction: how many commits of the last 7 days
  OpenViking extracted memories from, how many failed and why. `extraction` in the JSON
  report has the same numbers.
- `ov-agy retry` lists the commits whose memories could not be extracted. OpenViking never
  repeats a failed extraction by itself. With `--yes` it extracts them again, the oldest
  failure first and one at a time, and the command says what came of each (OpenViking 0.5.4
  or later). It stops at a rate limit, a used-up quota or anything else that the next commit
  would run into as well, and after two failures in a row. When the reason is the output limit
  of the server's model, this command and the doctor name the settings to change.
- With `resourceIndex: true` in your personal settings or `OPENVIKING_RESOURCE_INDEX=1`, the
  startup block lists the documents and repositories that OpenViking has indexed: first what
  is named like the current repository, then the newest, at most 20. A folder whose
  description only repeats its name is listed without one. Off by default.
- Experimental notes for a skill, off by default. With `skillExperience: true` in your
  personal settings or `OPENVIKING_SKILL_EXPERIENCE=1`, the model call after one that opened a
  `SKILL.md` searches the experience memories for the skill's name and description. At most
  three that fit are injected. The limits are those of recall after a failed command.
- `ov-agy import` lists the agy conversations that the plugin has never captured, such as
  those from before it was installed. With `--yes` it sends them to OpenViking, the oldest
  first and at most five per run, and waits after each until its memories are extracted. It
  leaves out conversations whose directory is gone, those of subagents and those that
  OpenViking already has. Private turns, the capture settings and redaction apply.
- A new conversation starts with a line that only you see when memory does not work: the
  server does not answer, refuses the API key or answers with an error. It says when messages
  are kept and sent later, and points to `/ov-doctor`. Until now only the debug log had it.
- The plugin looks for newer versions of itself, which agy does not do. When a conversation
  starts it asks GitHub in the background, at most once a day, and a line that only you see
  says when there is one. `ov-agy status`, `ov-agy doctor` and the status line show it too.
- `ov-agy update` installs the newest release. It downloads the binary, checks its digest and
  tries it out, then has agy install that release. If a step fails, the installed version
  stays. agy replaces the whole plugin directory, so the command stops when you have changed
  or added something there. `--check` only shows which version is the newest.
- `updates` in your personal settings or `OPENVIKING_UPDATES` says what happens by itself.
  `notify`, the default, tells you. `auto` also installs new versions, but only names a new
  major version. With `off` nobody looks. Repository files cannot set it, and a plugin built
  from source is neither checked nor replaced. Version 0.4.1 and earlier cannot update
  themselves: run the install command once more to get there.
- `{version}` in `OPENVIKING_RELEASE_BASE_URL` stands for the version, so that the address of
  a mirror fits every release.
- `ov-bench quality` asks each plugin the questions of a file and compares which of the
  expected memories recall injects, at which place in the list and in what time. With
  `--env` it compares two sets of recall settings of one build. It searches a real server
  through the read-only proxy. `ov-bench questions` collects candidates for that file from
  the agy conversations on this machine.

### Changed

- In a terminal and in the agent's shell, `status` and `doctor` read the data directory of
  the current conversation, else of the product that was active last. They used to read
  `~/.openviking/agy-plugin` and reported no activity while the hooks were at work. The
  doctor's "agy last wrote plugin state to" warning now appears only when a variable names
  another data directory.
- `ov-agy doctor` names the agy product each plugin data directory belongs to (`cli`,
  `desktop` or `ide`), also as `host` in the JSON report.
- A subagent is not captured once the conversation it belongs to must not be captured.
- The `openviking-memory` skill says which parameters each mode of the `search` tool takes and
  has a ready call for each. OpenViking refuses a digest search with `target_uri` or
  `read_content`, and a list search with any of the 13 parameters that shape a digest. The
  digest search gets the user's message word for word.
- When the rule library is empty, the `/ov-rule-search` skill names the command that fills it,
  `ov compile rules` (OpenViking 0.6.0 or later). It does not run it, because it costs calls
  of the server's language model.
- The README is rewritten in plainer language, in all four languages. Installing comes
  before the architecture, commands and credential redaction have sections of their own, and
  what each hook does is a list instead of one long table cell.
- `OPENVIKING_RESUME_ARCHIVE_TOKEN_BUDGET` has no effect any more.
  `OPENVIKING_RESUME_ARCHIVE_MAX_CHARS` limits the size of the summary.
- When the context search fails inside the server (HTTP 5xx), recall goes on with `find` at
  once. It used to try the `/api/v1/search/recall` preset first, which runs the same code up
  to OpenViking 0.5.10 and is gone in 0.6.0. Servers before 0.4.23, which do not know the
  context search or a field of it, still get the preset. The doctor says which case it was.

### Removed

- Releases have no binary for Intel Macs (`x86_64-apple-darwin`) any more; v0.4.1 is the last
  one with it. Build from source there: the launcher shows the command. A terminal that runs
  under Rosetta on a Mac with Apple Silicon gets the arm64 binary.

### Fixed

- A large memory index no longer disappears from the startup block. An estimate that was
  slightly too low made the block exceed `sessionStartMaxBytes`, and then the index was left
  out as a whole: with English memories at some numbers of skills, and always in Cyrillic,
  Thai and other scripts whose letters have several bytes. Now it is shortened until the
  block fits.
- A profile or an abstract with a tag such as `</openviking-context>` in it no longer ends
  the startup block early.
- An environment variable that is not UTF-8 no longer aborts the hooks and commands. With
  one set, nothing was recalled or captured.
- After a compaction, the model is told that OpenViking keeps the full conversation only
  when it does. With `autoCapture` off there was no record, and the note sent the model
  looking for one.
- The README says which agy versions fail a tool call whose `PreToolUse` hook times out:
  the CLI before 1.5.25 and the desktop app before 2.39.0, not every version.
- `OPENVIKING_RECALL_COMPRESS_MAX_BULLETS` is limited to 20, the most OpenViking accepts.
  The plugin allowed 50, and with rewriting on, the server rejected every search that asked
  for more than 20 bullets.
- The MCP proxy uses the workspace that agy names even when the answer takes longer than
  2 s. It dropped a late answer and kept the personal configuration until the next workspace
  change.
- With a server that keeps MCP sessions (OpenViking before 0.4.14, or a gateway), a failed
  reconnect no longer costs the OpenViking tools. After a workspace change it ended the MCP
  proxy, and after an expired session every later request failed. The next request now
  tries again.
- With `redactSecrets` on, a credential goes whole when it starts with another one or overlaps
  it. A recall query, a rule search or a replayed turn could still send the rest of it, as in
  `[REDACTED:password]-prod-77`.
- Turns that were queued before `redactSecrets` was switched on lose all their credentials on
  replay. A password that one queued message states stayed in the others, and so did what was
  typed at a password prompt.
- A token that is the user name in a URL or in `curl -u` leaves `[REDACTED:github-token]`. It
  left a broken marker, `[REDACTED:[REDACTED]]`, and "github-token" was then removed as a
  password from the rest of the batch.
- The time to redact a text grows with its size, and no longer with the square of the number
  of different secrets in it.
- After a message was taken back and sent again, the capture worker could start reading in the
  middle of the new message and lose it. It reads the whole record.
- With `redactSecrets` on, a credential that an earlier message revealed also goes from later
  messages, recall queries and subagents, where nothing marks it as one. Each batch, usually
  one turn, knew only its own, so a question like "Does Zx81-Qwerty still work?" went out as
  typed. What is typed at a password prompt is recognized also when the prompt came in an
  earlier batch, or when the model first asked you for the password. Your message with it is
  not searched for.
- The MCP proxy keeps the workspace when agy answers the question for its folders with an
  error or not at all. It fell back to the personal configuration.
- When agy starts the hook before your message is in the transcript, the hook waits for it, at
  most 300 ms. A message that repeated the one before got no recall in that case, and the
  source line after the answer was missing.
- A conversation that goes on after more than 30 idle days is captured from where the capture
  had stopped. The idle sweep used to remove its state after that time, and the next turn sent
  the whole conversation again. The state now stays as long as agy keeps the transcript.
- `OPENVIKING_RESUME_ARCHIVE_INJECT` works with OpenViking 0.5.0 and later. Such a server
  writes a summary only when a commit asks for one, so nothing was injected. With the setting
  on, the commit after a compaction now asks for it, and the model gets the summary once it
  is written, up to 10 minutes later. The setting stays off by default: the summary costs the
  server one more model call, and when it fails, the whole commit fails.
- A conversation that goes on after OpenViking has deleted its session gets its commit policy
  and event tags back. OpenViking 0.6.0 can delete sessions that were idle for a day or longer
  (`directory_expire`), and the plugin took the settings for sent. They now go out again with
  the first messages after a day, and with the first messages to another server.
- A deleted session is no longer mistaken for a server without commit policies. After such a
  mistake the rest of the conversation went without the policy and the event tags.
- The idle sweep no longer keeps trying to commit what is left of a session that the server
  has deleted. `ov-agy doctor` showed each try as a commit that the server refused.
- `ov-agy doctor` no longer says that `openviking-server` rejects a top-level `antigravity`
  block and `server.url` in its `ov.conf`. The server ignores them since 0.4.22, so they are a
  note for such a server. They stay a warning for an older one, which refuses to start, and
  when the version is not known.
- For messages that the server refused for good, `ov-agy doctor` no longer tells you to fix
  the credentials. Messages refused with 401 or 403 are not among them: they wait in the
  offline queue until the key works.
- The `openviking-skills` skill said that the MCP tool `read` returns text only. It returns
  images and audio too, and `download` fetches a binary file when the `ov` CLI is missing.
- When the server does not answer the request for the skills in time, the startup block comes
  without them. The plugin asked a second time, which took longer than the hook has, and the
  profile and the memory index were lost as well.
- A request to a server whose certificate only the system's trust store knows keeps to its
  time limit. It is sent twice, and the second attempt used to get the whole limit again.

## [0.4.1] - 2026-12-23

### Added

- `ov-agy rule-search` prints the compiled team Rules that apply to a task, from
  `POST /api/v1/rules/search`, with the plugin's own server and credentials. It reads the
  task from `--task-context` or stdin and sends `--threshold` when one is given. It prints
  the server's rendering of the Rules, then the delivery, judge and warning, or the whole
  result with `--json`. With `redactSecrets` on, the task loses credentials first, as
  recall queries do. It exits 1 when the search did not run and 2 for input the server
  would refuse, which it never sends.

### Changed

- The README, `docs/WIRE_CONTRACT.md` and code comments now name desktop app 2.41.1 as the
  release that stopped denying a `PreToolUse` reply without a decision, as the CLI did in
  1.5.30. The guard still answers `ask` or `deny` explicitly, because older versions deny
  `{}`.
- `docs/WIRE_CONTRACT.md` explains the `cwd` hook field: it is the agent's working
  directory, not the hook's. Since CLI 1.5.31, a conversation without a workspace reports
  its own `scratch/` directory there instead of agy's launch directory, so with the default
  `git` peer source and no configured peer ID the hooks send no repository peer.
- Checked against agy CLI 1.6.0: its embedded hooks reference is unchanged since 1.5.30,
  and the plugin passes `agy plugin validate --strict` on it. `docs/WIRE_CONTRACT.md` now
  says so and notes that the MCP proxy hands tool annotations to agy unchanged: since
  1.6.0, Auto mode on consumer accounts approves OpenViking's read-only tools by itself,
  while `search`, which the server marks destructive, is reviewed as before.
- The skills follow OpenViking 0.5.10, which cut its MCP tools from 28 to 18.
  `/ov-rule-search` runs `ov-agy rule-search`, since the `rule_search` tool is gone.
  `openviking-memory` and `openviking-skills` delete with `rm` (`forget` on older servers)
  and describe `mv`. Saved credentials go through the `ov privacy` CLI instead of the
  removed `privacy_*` tools, and the output of `ov privacy upsert` goes to `/dev/null`,
  because it prints the stored values. Deleting a skill first checks `ov skills show`,
  because a personal and a shared skill can have the same name.
- `docs/WIRE_CONTRACT.md` documents the rule search endpoint, the 18 tools of OpenViking
  0.5.10 with their annotations, and its MCP SDK 2.3 handshake, which negotiated
  `2025-11-25` through the proxy.
- Checked against agy CLI 1.6.1 and 1.6.2: the hooks reference embedded in the CLI is
  unchanged since 1.5.30, and the plugin passes `agy plugin validate --strict` on 1.6.2.
  `docs/WIRE_CONTRACT.md` notes two desktop app 2.43.0 changes from its release notes: it
  approves read-only MCP tools by itself, as the CLI does since 1.6.0, and its workspace
  trust can block hooks, MCP servers and executable plugin components in untrusted
  folders.

### Fixed

- The `SessionStart` and `PreInvocation` hooks no longer wait for a DNS lookup they have
  given up on. They printed their output only after the system resolver returned, so when
  a DNS server stopped answering, a turn could wait out the full 30-second hook timeout
  and then go on without the injected context.
- `ov-agy doctor`, `status` and `setup` exit 1 with a message when they cannot start their
  async runtime. They exited 0 without any output.

## [0.4.0] - 2026-12-14

### Added

- Optional credential redaction, off by default. With `redactSecrets: true` in your
  personal settings (or `OPENVIKING_REDACT_SECRETS=1`), captured text, tool calls and their
  results, recall queries and the offline queue lose credentials before they are written to
  disk or sent. This covers passwords on command lines, input typed at a password prompt,
  secret environment and setting assignments, `user:pass@host`, Bearer and API-key headers,
  known token formats, private key blocks, "password is …" / "密码是 …", and the configured
  OpenViking key. A secret found once is removed everywhere in the batch. Entries queued
  earlier are redacted again on replay. Code, placeholders, hashes and test output stay as
  they are. Repository files cannot turn it on or off; `doctor` and `status` show whether it
  is on.
- `recallCompress` (`OPENVIKING_RECALL_COMPRESS`), upstream's name for the server rewrite,
  is read alongside `recallRewrite`. `recallCompressMaxBullets` is sent as
  `rewrite_max_bullets` together with a rewrite.
- `recallContextTimeoutMs` (`OPENVIKING_RECALL_CONTEXT_TIMEOUT_MS`), upstream's name, fixes
  one recall deadline for every prompt.
- The `ov-experience` skill explains what to do when a server older than 0.4.16 rejects
  `viking://~`, and which OpenViking tool calls tell the server that an Experience was
  used.
- `bench/` holds `ov-bench`, the harness behind the before and after numbers. It builds
  ov-agy from the checkout or any commit and fetches the official OpenViking plugin. Then it
  replays agy hook payloads through nine suites, in sandboxed homes, against a recording
  stand-in for the server. The suites cover the guard, recall, hook time, MCP startup,
  capture, compaction, outages, server switches and redaction. `ov-bench live` runs the
  same comparison in the real agy CLI. It needs `--accept-account-risk`, stops at the first
  quota or permission error, and puts agy's configuration back afterwards. Other agy
  sessions keep the installed plugin while it runs. It is a uv project; see
  `bench/README.md`. CI lints, type-checks and tests it.
- The README, in each of its four languages, compares this plugin with the official
  `openviking-memory` plugin, using one `ov-bench live` run in agy 1.5.30: recall for short
  and long prompts, what each injects at session start and after `/compact`, capture, the
  `viking://` guard, a server switch, redaction and hook failures.
- `docs/WIRE_CONTRACT.md` notes that agy 1.5.30 lets a headless `read_file` inside the
  workspace proceed after the guard's `ask`. Reads outside the workspace and interactive
  sessions have not been checked on 1.5.30.

### Changed

- The recall deadline follows the prompt. A short prompt keeps the 3.8 s deadline; from 500
  characters it rises in a straight line to 15 s at 4000 (`recallLongTimeoutMs`,
  `OPENVIKING_RECALL_LONG_TIMEOUT_MS`); a CJK character counts as three. Before, a prompt of
  8,000–10,000 characters, which a production server took 4–5 s to search, timed out at
  3.8 s with no memories. A rewrite always gets the long deadline, and query expansion
  adds 5 s. Every deadline stays within the hook's 27 s budget, and `last-recall.json`
  records the one used as `deadline_ms`. The prompt is still searched whole: every shortened
  query tried returned different memories.
- `mcp-proxy` forwards `notifications/initialized` to a stateless server on a task of its
  own instead of waiting for its round trip, so `tools/list` comes back one round trip
  sooner. Against a production server the median went from 1.33 s to 0.94 s, and from
  1.34 s to 0.87 s for a client that answers `roots/list`, as agy does. A server that keeps
  a session still gets `initialized` before any other request, since it refuses requests
  until then. Other notifications, and replies to server requests, no longer hold up the
  reader either.
- Captures that the server answers with `408`, or with a `409` marked
  `details.retryable`, wait in the offline queue, as upstream's do, instead of being
  rejected.

### Fixed

- Recalled text could end its own context block: only `<openviking-context` in lower case
  was neutralized, while capture strips the block up to the first closing tag in any
  letter case. Both tags are now neutralized in any case, and so is the
  `<relevant-memories>` wrapper other OpenViking plugins use, which capture now also strips.
- Captured text, tool input and tool output no longer carry NUL characters.
- The documentation, and the 0.3.1 entry below, gave the wrong agy version for a
  `PreToolUse` reply without a decision.
  The agy CLI denies such a call before 1.5.30, not only before 1.5.25: 1.5.25 made hooks
  that fail (time out, crash, print invalid JSON) let the call through, and 1.5.30 made the
  decision optional. The desktop app's release notes through 2.40.0 have no such change. The
  guard still answers `ask`, which every version accepts, and the plugin passes
  `agy plugin validate --strict` on agy 1.5.30.
- The Chinese and Japanese READMEs lacked this release's changes: the redaction switch,
  the recall deadline settings, `OPENVIKING_RECALL_COMPRESS` and its bullet limit, and the
  notes on MCP startup, recall and NUL characters.

## [0.3.1] - 2026-12-09

### Fixed

- The `PreToolUse` guard runs for file tools only. Its `hooks.json` matcher is now
  `.*(file|dir|grep|glob|notebook|find_by_name|codebase_search|view_code_item).*`. agy 1.5.27
  makes a hook's `ask` prompt for a tool without a static permission resource, and deny it
  in `-p` and autonomous runs, so `search_web`, which the old matcher caught through `search`,
  prompted or failed. The guard still answers `ask` rather than `{}`: the agy CLI before
  1.5.30 denies a call whose hook replies without a decision, and the desktop app's release
  notes through 2.40.0 have no such change. (Corrected after release: this entry first gave
  CLI 1.5.25 and app 2.39.0, the versions that made failing hooks let the call through.)
- Capture no longer reads a transcript line that lacks its newline. agy rolls back a failed
  append (CLI 1.5.26, desktop app 2.39.0), and a cursor left past the end of the rolled-back
  file restarted capture from the top, sending the whole conversation again.
- A saved cursor past the end of the transcript, such as one an earlier release left behind
  a rolled-back append, now resumes after the file's last complete record instead of
  restarting from the top.
- A commit after a compaction, or an idle sweep that reaches a conversation still in a long
  turn, no longer sends a step whose tool results are still being written. Before, it sent
  the step with the results it had and moved the cursor past it, so the results agy wrote
  afterwards were never captured. Such a step now waits until the transcript has not changed
  for the idle-commit period.

### Added

- This changelog. GitHub release notes are taken from it.

## [0.3.0] - 2026-12-09

### Added

- On OpenViking 0.5.8, sessions commit by the server's `auto_commit_policy` (token, idle and
  message-count thresholds). The worker's threshold commit and the idle sweep remain as
  fallbacks for older servers.
- Capture on every `Stop` that did not end in an error, optionally only the user's turns or
  only batches with a keyword trigger. agy subagents are captured as sessions of their own.
- Recall falls back to the deprecated `/recall` preset and then to `find`, records the path
  that answered in `last-recall.json`, and tells the model that recalled context is the
  user's own history.
- The `viking://` guard names the OpenViking MCP tool to use instead, with an example call in
  the server's parameter names.
- `doctor` flags a second OpenViking integration and a local server's `ov.conf` and port
  problems. The memory skill covers saved credentials.

### Changed

- `find` hits from memories and skills are merged by score, deduplicated by URI, capped at the
  recall limit and clipped to 500 characters each, within the recall budget
  (`OPENVIKING_RECALL_MAX_TOKENS` × 4 characters, 1600 tokens when unset).
- `injected_chars` in `last-recall.json` counts characters instead of bytes.

### Fixed

- URIs taken from a recall block no longer keep trailing punctuation such as `:`, and a URI
  cut off by the summary clip is skipped.

### Security

- Update `serde_json` for RUSTSEC-2026-0649, RUSTSEC-2026-0650 and RUSTSEC-2026-0659.

## [0.2.0] - 2026-11-25

### Added

- Startup context is injected within the byte cap and again after `/compact`, recall runs on
  every prompt, and a user-only source line follows each answer.
- Tool calls are captured in batches. Sessions commit at the token threshold, after
  compaction and when a conversation goes idle.
- `doctor`, `status` and `setup` commands, and the `openviking-memory` and
  `openviking-skills` skills.
- TLS trusts the system certificate store and an extra CA bundle.

### Changed

- MCP requests run concurrently and pick up reloaded credentials.

## [0.1.2] - 2026-11-24

### Fixed

- Hooks and MCP workspace discovery follow agy's layout again, which restores recall, and
  workspace memory stays with its workspace.
- Completed turns are captured when a conversation goes idle.
- Offline retries keep the identity they were queued under.
- Marketplace bundles fall back to the root `plugin.json` for the version.

## [0.1.1] - 2026-11-24

### Added

- READMEs in English, Simplified Chinese, Traditional Chinese and Japanese.

### Fixed

- The `PreToolUse` guard covers the agy CLI file tools (`read_file`, `write_file`,
  `edit_file`) and `find_by_name`. Hook input reads are bounded, and turn deduplication
  survives tool outputs larger than 64 KiB.
- The MCP proxy turns empty, HTML or other non-JSON HTTP 200 replies and early SSE closes
  into JSON-RPC errors, and forwards JSON-RPC batch arrays.
- Turns rejected with HTTP 401 or 403 stay in the offline WAL, the WAL lock is no longer held
  across network calls, and WAL files are created with mode `0600`.

### Security

- Update `url` to 2.5.9 for RUSTSEC-2026-0592.

## [0.1.0] - 2026-11-21

### Added

- First release: the agy plugin manifest, lifecycle hooks for recall, capture and the
  `viking://` guard, rules, the viking-navigator subagent and the OpenViking skills.
- The `ov-agy` binary, with a detached commit worker, an offline JSONL WAL and a stdio-to-HTTP
  MCP proxy.
- Prebuilt binaries for macOS (arm64, x86_64), Linux musl (arm64, x86_64) and Windows x86_64.
  `scripts/ov-agy` downloads the matching one on first use and checks it against
  `checksums.txt`.

[Unreleased]: https://github.com/JamCh01/agy-openviking/compare/v0.5.1...HEAD
[0.5.1]: https://github.com/JamCh01/agy-openviking/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/JamCh01/agy-openviking/compare/v0.4.1...v0.5.0
[0.4.1]: https://github.com/JamCh01/agy-openviking/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/JamCh01/agy-openviking/compare/v0.3.1...v0.4.0
[0.3.1]: https://github.com/JamCh01/agy-openviking/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/JamCh01/agy-openviking/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/JamCh01/agy-openviking/compare/v0.1.2...v0.2.0
[0.1.2]: https://github.com/JamCh01/agy-openviking/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/JamCh01/agy-openviking/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/JamCh01/agy-openviking/releases/tag/v0.1.0
