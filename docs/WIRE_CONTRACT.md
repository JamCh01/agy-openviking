# OpenViking & Antigravity CLI Wire Contract (`ov-agy`)

This document locks the verified public HTTP REST, MCP Streamable HTTP, configuration, and Antigravity CLI (`agy`) hook stdin/stdout wire contracts implemented by `ov-agy`.

`ov-agy` is a clean-room external client licensed under Apache-2.0 communicating strictly over OpenViking's documented public HTTP/MCP interfaces and Antigravity CLI's plugin/hook stdio JSON protocols.

---

## 1. OpenViking HTTP Headers & Envelope

### Outbound Request Headers

| Header | Condition | Value |
| :--- | :--- | :--- |
| `Content-Type` | JSON requests | `application/json` |
| `Authorization` | `api_key` non-empty | `Bearer <api_key>` (the key is never duplicated into `X-API-Key`) |
| `X-OpenViking-Account` | `authMode` is `trusted` and `account` non-empty | `<account>` |
| `X-OpenViking-User` | `authMode` is `trusted` and `user` non-empty | `<user>` |
| `X-OpenViking-Actor-Peer` | `peer` non-empty; on `/mcp` only when `recall.peer_scope` is `actor` | `<peer_id>` |
| `User-Agent` | Always | `openviking-memory-antigravity/<version>` |
| *(extra)* | `OPENVIKING_EXTRA_HEADERS` (JSON object) | Sent as given; `Authorization`, `X-API-Key`, `Accept`, `Content-Type`, `MCP-Protocol-Version` and `Mcp-Session-Id` are reserved and dropped with a warning |

`authMode` defaults to `trusted` when an account or user is configured and to `api_key` otherwise.

**TLS** (rustls, ring): every client trusts the bundled Mozilla roots plus the PEM bundle from `OPENVIKING_CA_CERTS` (personal `caCerts`, else `NODE_EXTRA_CA_CERTS`). The operating system's store (`SSL_CERT_FILE` / `SSL_CERT_DIR` replace it when set) is loaded up front by `mcp-proxy`, `doctor` and `setup`. Hooks and the worker run once per prompt and reading the macOS keychain costs about 120 ms, so they start without it and retry a request once with it after rustls reports an invalid peer certificate; the rest of that process keeps the store. Plain-HTTP servers never load it. A certificate that the bundle or the store holds is also accepted when the server presents it as its own, for the hosts in its `subjectAltName` and within its dates. webpki alone refuses it (`CaUsedAsEndEntity`) when it is marked as a CA, which is how `openssl req -x509` makes a self-signed one.

> **Root Key Guard**: OpenViking rejects `server.root_api_key` on `/mcp` (`403 Forbidden`) and tenant-scoped data endpoints. When the resolved `api_key` matches `ov.conf`'s `server.root_api_key` or `/mcp` returns `403`, `ov-agy` surfaces a remediation warning instructing the user to provision a `User` or `Admin` key via `ov config`.

### Standard JSON Response Envelope

- **Success** (`2xx`):
  ```json
  {
    "status": "ok",
    "result": {}
  }
  ```
- **Error** (`4xx` / `5xx`):
  ```json
  {
    "status": "error",
    "error": {
      "code": "PERMISSION_DENIED",
      "message": "..."
    }
  }
  ```

---

## 2. OpenViking REST Endpoints Used by `ov-agy`

### 2.1 `GET /health` and `GET /api/v1/system/status`
- `GET /health` returns top-level fields:
  ```json
  {
    "status": "ok",
    "healthy": true,
    "version": "0.x.y",
    "auth_mode": "api_key"
  }
  ```
- `GET /api/v1/system/status` returns authenticated identity info:
  ```json
  {
    "status": "ok",
    "result": {
      "initialized": true,
      "user": "alice"
    }
  }
  ```

### 2.2 Profiles and skill discovery (`SessionStart`)
- Queries private home-alias skills `viking://~/skills` and shared account skills `viking://agent/skills` (never uid-less `viking://user/skills`):
  - `GET /api/v1/fs/ls?uri=viking%3A%2F%2F~%2Fskills&include_abstract=true&limit=30`
  - `GET /api/v1/fs/ls?uri=viking%3A%2F%2Fagent%2Fskills&include_abstract=true&limit=30`
- Reads `profile.md` with `GET /api/v1/content/read` and recursively lists `preferences/` and `entities/` under `viking://~/memories` and the active `viking://~/peers/{peer}/memories`.
- Entry fields: `name`, `uri`, `isDir`, `abstract` (optional), `access` (optional).
- **Resources** (`resourceIndex`, off by default; personal settings or `OPENVIKING_RESOURCE_INDEX` only): lists the shared documents and repositories and the user's own, in parallel with the other reads, each root on its own:
  - `GET /api/v1/fs/ls?uri=viking%3A%2F%2Fresources&recursive=false&include_abstract=true&abs_limit=512&node_limit=200`, and the same for `viking://~/resources`. A missing root (404) and any other failure count as an empty one.
  - Of an entry it uses `uri` (0.5.10 gives a `name` only to an entry with `access: denied`), `modTime` (UTC), `access` and `abstract`. Hidden entries (a leading dot) and denied ones are left out. A folder without a description of its own has a placeholder there, which is not shown: a text that ends with `is not ready]`, the text `[Directory overview is not generated]`, or the heading `# <name>` with the last part of `uri`, alone or before one of these. 0.5.10 writes the heading for a folder made with `mkdir`, 0.6.0 also for the parent folders that an import or a new file creates below `viking://resources/`.
  - A repository is stored as `<root>/<owner>/<repo>`, with `_` for every character but letters, digits, `-` and `_`, and without `.git`. When a root has an entry with the name of the owner in the workspace's Git remote, one more listing, of that folder, looks for the repository. Names are compared without case. Without a remote, the name of the repository's folder counts, else that of the workspace.

### 2.3 Context-Aware Recall (`POST /api/v1/search/search`)
- **Request** (`mode: "context"`):
  ```json
  {
    "query": "how do we handle worktree peer normalization?",
    "mode": "context",
    "session_id": "agy-<conversationId>",
    "dedup_turns": 5,
    "purpose": "coding",
    "score_threshold": 0.35,
    "query_expansion": "off",
    "events_time_decay_protection": "30d"
  }
  ```
  - `events_time_decay_protection` (`recallEventsDecayProtection`, default `30d`; `off` omits it) keeps event memories at full score for that long after their last update. The server's search models reject unknown fields, so it is sent only to `mode: "context"` (known since 0.4.23), never to the fallbacks.
  - **Deadline**: `recallLongTimeoutMs` (default 15000) for every prompt. A short prompt gets 3800 ms when a recall timed out less than five minutes ago and the server has not answered one since, so that a server that hangs does not hold up every turn. `recallTimeoutMs`, when set, is the deadline of a short prompt at all times. Where a short prompt has less time, the deadline follows the prompt's weight (characters, a non-ASCII character counting as three), because the server takes longer to search a long one: the short deadline up to 500, the long one (never below a set `recallTimeoutMs`) from 4000, and a straight line between. A rewrite always gets the long deadline; with query expansion on, 5000 ms more (the server's `retrieval.recall_intent_timeout_s` fuse). `recallContextTimeoutMs` (upstream's name, 0 = unset) fixes one deadline for every prompt instead. All of them stop 1 s before the hook's 27 s budget runs out, and recall does not start with less than 500 ms left; `last-recall.json` records the deadline as `deadline_ms` and the timeout as `timed_out_at_ms`. The query is never shortened: in tests against a production server every shortened form of a long prompt lost between one and eight of its ten memories.
  - `query_expansion` is sent as configured (`recallQueryExpansion`: `auto` or `off`). Unset, it is `off`, because the server's expansion step has a 5 s fuse that a short prompt should not wait for. Only with `recallTimeoutMs` (at most 25000) set to 10 s or more is the field omitted, and the server default applies. The `PreInvocation` hook timeout in `hooks.json` is 30 s; the plugin's own deadline governs.
  - Explicit recall limits set six weighted source quotas with one slot per source. The server applies its coding preset when quotas are omitted. Optional `max_tokens` (64–32000) and `rewrite` (true or "auto"; `recallCompress`, or the older `recallRewrite`) control assembly; `rewrite_max_bullets` (`recallCompressMaxBullets`, 1–20, the range the server accepts) is sent only with a rewrite.
  - With `redactSecrets` on, the query loses its credentials first, also those that only the last 2 MiB of the transcript reveal (see the capture section); everything else in it is sent as typed. While the output of the last command ends with a password prompt, there is no request: the message can be the password.
  - A private turn (§2.4) makes no request, and `last-recall.json` keeps what it has.
  - Optional `"peer_scope": "actor"` when `recallPeerScope == "actor"`.
  - Optional `"exclude_uris": [...]` when configured (up to 200 entries).
  - Note: `mode: "context"` does **not** accept `target_uri` (server returns `400 INVALID_ARGUMENT`).
- **Fallback chain**: when the context search answers `404`, `405`, or a `400`/`422` whose body names a field the server does not know (`extra`, `unexpected`, or `mode` as a whole word), as servers before 0.4.23 do, `ov-agy` tries both steps below in order. After a `5xx` it goes straight to step 2, because step 1 would run the same code once more (up to 0.5.10) or is gone (0.6.0). All of it happens within the recall deadline, and a step starts only with at least 250 ms left. Any other error (`401`/`403`, `429`, another `400`/`422`, transport errors and timeouts) ends recall for the turn, and so does a fallback while `recallExcludeUris` is set, because neither step can honour it. With `recallPeerScope: "actor"` the preset gets `peer_scope` and `find` is never tried, so recall never searches wider than configured.
  1. `POST /api/v1/search/recall`, in OpenViking 0.4.8 to 0.5.10. Its request model forbids extra fields:
     ```json
     {"query": "...", "quotas": {"events": 3, "entities": 2, "preferences": 1, "experiences": 0}, "max_chars": 6400, "min_score": 0.35, "render": true}
     ```
     `quotas` spreads `recallLimit` over events, entities and preferences at 10:10:3 with one slot each at least, as upstream's `scaleQuotas` does; `max_chars` is `recallMaxTokens` (server default 1600) times four, at least 1000; `"peer_scope": "actor"` is added for an actor-scoped recall. The reply is read like a context reply (`rendered`, else `entries`, whose category may be named `type` and whose text may be `summary`).
  2. `POST /api/v1/search/find` over `viking://~/memories` and `viking://~/skills` with `limit: recallLimit` each. The hits of both are merged by `score` (best first, each URI once), and the best `recallLimit` are listed one per line as `- [kind] uri: abstract`, the abstract collapsed to one line and clipped to 500 characters (upstream's `recallMaxContentChars` default); `read` expands the URI. The list stays within the budget of step 1 (`recallMaxTokens` times four, at least 1000 characters): a hit whose line no longer fits keeps only its URI, and one that does not fit even so is left out. A context reply that carries raw list hits instead of a rendered block is listed the same way.
  - `last-recall.json` records the path that answered as `via` (`context`, `recall` or `find`); `doctor` warns and `status` notes when it was a fallback.
- **Injection**: the block is `<openviking-context>` headed by a provenance line: the user's own saved history, rules and indexed resources as recorded at the time, internal context rather than an external source or established fact, with live instructions taking precedence.
- **Response (`mode: "context"`)**:
  ```json
  {
    "status": "ok",
    "result": {
      "rendered": "<memory uri=\"viking://user/alice/memories/...\" ...>...</memory>",
      "digest": "",
      "entries": [
        {
          "uri": "viking://user/alice/memories/preferences/rust.md",
          "category": "preferences",
          "detail": "abstract",
          "score": 0.82,
          "text": "Prefer rustls-tls over OpenSSL for musl portability."
        }
      ],
      "stats": {
        "candidates": 4,
        "returned": 1,
        "used_tokens": 64,
        "rewrite": "off"
      }
    }
  }
  ```
  - Content selection priority: if `stats.rewrite == "no_relevant"`, emit nothing; otherwise `digest` (if non-empty) -> `rendered` (if non-empty) -> formatted `entries` (or `memories`/`resources`/`skills` list items).
  - `ov-agy recall` (§6) also shows how the hits came about. It reads `uri`, `category` (or `type`), `score`, `origin` (`actor_peer`, `self`, `other_peer`) and `detail` (`uri`, `abstract`, `overview`, `full`) of each entry, `uri`, `category` (or `context_type`) and `score` of each list hit, and of `stats` also `candidates`, `dropped`, `deduped`, `excluded`, `query_expansion`, `planned_queries` and `retrieval_errors`. Any of them can be missing, as on an older server. `retrieval_errors` says that a part of the search failed although the reply is a `200`.
- **After a failed command** (`recallOnError`, off by default; personal settings or `OPENVIKING_RECALL_ON_ERROR` only): a later model call of a turn (§5.1 says which) sends a search of its own for the experience memories:
  ```json
  {
    "query": "cargo build\nerror: linker `cc` not found",
    "mode": "context",
    "quotas": {"experiences": 5},
    "max_tokens": 1500,
    "score_threshold": 0.35,
    "query_expansion": "off",
    "exclude_uris": ["viking://user/alice/memories/experiences/known.md"]
  }
  ```
  - `query` is the command and the first eight lines of its output that read like an error message, each cut to 300 characters. `redactSecrets` and `recallQueryFilters` apply to it as to every recall query.
  - `score_threshold` and `peer_scope` follow the settings. The request names no session, because the server would count hits as shown that `ov-agy` then drops.
  - `exclude_uris` is `recallExcludeUris` plus the state's `recalled_uris` that name a single memory. A recalled text can also mention a folder, which would hide everything in it, or a URI the server cannot resolve, for which it refuses the whole request (`400 INVALID_URI`).
  - The deadline is 2 s, less when the hook's budget ends sooner. An error or a timeout injects nothing; no older endpoint is asked.
  - Only `entries` are read. Scores do not separate related from unrelated notes here, so an entry counts only when its `text` shares two different distinctive words with the query: `[a-z][a-z0-9_]{2,}` in lower case, without the words of every error message and without the folders of absolute paths. At most three entries and 2,400 characters of their text are injected.
- **By hand** (`ov-agy recall`, §6): the request the hook sends for the same message, after the same steps, with the same deadline (a recall that timed out before does not shorten it) and along the same fallback chain, but without `session_id`: the server creates the session a search names and records there what it returned. So `dedup_turns` has no effect, the server does not expand the query, because it does that with the messages of the session, and `redactSecrets` does not know what only a transcript reveals.
- **Experiences for a skill** (`skillExperience`, off by default; personal settings or `OPENVIKING_SKILL_EXPERIENCE` only): the model call after one that opened a skill (§5.1 says when) sends the same request for the skill, with the same deadline, redaction, filters and `exclude_uris`:
  - `query` is the name of the skill and, on a second line, its description, cut to 300 characters. Both come from the YAML block at the top of the file, as the tool call showed it; without a name there, the folder's name stands for it. No path, no other text of the file and nothing that the user wrote goes along.
  - An entry counts when its `text` has the name as a whole, whatever the case and with `-`, `_` and spaces being the same, or when it shares two different distinctive words with the query. Words that are common in descriptions of skills (`skill`, `wants`, `create`, ...) are not distinctive. The limits are those of a failed command. An entry that the same model call already gets for a failed command is left out.

### 2.4 Session Capture & Commit
- The worker reads completed messages from the full transcript when available and holds its cursor before an in-progress turn. Offline operations replay from `wal/<scope>/pending.jsonl` for the same URL, account, user, key and peer. The legacy `wal/pending.jsonl` is retained for manual recovery.
- **Tool parts**: a `PLANNER_RESPONSE` step's `tool_calls` (`[{name, args}]`, no ids) are answered by the next k result steps: `GENERIC` in the agy CLI, or the typed `RUN_COMMAND`, `VIEW_FILE`, `CODE_ACTION` and `LIST_DIRECTORY` of other Antigravity builds. They usually come in call order, but a call that fails at once (`INVALID`) can have its result written before the others, so results are matched by step index: call i of the planner step at index p is answered by step p + 1 + i, and results without a usable index fill the calls left over in step order. Each finished call becomes one part on the assistant message, in the combined form the sessions API documents:
  ```json
  {"type": "tool", "tool_id": "agy-<step_index>-<k>", "tool_name": "read_file", "tool_status": "completed", "tool_input": {"Path": "/repo/a.rs"}, "tool_output": "..."}
  ```
  - `tool_output` is the result content without its `Created At:` / `Completed At:` lines (or the step's `error` when the content is empty). Any terminal status other than `DONE` (`ERROR`, `CANCELED`, `INVALID`), or a non-empty `error`, sets `tool_status: "error"`; a backgrounded command that stays `RUNNING` is sent as `running`.
  - `call_mcp_tool` reports the inner tool: OpenViking's own server keeps bare names (`find`, `read`, ...) so the server recognizes them, other servers are named `<ServerName>/<ToolName>`, and `tool_input` is the MCP `Arguments`.
  - `finish` is control flow and never a tool part; its `result` (the only output of structured and subagent runs) is appended to the assistant text.
  - Until every result is written the cursor stays before the step. When the idle sweep or a compaction finalizes a conversation, an unanswered step at the end of the file is emitted with the results it has, but only once the transcript has not changed for the idle-commit period (`commitIdleSeconds` + 30 minutes). Until then agy may still be writing the missing results: a compaction happens mid-conversation, and a long turn keeps writing after the conversation state went idle. With idle commits off, only a compaction finalizes, so the step waits for its results or for the host to move on.
  - A line without its trailing newline is never read: agy ends every record with one, so such a line is still being written or is a failed append that agy rolls back (CLI 1.5.26, desktop app 2.39.0). A saved cursor past the end of the file, as an earlier release could leave after such a rollback, resumes after the last complete record instead of reading the transcript again from the top.
  - Text parts are sent verbatim and tool output up to `captureToolMaxChars` (default 1,000,000; the server externalizes large output). Longer values keep their head and tail around `[… N characters omitted by ov-agy …]`. `captureFilters` substitutions also rewrite tool inputs and outputs; only the text decides drop/keep. NUL characters are dropped from text, tool input and output (upstream `sanitizeCapturedText`), and so are `<relevant-memories>` blocks, the wrapper other OpenViking plugins inject.
  - **Redaction** (`redactSecrets`, off by default; personal settings or `OPENVIKING_REDACT_SECRETS` only): before a batch is cut to size, queued or sent, its text, tool inputs and tool outputs lose credentials: command-line passwords (`-p`/`--password`/`--token` style flags, `sshpass`, attached `mysql -p…`, `redis-cli -a`, `curl -u`, `docker login -p`, `openssl … pass:`, `echo … | sudo -S`, here-strings, `expect`/`pexpect` `send`), the input typed into a terminal after a password prompt (`manage_task` `send_input`), also when the model asked the user for it in between, secret-named environment and setting assignments, `scheme://user:pass@host` and `user:pass@host`, `Authorization` and API-key headers, Bearer tokens, known token formats, private key blocks (also cut off before their END line), "password is …" and "密码是 …", and the configured API key and secret extra headers. A secret found once is removed wherever it appears in the batch if it has at least 6 characters, or 10 when all of them are letters, because shorter ones occur in ordinary text. So are the secrets that the 2 MiB of the transcript before the batch reveal and, for a subagent, the last 2 MiB of its main conversation. Further back, and in what was sent before a secret was revealed, only the patterns above count. Where two secrets overlap, both go whole. A value goes as `[REDACTED]`, or `[REDACTED:<kind>]` where the kind is known; a JSON value under a secret-named key goes whole. Placeholders (`$VAR`, `${{ secrets.X }}`, `<password>`, `***`), code (`password: String`, `self.password`), hashes, ids and test output stay. Offline-queue entries are redacted again on replay, those of a conversation as one batch and without its transcript, so entries queued while redaction was off leave without their secrets once it is on.
  - **Redaction preview** (`ov-agy redact FILE`, `-` for stdin): prints a text as redaction leaves it in a captured user message, whether `redactSecrets` is on or off: the same rules, the same learning step over the whole text, the same configured key and headers. stdout holds the redacted text and nothing else, so a text without credentials comes back byte for byte. One line on stderr counts the markers the run put in, by kind (`redacted 3 values: 2 password, 1 github token`, or `nothing to redact`), and never shows a value. Unlike a capture, the preview has no tool calls, which are redacted by structure (a JSON value under a secret-named key and what was typed at a password prompt go whole), and it knows only the one text, while a capture also removes what the rest of its batch and the conversation before it reveal. It leaves out the steps that are not redaction: trimming, `captureFilters`, the size limit, and dropping NUL characters and injected blocks. It exits 0 when the text was processed, 2 when the input cannot be read, is not UTF-8 or is larger than 16 MiB, and 1 when stdout does not take the text (a reader that leaves early, as `head` does, is no failure). It writes no file, connects to nothing and logs nothing, also with `debug` on, and has no `--cwd`, because no workspace file can change what is redacted.
- **Private turns** (`privateMarker`: `#nomem` by default, or another word of at least 3 characters; personal settings or `OPENVIKING_PRIVATE_MARKER` only; empty, `off`, `none`, `false` or `0` switches it off): a user message that contains the marker is dropped with everything up to the next user message. Nothing of it is sent or queued, it counts as neither captured nor uncommitted, and with nothing else to send there is no request, so it creates no session. The marker counts in any ASCII case, and with a full-width `＃` for `#`, but only on its own: no ASCII letter, digit, `_` or `-` next to it, and no `/` or `#` before it. Other characters may touch it, as in `#nomem帮我看看`.
  - The worker decides from the transcript, whether or not a hook ran. It saves `cursor_in_private_turn` with the cursor, and looks at the last user message before the cursor again, because after a rewind agy writes other records at the same offsets. A cursor that stands inside such a record reads the whole record.
  - An older agy shortens a long message in the transcript (`truncated_fields`), and the marker can be lost with its end. `PreInvocation` sees the whole message and stores where each private one stands (`private_step`). A shortened message is therefore read only once a step of the model follows it, which is after the hook, or when a finalizing run finds the transcript unchanged for the idle-commit period.
  - `redactSecrets` learns from private turns too, so a password stated in one is removed from the public turns as well. `captureMode: "keyword"` looks at the public turns only.
  - Limits: the next message is captured again, also when the user sends it while agy still works on the private one. An earlier private turn stays in agy's own context, so a later answer can repeat it.
- **Message fields**: each message carries `turn_id`, the transcript step index of its user or planner step, and `created_at`, that step's time, when the transcript has them (both survive the offline queue). `captureAssistantTurns: false` sends user messages only; `captureMode: "keyword"` sends a batch only when one of its user messages matches the upstream trigger list (asking to remember, preferences, decisions, personal facts, contact details, in English and Chinese), and a dropped batch still advances the cursor.
- **Batching**: messages go to `POST /api/v1/sessions/{session_id}/messages/batch` (`{"messages": [...]}`, at most 100). A 404/405 falls back to one `POST .../messages` per message, which also creates a missing session. A non-retryable rejection retries that batch one message at a time, so a single bad message does not cost the others. A retryable failure queues the remainder.
- **Retryable failures** (queued to the WAL): transport errors and timeouts, `401`/`403` (kept until the credentials are fixed), `408`, `429`, `5xx`, a `409` whose error carries `details.retryable: true` (upstream's rule for a session that is busy committing), and a 2xx that is not an OpenViking envelope. Any other `4xx`, including a plain `409`, is a rejection. Delivery is at least once: the server gives every message a new id and only stores `turn_id`, so a message whose reply was lost, or whose replay was cut off before the queue was written back, is sent again and stored twice.
- **Commit policy** (as in the upstream plugins since OpenViking 0.5.8): between boundaries the server commits. Once a message has reached the session, the worker sets its policy with `PATCH /api/v1/sessions/{session_id}/config`:

  ```json
  {"auto_commit_policy": {"pending_token_threshold": 100000, "message_count_threshold": 0,
    "idle_timeout_seconds": 1800, "keep_recent_count": 0, "min_commit_interval_seconds": 0}}
  ```

  `pending_token_threshold` is `commitTokenThreshold`, `message_count_threshold` is `commitEveryTurns` (or 0), and `idle_timeout_seconds` is `commitIdleSeconds` (0 = off, else at least 300). The server checks the thresholds after every message write; the idle timeout needs `memory.session_auto_commit.enabled` on the server. The plugin always commits at a compaction (`autoCommitOnCompact`).
  - **Sent again**: the conversation state holds the accepted policy (`commit_policy`), the time of the request (`session_config_ms`), and which server accepted it for whom (`session_config_scope`, the identity scope of the offline queue). The request goes out again when the configuration changes, with the first messages to another server or identity, and with the first messages that are delivered more than 24 hours after that time. The state of an earlier version has neither, so its next capture sends the request once more. The reason for the 24 hours is a task of OpenViking 0.6.0, `directory_expire`: on request it deletes every session of the user without activity for N days, and the next message creates such a session anew, with the server's default policy or none, and without tags. N is at least 1, and accepting the request counts as activity, so the task cannot delete the session any sooner. A run that delivers no message sends the request only when the configuration has changed, because nothing shows that the session still exists.
  - **404**: with the code `NOT_FOUND` it says that the server does not have the session, unless the message is `Not Found`, which is the answer to an unknown path. Nothing is recorded then, and the next capture sends the request again, as after any other error. A 404 for an unknown path, a 404 without an OpenViking envelope and a 405 are taken for a server before 0.4.14: the state is marked `commit_policy_unsupported`, and the worker falls back to reading `pending_tokens` from `GET /api/v1/sessions/{session_id}` (or estimating uncommitted bytes / 4) and committing at the thresholds itself.
- **Event tags** (`eventTags`, `capture.event_tags` in a repository file, or `OPENVIKING_EVENT_TAGS`; none by default): the server puts them on the event memories it extracts from the session, and the MCP `search` tool filters by them. They travel in the request that sets the commit policy:

  ```json
  {"auto_commit_policy": {"...": "as above"},
    "memory_extraction_config": {"events": {"tags": ["team=core", "branch=main"]}}}
  ```

  - A tag is `key=value`, split at the first `=`; neither part may be empty. A key has up to 64 ASCII letters, digits, `_`, `.` and `-`; it cannot end in `-`, which the server reads as a subtraction, or be `memory_type`, which the server sets itself. A value has up to 128 characters, none of them a comma or a control character. A tag that breaks a rule is dropped with a warning in `ov-agy doctor`, as is every key after the 16th; of a repeated key the last value counts.
  - `{branch}` in a value is the branch checked out in the workspace when the worker runs. A tag with it is left out while there is none (a detached HEAD, no repository). No other `{name}` is allowed.
  - The accepted tags are recorded as `event_tags` in the conversation state. The request goes out again when they or the policy change, and in the other cases listed under **Commit policy**. When none are left, one empty list clears them. A session that never had any gets no `memory_extraction_config`.
  - A commit uses the tags of that moment, so turns captured before a branch switch and committed after it get the new branch. A commit that waited in the offline queue is sent before the tags, so its events have none when the replay also creates the session.
- **Idle sweep**: `SessionStart` starts a detached `ov-agy sweep` at most once per 10 minutes, skipping the conversation that is starting. The sweep:
  - replays the starting workspace's queue;
  - as a fallback for servers whose idle scheduler is off, finalizes every conversation idle for `commitIdleSeconds` + 30 minutes that still has uncommitted messages or an unread transcript tail: it catches up from the recorded transcript and commits with that conversation's own workspace and pinned peer. When nothing new is sent and `GET /api/v1/sessions/{session_id}` reports `pending_tokens: 0`, the server already committed, so only the local counter is cleared (`commit: "skipped"`). A 404 with the code `NOT_FOUND` has the same effect when it comes from the server that accepted the session's settings (`session_config_scope`): that server has deleted the session, and what was not committed with it. Any other server never had the session, so after its 404 the commit is still tried, and the messages stay counted when it fails. `commitIdleSeconds: 0` turns this fallback off as well;
  - removes per-conversation lock files untouched for 30 days, and state that is as old and no longer needed. agy can resume a conversation as long as its transcript exists, and only the state says how far the capture has come and what must not be captured: without it, the next turn would send the whole conversation again. So a state stays while its transcript exists. One that names no transcript (a version before 0.2.0 wrote it, or a hook before anything was captured) stays while it holds a cursor or a mark (`capture_off`, `private_step`). Right before the removal the sweep takes the state's lock and reads it again: one that has changed since the sweep listed it stays.

  States written before this version record no transcript path and are committed but never caught up, because their cursor may refer to the other transcript serialization.
- **Session ID Convention**: `agy-{conversationId}`
- **Append Message (`POST /api/v1/sessions/{session_id}/messages`)**:
  ```json
  {
    "role": "user",
    "parts": [
      {
        "type": "text",
        "text": "<sanitized message text>"
      }
    ],
    "peer_id": "github.com-org-repo"
  }
  ```
  - `role`: `"user"` or `"assistant"`.
  - `peer_id`: included when non-empty.
  - If the server returns `404 NOT_FOUND` because the session does not yet exist, `ov-agy` creates the session via `POST /api/v1/sessions` (`{"session_id": "agy-<conversationId>"}`) and retries `POST /api/v1/sessions/{session_id}/messages` once.
  - A write (message or commit) counts as delivered only when the reply is 2xx **and** a JSON object whose `status` is not `"error"`. A 2xx without an OpenViking JSON envelope, such as a gateway or SSO login page, is queued to the WAL like a network error, so the cursor never advances past undelivered turns.
- **Commit Session (`POST /api/v1/sessions/{session_id}/commit`)**:
  ```json
  {
    "keep_recent_count": 0
  }
  ```
  - Response: `{"status": "ok", "result": {"session_id": "...", "status": "accepted", "task_id": "...", "archived": true, "archive_uri": "viking://user/alice/sessions/agy-<conversationId>/history/archive_007"}}`. With nothing to archive the result says `"status": "skipped"` and names no archive.
  - **Summary** (`resumeArchiveInject`, off by default): the commit that a compaction of a top-level conversation starts also carries `"enable_working_memory": true`, and no other commit does: not the sweep's, not the one at the token threshold, not a subagent's, and not one that is replayed from the offline queue. The server then writes a summary to `<archive_uri>/.overview.md` in the background, which costs it one more model call and takes from under a minute to several minutes. When that fails after retries, the whole commit counts as failed. The summary covers the messages of this commit and builds on the newest summary in an earlier archive, so it lacks what the server's own commits took in between. The file starts with a YAML block between two `---` lines, then an empty line and the text; the server also reads files without the block. Servers before 0.5.0 write the summary with every commit and ignore the field.

### 2.5 Rule Search (`POST /api/v1/rules/search`)
- `ov-agy rule-search` sends the task context that the `/ov-rule-search` skill wrote, trimmed and, with `redactSecrets` on, without credentials:
  ```json
  {"task_context": "Goal: ...", "rule_probability_threshold": 0.65}
  ```
  The request model forbids other fields and takes 1 to 64,000 characters; the command refuses blank or longer input without sending it (exit 2). The threshold, from 0 to 1, goes only with `--threshold`; the server's default is `0.65`. The timeout is `timeoutMs` but at least 60 s, as for MCP tool calls, because the server's judge model scores the candidate Rules.
- `result` carries `rules` (`atomic_id`, `revision`, `scenario_id`, `probability`, `uri`, `content`), `scenarios`, `rendered`, `delivery` (`complete`, `rule_count`, `rendered_chars`), `scenario_selection`, and `judge` and `warning` when the server sets them. The command prints `rendered`, then the delivery, judge and warning; for `delivery.complete: false` it lists the URIs of the Rules without a `Compiled Rule URI:` line in `rendered`. `--json` prints `result` whole, and so does a reply without a `rendered` text, as OpenViking's MCP tool did.
- Errors use the standard envelope; a request that fails validation gets HTTP 400 `INVALID_ARGUMENT`. Every failure, including a 2xx that is not an envelope or carries `status: "error"`, exits 1 with the status, code and message on stderr; a 404 or 405 means a server without rule search.
- OpenViking 0.5.10 removed the MCP `rule_search` tool, which wrapped the same service call and returned `rendered`, or the JSON result when that was empty. OpenViking 0.5.8 already serves this endpoint with the same request model.

### 2.6 Forgetting a Conversation (`ov-agy forget`)
- **No peer**: the requests carry no `X-OpenViking-Actor-Peer`. With that header the server answers 403 for what another peer remembers. A conversation can have had several peers, and its state names only the last.
- **Records**: a commit leaves `archive_NNN/memory_diff.json` below `viking://~/sessions/agy-<id>/history`, which says what its extraction did to memories. `GET /api/v1/fs/tree?uri=<…/history>&output=original&show_all_hidden=true&level_limit=2&node_limit=100000` lists all archives with their files in one reply; an entry has a `rel_path` such as `archive_001/.done`. A session without a commit gets a 404. `GET /api/v1/content/read?uri=<…/memory_diff.json>` returns a record as a JSON string. A text the server could not tell is empty:
  ```json
  {"operations": {
    "adds": [{"uri": "viking://user/alice/memories/events/plan.md", "memory_type": "events", "after": "..."}],
    "updates": [{"uri": "...", "memory_type": "...", "before": "...", "after": "..."}],
    "deletes": [{"uri": "...", "memory_type": "...", "deleted_content": "..."}]
  }}
  ```
- **How a commit ended**: the server writes `.done` or `.failed.json` into the archive when its extraction has ended, and goes by these files itself. An archive with neither counts as running. A record appears before that and can still grow, so the command lists the files first and reads the records afterwards. An archive that has ended without a record, and a commit in `commit_count` without an archive, may have written memories nobody can list; the output counts them.
- **Which memories go** (`--memories`): those in the `adds` of the conversation's records and of those of its subagents, when their text (`content/read` without `raw`, compared without surrounding whitespace) is one that these records left there. A memory stays, and the output says why, when
  - it was changed later: its text is another one, or an update of the conversation replaced (`before`) a text that was not the conversation's own;
  - it may hold facts from other conversations, because
    - a commit of the conversation took something out of a memory, whoever wrote that one: a record has `deletes`, or an update whose `after` lacks a line of its `before`. The server merges, splits and moves memories by writing the facts anew in other words, and deletes a memory when it finds the same in another one. No record says which memory has them now, so all that the conversation created stay;
    - it is in `adds` twice, or the records lack one of its texts;
    - it is an Experience (`/memories/experiences/`), which the server builds from several conversations;
    - its stored form (`raw=true`) shows a write that is in none of the records. The form ends with the comment `<!-- MEMORY_FIELDS {…} -->`, whose JSON has a `version`: 1 for a new memory, and one more with each write. The memory stays when that is missing or higher than the number of its `adds` and `updates`. It is higher when an event gets the name of another event of the same day, or when two conversations create the same memory at the same moment: the server writes into the memory that is there and still lists it in `adds`. The memory also stays when the JSON has `source_extraction_ids`, because then one write was for several commits that arrived within seconds of each other;
  - the conversation only updated it;
  - it cannot be read or deleted. The sessions stay as well then, because they hold the list.

  An update that only adds links to other memories has an empty `before` and an `after` that was there already. With agent evolution or `memory.link_enabled`, both off by default, the server does not record all of these writes, so a linked memory can stay although nobody else wrote it. What a commit without a record wrote is none of the texts above, so a memory it changed stays as well. In the other direction, a conversation that only repeats what a memory says leaves no trace in it, and the server may have removed another memory that said the same. In both cases the fact goes with the memory.
- **Deleting a memory**: `DELETE /api/v1/fs?uri=<uri>`, never `recursive`, and only for an address below a `memories/` folder that ends in `.md`. It follows right after the comparison. The server has no conditional delete, so a change in the milliseconds between the two is lost. Before it answers, the server submits the deletion of the vector records and removes the file, so a search can find the memory for a moment longer; a file that is gone already is no error. The summaries of the folder (`.overview.md`, `.abstract.md`) can mention the memory for longer. For a folder of up to 32 entries the server writes them again in the background (`semantic_status: "queued"`); in a larger one it only counts the change (`"deferred"`) until the counted changes reach 10 % of the entries. After the delete of a file directly in `memories/`, such as `profile.md`, it writes no summary again.
- **Deleting a session**: `DELETE /api/v1/sessions/{session_id}` removes its messages, archives and records before it answers. A `GET` of the session then has to return 404 with the code `NOT_FOUND`; a 404 without that code, such as a proxy's page, says nothing about the session and counts as a failure. A session is never deleted while one of its commits runs, because the extraction would go on without it and nothing would list the memories it writes. The server also commits a session by itself, after a message that exceeds the policy's thresholds and when it is idle, so the command reads `commit_count` once more right before the delete and keeps a session that was committed since it was read.
- **A session that is not there**: the state counts the messages that were sent or queued (`total_captured_turns`). When some had been sent before the command asked and the server has no session of the conversation or its subagents, the command exits 1 and says why that can be: the session was deleted there, by hand or by the server's cleanup of old sessions, or the settings name another server than the one that has it. Entries that `forget` removes from the queue leave that count, and the deletion of the session sets it to 0, so a second run finds nothing missing. `learned` goes by the same rule and says the same. `retry` says only that there is no commit, because the list of archives it asks for gets the same 404 for a session that is gone as for one without a commit.
- **Expired sessions**: since 0.6.0 OpenViking deletes old data on request, with `POST /api/v1/tasks/emit` and the body `{"task_type": "directory_expire", "args": {"scope": "all", "older_than": "30d"}}`, or with `ov task emit --task-type directory_expire`. `older_than` is a whole number of days and has no default. `scope` is `all`, the default, or one of four: `sessions` takes whole sessions by their last activity, uncommitted messages and failed commits included, and only one with a commit that still runs stays; `events` takes the day folders of event memories (`memories/events/YYYY/MM/DD`), those of the user's peers included, and no other memory; `temp` and `memory_bucket` take the day folders of temporary uploads and of the images in memories. The task covers only what belongs to the user who asks. A request with a user or admin key starts it, one with a root key gets a 403, and nothing schedules it; only `temp` is also started by the server itself, after an upload. The plugin never sends it. Afterwards `learned` and `retry` have nothing to show, `forget --memories` has no list of the memories, and the next message of the conversation creates the session anew.
- **What it cannot delete**: memories the model wrote with the MCP `remember` tool, which the server does not link to a conversation, and sessions of subagents whose state is on another machine. The output says so.
- Each request gets `timeoutMs` but at least 60 s. The rules above are those of the OpenViking 0.5.10 and 0.6.0 sources (`server/routers`, `session/compressor_v3.py`, `session/memory`, `service/filesystem`). Previews were compared with a live 0.5.10 server; no deletion has been tried on one.

### 2.7 What a Commit Did (`ov-agy learned`)
- `learned` asks as `forget` does (§2.6): only `GET` requests, without a peer, each with `timeoutMs` but at least 60 s. It lists the archives with the same request, and the same files tell how a commit ended. It lists them first and reads their files afterwards, so what it shows of a commit that has ended is complete. Any request that fails, other than a 404 with the code `NOT_FOUND`, ends the command without a result.
- **Files of an archive**:

  | File | What is read of it |
  | :--- | :--- |
  | `.done` | that it is there, and its time: the extraction worked |
  | `.failed.json` | that it is there without a `.done`, and its time: the extraction failed. `error` says why; `stage`, `failed_at` and `skipped` are not read |
  | `messages.jsonl` | its time, for an extraction that still runs. Never its text |
  | `memory_diff.json` | what the extraction did to memories (§2.6). A commit that failed can have one too, with what was done before |
  | `.meta.json` | only by `ov-agy retry`: `phase1.messages_sha256`, the SHA-256 of `messages.jsonl` (§2.8) |

- **Times** are the `modTime` of an entry in the listing, such as `2026-12-22T08:55:34Z`. The server passes on what its storage says, so a fraction of a second and another offset are read as well. Without a time that can be read the output has `?`.
- **Changes**: a commit in several batches lists the changes of each batch in turn, so a memory can be in a record several times. It counts once: as added when it is in `adds`, else as changed, from the first `before` to the last `after`. One that is also in `deletes` counts there as well, because a record does not say what came last. `--diff` compares the two texts line by line, without blank lines and whitespace at the end of a line, and does not show that a line has moved. When the record lacks one of the texts, as for an update that only adds links, it says so.
- **Why an extraction failed**: `error` has the text of the model's provider or of the server. The first rule that fits names it, without regard to case:

  | Shown | Signs |
  | :--- | :--- |
  | `model output limit` | `output-token budget`, `finish_reason='length'` |
  | `quota used up` | `quota`, `billing` |
  | `rate limit (429)` | `429`; `rate_limit`, `rate limit`, `too many requests`, `cooling` |
  | `timeout (504)` | `504`; `timeout`, `timed out` |
  | `model not available (503)` | `503`; `overloaded`, `unavailable`, `no such model`, `model_not_found` |
  | `credentials refused (401)` | `401`, `403`; `unauthorized`, `forbidden`, `invalid api key` |
  | `no connection to the model` | `connection`, `connect error` |

  An HTTP code comes before the words, and of several codes the first one counts. Digits that belong to a longer number or a name are no code. Any other error is shown with its first 160 characters, with `…` for what looks like the address of a server.
- These are the rules of the OpenViking 0.5.10 and 0.6.0 sources (`session/session.py`, `session/archive_store.py`, `session/compressor_v3.py`, `session/memory/extract_loop.py`, `storage/viking_fs/_ops.py`).

### 2.8 Failed Extractions (`ov-agy doctor`, `ov-agy retry`)
When the extraction of a commit has failed, the server does not try it again by itself, and a later commit covers only its own messages. So it stays failed until somebody has it retried.

- **Which commits count**: `doctor` and `retry` go by the same rule. They take the conversations whose state on this machine changed in the last 7 days (`retry --days N`), list the archives of each with one request (§2.7), and count the commits whose `.done` or `.failed.json` is from these days; one that still runs counts by its `messages.jsonl`. When the time of an ended one is missing, its conversation is one they could not look at. Conversations with a `capture_off` in any data directory, and their subagents, are left out: they are forgotten or private. A session the server does not have has no commits. After a 401, a 403 or no answer no other conversation is asked about.
  - `doctor` takes the data directories its report is about, the 50 most recent conversations, and the errors of the 20 newest failed commits. It sends only `GET` requests, at most 8 at once, has 10 s for the listings and 15 s for everything, and says how many conversations it could look at. The errors it could not read are counted.
  - `retry` takes every data directory, without these limits. With an id it takes that conversation and its subagents, and all of their failed commits.
- **Request**: `POST /api/v1/sessions/{session_id}/archives/{archive_id}/retry`, without a peer:
  ```json
  {"expected_messages_sha256": "<64 lowercase hex digits>"}
  ```
  The hash is the one in the archive's `.meta.json`, and the server refuses the retry when its messages have another one. An archive without it, as older servers wrote them, is skipped. The request model also has `allow_ownerless_ready` and `allow_cancelled_failure`, for archives that somebody has looked at; they are never sent. The session, the archive and the hash are all that leaves the machine.
- **Replies**, `status` and `reason` being those in `result`:

  | Reply | What `retry` does |
  | :--- | :--- |
  | `accepted` with a `task_id` | waits for the end of that task |
  | `skipped`, `already_covered` | goes on with the next commit |
  | `skipped`, `archive_owned` or `session_busy` | the server is working on the session, so its other commits are skipped as well |
  | 412 | shows the server's reason, such as `Archive has no messages`, and goes on |
  | 404 with the code `NOT_FOUND` | the archive is gone; goes on |
  | 404 with that code and the message `Not Found`, any other 404, 405 | the server has no such endpoint, which came with OpenViking 0.5.4; stops |
  | anything else, or none | stops. The server may have started it, so the request is not sent again |

- **Task**: `GET /api/v1/tasks/{task_id}` once a second for 5 s, then every 5 s, until `status` is `completed`, `failed` or `cancelled`; `error` says why (§2.7). Afterwards the archive's `memory_diff.json` tells what was added and changed. The old `.failed.json` stays until the server starts, so it says nothing about the retry. When every question has failed for 2 minutes, or the task has not ended after 30, the command stops waiting. The server goes on with it, so nothing else is started.
- **Order**: the oldest failure first, one at a time, each at most once in a run, with 1 s between two because the server holds a session a moment longer than its task. `--limit N` counts the retries that were started. It stops at the first failure that the next commit would run into as well, which is every kind but `model output limit` and errors without a name of their own, and after two failures in a row.
- **Model output limit**: an answer of the server's model may have `vlm.max_tokens` tokens (`ov.conf`), 32768 when that is not set, and what the model writes while it reasons counts as well. An answer that is cut off there fails the commit. A retry runs into the same limit unless the answer happens to be shorter, so `doctor` and `retry` name the settings to change: a higher `max_tokens`, or a model that does not reason. Many providers switch that off with `"extra_request_body": {"thinking": {"type": "disabled"}}`. OpenViking puts `extra_request_body` into the body of every request to the model, and a provider that does not know a field in it may refuse them all.
- These are the rules of the OpenViking 0.5.10 and 0.6.0 sources (`server/routers/sessions.py`, `server/routers/tasks.py`, `session/session.py`, `session/memory/extract_loop.py`). On 2026-12-25 a server with 0.6.0 extracted a commit that had failed, in one `retry --yes` of about five minutes.

### 2.9 Importing Old Conversations (`ov-agy import`)
`import` finds the conversations of agy that the plugin never captured, such as those from before it was installed. With `--yes` it captures them as their hooks would have done.

- **Conversations**: every `~/.gemini/<product>/brain/<conversation>/.system_generated/logs/` with a transcript, `transcript_full.jsonl` before `transcript.jsonl`. One that has state in any data directory was seen by the plugin and is not part of the list, not even as left out. The state of an imported one goes to the data directory of its product, or to the one the environment names. A product where the plugin has never run has no such directory, so its conversations are not counted, and the output says so.
- **Their directories**: a transcript does not say where its conversation ran, but agy's index does. It is the table `conversation_summaries` in `~/.gemini/<product>/conversation_summaries.db`, a SQLite file, of which these columns are read:

  | Column | Use |
  | :--- | :--- |
  | `conversation_id` | the name of the directory in `brain` |
  | `workspace_uris` | a JSON list of URLs; the first `file://` one is the directory the conversation ran in |
  | `parent_conversation_id` | not empty for a subagent |
  | `title` | shown in the list |

  The file is opened for reading only. While agy has it open, `conversation_summaries.db-wal` and `-shm` are next to it and hold the newest rows, which are read as well. Without these two files it is opened with `immutable=1`, because SQLite would create them otherwise and leave them behind. When an index is missing, cannot be read or lacks a column, the conversations of its product are not counted, the output says why, and the command exits 1.
- **Sessions on the server**: `GET /api/v1/fs/tree?uri=viking://~/sessions&output=original&show_all_hidden=true&level_limit=1&node_limit=1000000`, without a peer and with `timeoutMs` but at least 60 s. The `rel_path` of each entry is the name of a session. `GET /api/v1/sessions` does not serve for this, because it returns at most 1,000. A 404 with the code `NOT_FOUND` means that there are none; any other failure ends the command. Without `--yes` this is the only request.
- **Left out** are, by the first rule that fits, conversations
  1. that agy's index does not have, or has without a local directory;
  2. of subagents, which the index tells by `parent_conversation_id`;
  3. whose directory does not exist any more, because the settings and the peer come from there;
  4. whose transcript changed in the last 30 minutes, because agy may still be working on them;
  5. of a directory with capture switched off, or that `bypassSession` or `bypassSessionPatterns` fits;
  6. that the server has as `agy-<id>`, or as `ag-<id>`, the name the official plugin gives them;
  7. whose transcript cannot be read;
  8. of which nothing is to be sent, for example because every turn is private.
- **Capture** (`--yes`), the oldest first by the time of the transcript. Each conversation is looked at again right before its turn: one whose transcript has changed since, or that has state by now, is skipped. Its state is written before anything is sent. When the command is interrupted, the idle sweep finds the state and sends the rest (§2.4), unless `commitIdleSeconds` is 0. Everything goes out as in §2.4 with the settings of the conversation's directory, followed by one commit, with two differences:
  - A last step of the model that has no results is sent without them, because they will not come.
  - Event tags with `{branch}` are left out. Nothing says on which branch the conversation ran.
- **Wait**: the next conversation is sent only when the server has extracted this one. The command lists the archives of the session (§2.7) once a second for 5 s, then every 5 s, until none of them runs. There can be several, because the server commits by itself at the token threshold. The limits of 2 and 30 minutes and the kinds of failure that stop the command are those of §2.8.
- **When the server does not take it**: if it takes nothing of a conversation, the state is removed, so that a later `import` offers it again, and the command stops. Messages or a commit that wait in the offline queue stop it as well; they go out by themselves (§2.4). If the server refuses single messages for good, the others are committed and the output counts the refused ones.
- No conversation has been imported into a live server yet; the listing has been compared with one.

---

## 3. MCP Streamable HTTP Endpoint (`/mcp`)

- The proxy requests `roots/list` from clients advertising roots and refreshes the first local workspace after `notifications/roots/list_changed`. Installed plugins fall back to personal configuration when the host provides no local root. A request waits at most 2 s for the answer, then goes out with the workspace known so far, which at the start is none; an answer that arrives later applies from then on, unless the proxy has asked again since. Only a list of roots changes the workspace, also when it is empty or names no local folder. An error changes nothing. A workspace with another identity ends the MCP session, and the next request opens a new one.
- **Transport**: Stdio newline-delimited JSON-RPC 2.0 <-> `POST {base_url}/mcp`.
- **Headers**:
  - `Content-Type: application/json`
  - `Accept: application/json, text/event-stream`
  - `MCP-Protocol-Version: 2025-03-26` (updated from negotiated `initialize` result `protocolVersion` if returned). OpenViking 0.5.10 and 0.6.0 run MCP SDK 2.3, which accepts `2024-11-05`, `2025-03-26`, `2025-06-18` and `2025-11-25`; an `initialize` through the proxy to 0.5.10 on 2026-12-23 negotiated `2025-11-25`. Its `serverInfo.version` is empty, and the proxy does not read it.
  - `Mcp-Session-Id: <session_id>` (captured from `mcp-session-id` response header on `initialize` and sent on all subsequent requests)
- **Response Handling**:
  - `202 Accepted` / `204 No Content` / empty body for notifications: no output written to `stdout`.
  - `application/json`: single-line compact JSON + `\n` written to `stdout` and flushed immediately.
  - `text/event-stream`: parsed via `eventsource-stream`; each non-empty JSON-RPC `data` event is compacted onto a single line + `\n` and flushed immediately.
- **Tool annotations**: replies are re-serialized onto one line but otherwise unchanged, so the `annotations` in `tools/list` reach agy as the server sent them. Since CLI 1.6.0 (changelog), Auto mode on consumer accounts approves an MCP call by itself when the tool advertises `readOnlyHint: true` and not `destructiveHint: true`; explicit Deny and Ask rules still apply. The desktop app does the same since 2.43.0 (release notes). OpenViking annotates each tool for its most consequential mode (`openviking/server/mcp_endpoint.py`). OpenViking 0.5.10 and 0.6.0 list the same 18 tools: `find_mcp_tools`, `find`, `read`, `download`, `list`, `tree`, `grep`, `glob` and `session_history` are read-only, while `search` (which can take a `session_id`), `remember`, `write`, `edit`, `add_resource`, `add_skill`, `rm`, `mv` and `invoke_mcp_tool` are marked destructive, so Auto mode reviews them as before (checked with `tools/list` through the proxy on 2026-12-23 for 0.5.10, in the source for 0.6.0). 0.5.10 removed `rule_search` (see §2.5), `health`, `list_watches`, `cancel_watch`, `get_acl`, `set_acl`, `list_users`, `list_groups`, `privacy_tree`, `privacy_resolve` and `privacy_upsert`, renamed `forget` to `rm`, and added `mv`. The proxy forwards whatever the server lists; the skills name the 0.5.10 tools and the older names.
- **Concurrency**: `initialize` is forwarded on the reader, and so is `notifications/initialized` when the server returned an `Mcp-Session-Id`, because a stateful server refuses requests until it has seen it (alone or inside a batch). Every request with both a `method` and an `id` runs on its own task, at most 16 at once, so a slow `search` does not hold up a parallel `read`. Every other notification, `initialized` on a stateless server, and the host's replies to server requests (an `id` but no `method`, forwarded without expecting an answer) run on tasks of their own, at most 16 more, so a `notifications/cancelled` never waits behind slow requests and a stateless server's `initialized` round trip does not hold up `tools/list`. Replies carry their ids and may be written out of order; each reply is one atomic line. On stdin EOF the proxy waits for everything in flight, then deletes the session.
- **Session Recovery (`400` / `404`)**:
  - When a non-`initialize` request with a cached `initialize` payload receives HTTP `400` or `404` (the upstream proxy treats both as an expired session), `ov-agy` clears `mcp-session-id`, replays `initialize` + `notifications/initialized` once to acquire a fresh `mcp-session-id`, and retries the original request once. Concurrent requests that hit the same expired session replace it only once. When the replay fails, these requests fail and the next one replays it again; the old `mcp-session-id` is not sent any more.
  - Anything that replaces the session (400/404 recovery, a roots change to another identity, new credentials) waits for the requests still in flight on the old one. A notification to a stateless server is bound to no session and goes with a copy of the connection, so a roots change does not wait for it.
- **Credential Reload (`401` / `403`)**: the proxy remembers the size and modification time of `ovcli.conf` and `ov.conf`. When a request or `initialize` is rejected with 401/403 and either file changed since it was read (`ov config switch`, `ov-agy setup`), the proxy reloads the configuration for the current workspace, reconnects with the new identity and retries once. Unchanged files leave the error to the host.
- **Error Frames** (written with the request's `id`):

  | Code | Cause |
  | :--- | :--- |
  | `-32001` | Transport failure, 401, or 403. The 403 message names `server.root_api_key` as the cause only when the configured key matches it; otherwise it mentions both the root key and a gateway rule. |
  | `-32002` | Any other HTTP status, a 400 or 404 that recovery could not fix, or a non-JSON-RPC 200 body (for example an SSO login page). |
  | `-32004` | The request outlived the 60 s request timeout; the server may still finish it. |
  | `-32700` / `-32600` | A stdin line that is not JSON, or not a JSON-RPC object or array. |
- **Shutdown**:
  - On `stdin` EOF the proxy waits for the requests in flight, then, with an active `mcp-session-id`, sends `DELETE {base_url}/mcp` with a `1s` timeout before exiting.

---

## 4. Configuration Files (`ovcli.conf`, `ov.conf`, `.openviking/config*.json`)

1. **Enablement Priority**:
   - `OPENVIKING_MEMORY_ENABLED` (`0|false|no|off` -> disabled; `1|true|yes|on` -> enabled)
   - `enabled` boolean in `ovcli.conf` (`plugin.antigravity.enabled` -> `plugin.enabled`) or `ov.conf` (`antigravity.enabled`)
   - File existence: enabled if `ovcli.conf` or `ov.conf` exists; silently disabled otherwise.
2. **Credential & Connection Priority** (honoring `OPENVIKING_CREDENTIAL_SOURCE=cli|env|auto`):
   - `OPENVIKING_URL` / `OPENVIKING_BASE_URL`, `OPENVIKING_API_KEY` / `OPENVIKING_BEARER_TOKEN`, `OPENVIKING_ACCOUNT`, `OPENVIKING_USER`, `OPENVIKING_PEER_ID`
   - Workspace `.openviking/config.local.json` and `.openviking/config.json` can override the peer and behavior settings. URL, keys and tenant identity come from the personal configuration or environment.
   - `OPENVIKING_CLI_CONFIG_FILE` or `~/.openviking/ovcli.conf` (`url`, `api_key`, `account`, `user`, `actor_peer_id`, `plugin`, `plugin.antigravity`)
   - `OPENVIKING_CONFIG_FILE` or `~/.openviking/ov.conf` (`server.url` or `server.host` + `server.port`, `server.root_api_key`, `antigravity`)
   - Default URL: `http://127.0.0.1:1933`.

---

## 5. Antigravity CLI (`agy`) Hook Wire Schemas

All `agy` hook payloads use `camelCase` JSON on `stdin` and expect a single JSON object on `stdout` with exit code `0`.

Desktop app 2.43.0 starts rolling out workspace trust: in a folder the user has not trusted, it blocks repository-level hooks and MCP servers and executable plugin components (release notes). They do not say whether a plugin installed for the user counts; when the hooks stop running in a new folder, check its trust first.

### Common `stdin` Fields
```json
{
  "conversationId": "ec33ebf9-0cba-4100-8142-c61503f6c587",
  "workspacePaths": ["/path/to/workspace"],
  "transcriptPath": "/path/to/.gemini/antigravity-cli/brain/<id>/.system_generated/logs/transcript.jsonl",
  "artifactDirectoryPath": "/path/to/.gemini/antigravity-cli/brain/<id>",
  "modelName": "auto",
  "lastUserInput": "Explain the module boundaries",
  "hookEventName": "PreInvocation",
  "cwd": "/path/to/workspace"
}
```

`ov-agy` takes the workspace from `workspacePaths[0]`, else from `cwd`. `cwd` is the agent's working directory, where its commands run by default, and not the hook process's: agy starts a plugin's hooks in the plugin folder, which is why `hooks.json` can call `./scripts/ov-agy`. Since CLI 1.5.31 (changelog), shell commands in a conversation without a workspace run in that conversation's own `scratch/` directory instead of agy's launch directory, so that is the `cwd` such a conversation reports. The folder is normally outside any Git repository, so with the default `git` peer source and no configured peer ID (such as `OPENVIKING_PEER_ID`), the hooks send no `X-OpenViking-Actor-Peer` there; a configured peer ID is still sent.

### 5.1 `SessionStart` & `PreInvocation`
- agy 1.5.16 restores history on ACP `session/load`. The next prompt sends `PreInvocation` without another `SessionStart`. It can recall newly stored memories.
- `SessionStart` injects an `<openviking-session>` status block and `<openviking-context source="startup">` (profiles, memory index, skill catalog and, with `resourceIndex`, the resources, capped at `sessionStartMaxBytes`), records it in `<plugin data>/last-inject.md`, and starts the idle sweep. Building the block is bounded by `sessionStartTimeoutMs` (default 10000, 1000–28000; each request gets that budget less 500 ms), inside the 30 s `hooks.json` timeout.
- **When memory does not work** as a conversation starts, `SessionStart` returns a step that only the user sees, as in §5.3. Its first sentence says why: `OpenViking: the server does not answer, so this conversation starts without memories.` when `GET /health` gets no connection, no reply in time or one that is not JSON, such as the login page of a gateway; `OpenViking: the server refuses the API key (401), so this conversation starts without memories.`, or `(403)`, when `/health` refuses the key or, because older servers answer `/health` without looking at it, `GET /api/v1/system/status` does (`the server asks for an API key (401)` when none is set); `OpenViking: the server answers with an error (503), so this conversation starts without memories.`, with the code it was, for any other HTTP error from `/health`. `Messages are kept and sent later.` follows when `autoCapture` is on and a message that fails in the same way goes to the offline queue (§2.4), which it does not after a 404, for example. The last sentence is `Run /ov-doctor to find out why.` The other reads have no say in it: a failed `/health` ends the wait for them, and when only they fail or hang, the model gets what has come. After a failed `/health` the model gets nothing but the warning about a root key, if there is one, in a second step behind the line; when only `/api/v1/system/status` refuses the key, the second step is the usual block. There is no line in subagents, in bypassed sessions and directories, with the plugin disabled and in a resumed conversation, for which agy does not run the hook; `usageView` does not switch it off. agy's hook reference (1.6.4) says that `SessionStart` "accepts the same step types as `PreInvocation`". In a headless run of agy 1.6.4 (2026-12-25) the model got the second step and nothing of the line. That the terminal shows the line has not been seen yet: the output and the transcript of such a run do not contain it.
- **Newer versions of the plugin** (§7): `SessionStart` starts a check in the background when one is due, and does not wait for it. What is known by the time it answers, mostly from an earlier check, is shown in another step that only the user sees, after the one on the server: once that the plugin was updated, or at most once in 24 hours that a newer version is there. Neither happens in subagents, in bypassed conversations or while the plugin is disabled.
- **Resources in the startup block** (`resourceIndex`, off by default; §2.2 has the requests): the last part of the block, also of the one after a compaction, is `<available-resources>`. It has at most 20 entries and 1,500 characters: first what is named like the current repository, then the newest by `modTime`, each with its name and the first 100 characters of its abstract, and a line that says how many are left (`at least` when a listing reached its limit of 200). Under `sessionStartMaxBytes` the memory index makes room for it, up to a quarter of the limit; the profiles and the skill catalog lose nothing to it, and when they leave too little, it is the list that shrinks.
- **Subagents**: since 1.5.22 agy runs hooks inside subagents, with `rootConversationId` naming the top-level conversation. When it differs from `conversationId`, `SessionStart` and `PreInvocation` inject nothing and `PostInvocation` shows no source line. `Stop` captures the subagent as its own session `agy-<subagent id>` unless `skipSubagentSessions` is on; a compaction inside a subagent is committed the same way. The worker writes `root_conversation_id` into the subagent's state before it sends anything, and when the conversation named there has `capture_off`, it gives the subagent the same mark and stops.
- **Private turns** (§2.4): on `invocationNum` 0, `PreInvocation` looks for the marker in `lastUserInput` and in the latest user message of the transcript; either is enough. A transcript with fewer than `initialNumSteps` steps still ends with an earlier message, which does not count. The answer is stored as `private_turn`. A message sent with agy's "Send Immediately" joins the running turn, so later calls look for the marker too, until they find one; the turn is then private from that message on. In a private turn a short note, `<openviking-context source="private-turn">`, takes the place of the recalled context; the startup block still comes back after a compaction. A subagent whose `PreInvocation` (any `invocationNum`) or `Stop` finds `private_turn` in the state of its top-level conversation gets `capture_off: "private"`, for good: its own transcript says nothing about the marker. A subagent of an earlier turn can get a task in a private one while its worker still sends and holds its lock; its own `private_step` then keeps the task out, and its next hook turns capture off.
- After a compaction, when the conversation is captured and the server reports version 0.5.7 or later on `/health`, a second block `<openviking-context source="session-history">` follows the startup block. It names the session (`agy-<conversationId>`) and the `session_history` MCP tool's `search` / `read` / `overview` actions; agy's MCP calls carry no conversation id, so the model is told to pass `session` itself. Capture strips the block like every `<openviking-context>`.
- **`PreInvocation` additional `stdin` fields**: `invocationNum` (zero-based integer; the user's message is recalled for only on 0), `initialNumSteps` (integer, the number of transcript steps when the call starts). The hook can start before the last of them are in the transcript. While the highest `step_index` plus one is below that number, the first call of a turn and one that looks for a failed command or an opened skill read the transcript again every 50 ms, for at most 300 ms. If the user's message is still missing then, `lastUserInput` stands for it, but a text equal to the message before it, which has an answer, gets no recall: it looks like a wake-up by a finished background task.
- **After a failed command** (`recallOnError`, off by default): with `invocationNum` above 0, `autoRecall` on, outside subagents and private turns, `PreInvocation` reads the newest `PLANNER_RESPONSE` and the results of its tool calls. If a `run_command` call failed with an error message, it searches for that failure (§2.3; the last one when several failed) and injects the notes it finds as `<openviking-context source="command-error">`, after the compaction block if there is one. Capture strips the block like every `<openviking-context>`, and the source line (§5.3) lists the notes.
  - A command that ended has a result step with status `DONE` and this `content`; the time lines can occur twice, and for a large output a sentence that names a log file and the line `Here is a preview with the middle of the output truncated:` come before the exit code:
    ```text
    Created At: 2026-12-24T03:00:00Z
    Completed At: 2026-12-24T03:00:02Z
    Command exited with code 101.

    Command output:
    <output>
    ```
    Another sentence stands there for code 0. Newer versions add an integer `exit_code` to the record, which wins. A command can print the same sentence, so only the lines above the first `Command output:` count.
  - Without an error message in the output (`error`, `failed`, `not found`, ... in English, Chinese or Japanese) there is no search: `grep` exits with 1 when nothing matches.
  - When the transcript is still behind after those 300 ms, this call does without the search.
  - A conversation gets at most five searches, one per failure. The state records each before the request (`error_searches`, §6), so a slow server is not asked for it again; if the state cannot be written, there is no search.
- **Experiences for a skill** (`skillExperience`, off by default): under the same conditions, `PreInvocation` looks in the newest `PLANNER_RESPONSE` for a call that read a file named `SKILL.md`, searches for that skill (§2.3) and injects the notes that fit as `<openviking-context source="skill-experience">`, after those on a failed command. The rest is as for these: the source line, the transcript that is behind, the capture.
  - The calls are `read_file` (`Path`), `view_file` (`AbsolutePath`) and the MCP tool `read` of OpenViking with `viking://.../skills/<name>/SKILL.md`, alone or among several files. They count once they have ended without an error. Edits and writes do not.
  - agy's file tools put a number before each line (`1: ---`). The MCP tool returns the text as it is, and of several files each below a line `=== <uri> ===`; a file without a YAML block is passed over there, since it can be an error message.
  - One model call searches for one skill: the first of the step that the conversation has not searched for. A conversation gets at most five of these searches. The state records each before the request (`skill_searches`, §6).
- **Summary after a compaction** (`resumeArchiveInject`, off by default): when the server has accepted the commit that asked for a summary (§2.4), the worker stores its `archive_uri` and the time as `pending_summary` in the state. Later calls of `PreInvocation`, whatever their `invocationNum`, look for the file with `GET /api/v1/content/read?uri=<archive_uri>/.overview.md&raw=false`: 45 s after the commit at the earliest, then at most every 30 s, for at most 1 s each time, and no more after 10 minutes. A 404, any other failure and a file without a text all mean that it is not there yet. The first call that gets it injects the text without the YAML block, cut at `resumeArchiveMaxChars`, as `<openviking-context source="session-summary">` between the compaction block and the recalled context, and removes `pending_summary`.
  - Hooks of one conversation can run at the same time. Whether to look, and who gets the summary, is therefore decided inside an update of the state; without the update there is no request and no summary.
  - A newer compaction ends the wait for the summary of the one before. A commit that was queued, refused, skipped or answered without an `archive_uri` leaves nothing to wait for.
  - In a private turn there is no request, and the summary stays pending. Subagents and conversations with `capture_off` get none.
- **`stdout` (Context Injected)**:
  ```json
  {
    "injectSteps": [
      {
        "systemMessage": { "systemMessage": "<openviking-context>\n...\n</openviking-context>" }
      }
    ]
  }
  ```
  - **Safety Invariants**: Never emit `systemMessage.metadata` on model context. agy 1.5.16 no longer panics on it, but a step carrying `metadata.user_markdown` is hidden from the model entirely, even when `systemMessage` is non-empty (verified live; older builds panicked in `proto_utils.go`). Never emit `decision` on `SessionStart`, `PreInvocation`, or `Stop`.
  - agy 1.5.16 does not fire `SessionStart` on `--conversation` resume or after `/compact`; after `/compact`, 1.6.4 does not either. Compaction appends a `CHECKPOINT` transcript step holding a model-written summary, so injected startup context is not preserved verbatim. On the next `PreInvocation` (any `invocationNum`), `ov-agy` finds a `CHECKPOINT` newer than the one it last saw, injects the startup block again as `<openviking-context source="compaction">`, and, with `autoCommitOnCompact`, starts a detached `ov-agy worker --finalize` that commits the session (with `--with-summary` when `resumeArchiveInject` is on).
- **`stdout` (No-Op / Error Fallback)**: `{}`

### 5.2 `PreToolUse` (`hook pre-tool`)
- The hook always answers with an explicit decision: `deny` for a `viking://` location, `ask` otherwise. agy knows the decisions `allow`, `deny`, `ask`, `force_ask` and `deny_unless_prior_grant`. A reply without a decision (`{}`, or one with only `reason` or `overwrite`) denies the call in the agy CLI before 1.5.30, which made `decision` optional and defaults it to the normal permission checks, and in the desktop app before 2.41.1, whose release notes say it now allows such a call. A hook that fails (a timeout, a crash, invalid JSON or an unrecognized decision) fails the call in the CLI before 1.5.25 and in the desktop app before 2.39.0; later versions log the error and let the call through. An explicit `ask` works on all of them: for a tool with a static permission resource (`read_file(<path>)` or `write_file(<path>)`) agy checks that resource as if no hook ran. That was measured on 1.5.16; on 1.5.30 only a headless `read_file` inside the workspace has been checked since (below). The hooks reference, unchanged from 1.5.30 to 1.6.0, describes `ask` as a prompt that respects the Always Allow cache. Since CLI 1.5.27, `ask` on a tool without a static permission resource, such as `search_web`, prompts for a one-time approval in interactive sessions and is denied in headless (`-p`) or autonomous runs, so `hooks.json` matches file tools only: `.*(file|dir|grep|glob|notebook|find_by_name|codebase_search|view_code_item).*`.
- **`stdin`**:
  ```json
  {
    "toolCall": {
      "id": "toolu_01",
      "name": "view_file",
      "args": {
        "AbsolutePath": "/path/to/file.rs"
      }
    },
    "stepIdx": 4
  }
  ```
  *(Flat aliases `toolName` and `toolInput` are also accepted for test/harness compatibility.)*
- **`stdout`**:
  - A location argument (key ending in `path`, `file`, `directory`, `folder` or their plurals; in an array, any element) beginning with `viking://` (case-insensitive):
    ```json
    {
      "decision": "deny",
      "reason": "viking:// URIs are OpenViking virtual paths, not local filesystem paths.\nUse the OpenViking MCP read tool instead.\nExample: read(uri=\"viking://~/memories/foo.md\")"
    }
    ```
    The reason follows the upstream guard and names the OpenViking MCP tool for the call: `read` for reads, `write` for writes, `edit` for replacements and edits (`sed` only as a whole word), `list` for listings, `glob` for `find_by_name` and other find or glob tools (a bare name pattern such as `*.md` becomes `**/*.md`, since `find_by_name` searches recursively), `grep` for `grep_search`, and `search` (with `target_uri`) for other search tools. A write or edit under a skills root (`viking://~/skills`, `viking://user/<id>/skills`, `viking://agent/skills`) points to `add_skill` instead, because the user's skills are read-only to `write` and `edit` and a plain write under the shared root skips installation: `data` for the root, a skill directory or its `SKILL.md`, `path` for any other file, plus `target_uri="viking://agent/skills"` for shared skills. Examples use the server's parameter names (`grep` takes `pattern` as a list) and JSON-quote the values they copy from the call, clipped to 120 characters.
  - Every other call that reaches the hook, including unparseable input and `OPENVIKING_MEMORY_ENABLED=0`: `{"decision": "ask"}`.
  - Verified against agy 1.5.16: `{}` and `{"decision": ""}` deny the tool call, and a hook that times out fails it. `ask` is neutral for file tools: with `always-proceed` and in interactive Auto mode the call proceeds without a prompt, exactly as without the hook. `allow` auto-approves and would bypass the user's own `ask` rules, so it is never emitted.
  - Observed on agy 1.5.30 (`ov-bench live`, 2026-12-14): in headless stream-json runs (`-p` with no `--mode`), a `read_file` of a file inside the workspace proceeded after `ask`, and agy logged no hook failure. A read outside the workspace, interactive sessions and the other permission modes were not tried.
  - Hook-side tool names come from agy step types, not from the model-facing tool list. The agy CLI toolset reports `read_file {Path}`, `write_file {Path, Content}` and `edit_file {Path, Target, Replacement}`, while listing and search go through `run_command`, which the guard does not match. The Antigravity app's `view_file`, `write_to_file`, `replace_file_content`, `multi_replace_file_content`, `list_dir`, `grep_search` and `find_by_name` stay in the matcher. Tools without a local path, such as `search_web`, `read_url_content`, `view_content_chunk` and `read_terminal`, are left out, as is any name without `file`, `dir`, `grep`, `glob` or `notebook` other than the three listed in the matcher.
  - Cold start: until the release binary is cached, `scripts/ov-agy` answers hooks immediately (`ask` for `PreToolUse`, `{}` otherwise) and starts one background download. `statusline` (§5.5) does the same and prints nothing; only `mcp-proxy` and other commands wait for the download.

### 5.3 `PostInvocation` (`hook post-invocation`)
- **`stdin`**: the `PreInvocation` fields.
- **Behavior**: reads the transcript tail without network access. Only when the newest model step is a final answer (status `DONE`, no tool calls besides `finish`) does it report, once per user turn, the sources the turn used: the URIs recalled for that turn plus the `find`/`search` queries and `read` URIs of OpenViking MCP calls made since the user's input.
- **`stdout`**: a user-only step, which `SessionStart` can return as well (§5.1); agy renders `user_markdown` inline and the model receives nothing:
  ```json
  {"injectSteps": [{"systemMessage": {"systemMessage": "", "metadata": {"user_markdown": "OpenViking · 3 sources · 2 memories · 1 resource · 1 read"}}}]}
  ```
  `usageView=expanded` adds one line per source; `usageView=off` or `usageOutput=footer` makes the hook answer `{}`. After a private turn the line is `OpenViking: private turn, not recalled and not saved`.

### 5.4 `Stop` (`hook stop`)
- **`stdin`**:
  ```json
  {
    "executionNum": 1,
    "terminationReason": "NO_TOOL_CALL",
    "error": "",
    "fullyIdle": true,
    "continuationActive": false
  }
  ```
- **Behavior**: When `terminationReason` is not `"error"` / `"ERROR"`, whatever `fullyIdle` says, spawns `ov-agy worker` detached with `Stdio::null()` streams and immediately writes `{}\n` to `stdout`, as the upstream plugin captures on every Stop. A Stop that leaves background work running loses nothing: results still running stay behind the cursor until a later Stop. In a subagent the worker gets `--root-conversation-id`; with `skipSubagentSessions`, and in a private turn (§5.1), the Stop of a subagent is skipped.

### 5.5 Status Line (`statusline`)
- agy's CLI can show the output of a command in its status bar. This is no hook, and the plugin edits no settings: the user adds the command to the CLI's `settings.json`.
  ```json
  {"statusLine":{"type":"command","command":"sh ~/.gemini/config/plugins/openviking/scripts/ov-agy statusline","stack_with_default":true}}
  ```
- From agy's documentation, not checked live: agy runs the command with `sh -c` at most once per 300 ms, kills it after 5 s, and switches it off after 30 failures in a row. ANSI colours are allowed.
- **`stdin`** (`snake_case`, unlike the hooks):
  ```json
  {
    "conversation_id": "ec33ebf9-0cba-4100-8142-c61503f6c587",
    "cwd": "/path/to/workspace",
    "workspace": { "current_dir": "/path/to/workspace" },
    "terminal_width": 120,
    "agent_state": "...",
    "email": "someone@example.com"
  }
  ```
  `ov-agy` uses the conversation, the workspace (`workspace.current_dir`, else `cwd`, else its own working directory) and the width. It reads at most 1 MiB, never reads a terminal, and prints, logs and stores nothing of the input, in debug mode either.
- **`stdout`**: one line with exit code 0 for any input, such as `OpenViking capturing · recall 4 memories, 0.8 s · queue 12`. It comes from local files and the environment alone: no request, no other process. The parts:
  1. `OpenViking` and the first state that applies: `off` (the plugin is disabled) or `bypassed`, both of which end the line, `not captured (<reason>)` (`capture_off` in the conversation's state), `private turn` (`private_turn`, there), `capture off` (`autoCapture`), else `capturing`.
  2. The recall: `recall off` (`autoRecall`), or how the last recall of this conversation ended (`last_recall` in its state): `recall 4 memories, 0.8 s`, `nothing relevant` or `recall failed`. The count is that of the sources the recalled text named, and is left out when it named none. In a private turn there is no such part.
  3. `queue <n>`: the entries in the offline queues of the data directory, over all scopes.
  4. `update <version>`: a newer version of the plugin that waits for the user (§7). With `updates: auto` that is one that could not be installed, or one with a new major number.
- Without a conversation id, `capturing`, `not captured`, `private turn` and the last recall are left out, since they are about a conversation.
- The data directory is the one a variable names (rule 2 in §6), else the one that has state for the conversation, else the CLI's. Without any, the line shows the settings only.
- `not captured`, `recall failed`, `queue <n>` and `update <version>` are yellow unless `NO_COLOR` is set and not empty. A line wider than `terminal_width`, in characters without colour codes, loses the recall first; then its end is cut with `…`.

---

## 6. Local State and Commands

Files in the plugin data directory (`OPENVIKING_PLUGIN_DATA`, by default `~/.gemini/<product>/plugin_data/openviking` under agy):

| File | Writer | Content |
| :--- | :--- | :--- |
| `state/<conversation>.json` | worker, hooks, `forget` | Transcript cursor, uncommitted turns and bytes, pinned peer, last checkpoint, recall and usage bookkeeping. `capture_off`, when set, says why the conversation is not captured (`ov-agy forget` sets `forgotten`): the worker and the sweep send and commit nothing of it, a queue replay drops what it had queued, and recall searches without a `session_id` (the server creates the session a search names). `root_conversation_id` says which conversation a subagent belongs to. The sweep keeps the file as long as the transcript exists (§2.4). `private_turn`, `private_step` and `cursor_in_private_turn` keep private turns out (§2.4). `error_searches` holds a signature of each failed command searched for (`recallOnError`): a hash of the program name and the error messages without paths, numbers and hex strings. `skill_searches` holds a hash of the name of each skill searched for (`skillExperience`). `pending_summary` names the archive that will have the summary of the last compaction (`resumeArchiveInject`), when it was asked for (`requested_at_ms`) and when a hook last looked (`last_look_ms`). |
| `wal/<scope>/pending.jsonl` | worker | Offline queue for one URL/account/user/key/peer scope; entries expire after `pendingTtlDays` or `pendingMaxRetries`. |
| `last-recall.json` | `PreInvocation` | `outcome` (`injected`, `no_relevant`, `failed`), `via` (`context`, `recall`, `find`), latency, the deadline it had (`deadline_ms`), query and injected sizes in characters, error. `timed_out_at_ms` says when a recall last ran out of the most time it can have, and is gone once the server answers one (§2.3). |
| `last-capture.json` | worker | `turns_captured`, `turns_queued`, `turns_failed` (rejected for good), `batches`, `pending_tokens`, `commit_threshold`, `commit` (`committed`, `queued`, `failed`, `skipped`, `pending`), error. |
| `last-inject.md` | `SessionStart`, `PreInvocation` | The last startup or compaction block, headed by `<!-- source=... at=<epoch ms> -->`. |

Commands that read them:

- `ov-agy doctor [--json] [--offline] [--timeout-ms N] [--cwd DIR] [--host cli|desktop|ide|all]`: sections of `ok`/`info`/`warn`/`fail` findings, each problem with a `fix`. The human report exits 1 when any finding fails; `--json` exits 0 and carries `ok`, `sections`, and the flat fields (`health_ok`, `server_user`, `server_role`, `server_ready`, `mcp_status_code`, `mcp_tool_count`, `data_dirs`, `warnings`, ...). An entry of `data_dirs` names the agy product it belongs to in `host` (`cli`, `desktop` or `ide`); the `active` one is the directory that `state_dir`, the `pending_wal_*` fields and the recent activity are about. `--host all` gives each directory an activity section of its own, titled with the product, and closes with one on all of them; the flat fields are about the first. `extraction` says what came of the commits of the last 7 days (§2.8) in `days`, `conversations`, `conversations_checked`, `extracted`, `failed`, `running`, `reasons` (`reason`, `commits`, and for `other` an `example`), `last_extracted_ms` and `failing_since_ms`; it is `null` with `--offline` and when the server cannot be used.
- `ov-agy status [--json] [--offline] [--cwd DIR] [--host cli|desktop|ide|all]`: one screen with the server, identity, toggles, event tags (when there are any), and the last injection, recall and capture. JSON names the product of `data_dir` in `host`, `null` outside agy. `--host all` prints one block per directory after a single server check, as JSON `{"hosts": [...]}`. Exits 0.
- `ov-agy statusline`: one line for agy's status bar (§5.5).
- `ov-agy forget [ID] [--yes] [--memories]`: what this machine and the server keep of one conversation and its subagents, and with `--yes` its deletion (§2.6). It knows the subagents by their state on this machine. `ID` is the conversation id or `agy-<id>`; without it the command takes `ANTIGRAVITY_CONVERSATION_ID`, else it lists the 10 most recent conversations of each data directory. Without `--yes`, which needs the id on the command line, it sends only `GET` requests and writes nothing. With it, in this order:
  1. `capture_off` for the conversation in every data directory there is, because it can continue in another agy product, and for its subagents wherever they have state. The directory the conversation was used in last comes last, because `status` and `doctor` read the product with the newest state. This waits up to 60 s for each lock that a worker or a recall holds.
  2. Their entries leave every offline queue, the legacy `wal/pending.jsonl` included, once a replay that runs has ended. All other lines keep their order and their bytes.
  3. The memories, with `--memories`.
  4. The sessions, which hold the list of the memories.

  A lock that stays busy, a commit whose extraction still runs or a server without the session stops it before anything is deleted on the server. Exits 0 when every step worked, 1 when one failed or nothing was found, and 2 for a wrong id or `--yes` without one. What is done stays done, and the same command finishes the rest.
- `ov-agy learned [ID] [--diff]`: what each commit of one conversation did to the memories, the oldest first, then the commits of its subagents (§2.7). It finds the conversation and its subagents as `forget` does. It sends only `GET` requests and writes nothing. Exits 0 when it could show them, 1 when the server did not answer or has no session of the conversation, and 2 for a wrong id.
- `ov-agy retry [ID] [--days N] [--limit N] [--yes]`: the failed commits of the last 7 days, or of the last `N` (1 to 365), of every conversation on this machine, the oldest failure first; with `ID` all of that conversation and its subagents, and no `--days`. Without `--yes` it lists them with the reasons and sends only `GET` requests. With it the server extracts them again, one after the other and at most `--limit` of them (§2.8). It writes nothing on this machine. Exits 0 when it showed them or everything it started was extracted, 1 when one failed again or was not finished, when it had to stop or could not look at every conversation, and 2 for wrong arguments.
- `ov-agy import [ID]... [--folder DIR] [--limit N] [--yes]`: the conversations of agy on this machine that the plugin has never captured, or those named, and which of them can be imported (§2.9). `--folder` takes those that ran in a directory or below it. Without `--yes` it shows what it would send next, sends one `GET` request and writes nothing. With it at most `--limit` of them (5 when not given) or all the named ones are captured, the oldest first, each after the extraction of the one before. Exits 0 when it showed them or everything it sent was extracted, 1 when an extraction failed or was not finished, the server refused something or an index could not be read, and 2 for an id that agy does not have, one that the plugin has already seen, or a directory that does not exist.
- `ov-agy setup [--url URL] [--api-key-stdin | --api-key-env VAR] [--account A --user U] [--no-verify] [--yes] [--dry-run]`: checks the values with `GET /health` (key accepted, not `role=root`) and `GET /api/v1/system/status`, then merges `url`, `api_key`, `account` and `user` into `ovcli.conf` (`OPENVIKING_CLI_CONFIG_FILE`), keeping every other key, after copying the old file to `ovcli.conf.bak-<epoch ms>`. Both files are mode 0600; a file that is not a JSON object is never overwritten.
- `ov-agy update [--check]`: installs the newest release of the plugin, or says which one it is (§7). Exits 0 when this is the newest version or was replaced by it, and always with `--check` once GitHub has answered; 1 when there was no answer or the newer version was not installed.

Hooks and the MCP server learn their data directory from `PLUGIN_DATA`, which a terminal and the agent's shell do not have. `doctor` and `status` read the directory of the first rule that applies:

1. `--host <product>`: that product's. Of several, the one whose conversation state changed last. When there is none, the command prints one line on stderr and nothing on stdout, and exits 2. `all` takes every product's, the one whose state changed last first, or that of rule 5 when there is none.
2. `OPENVIKING_PLUGIN_DATA`, `PLUGIN_DATA` or `OPENVIKING_STATE_DIR`, the first that is set and not blank: the directory it names.
3. `ANTIGRAVITY_CONVERSATION_ID`: the directory that has state for that conversation; of several, the one where it changed last.
4. The product's directory whose conversation state changed last.
5. `~/.openviking/agy-plugin`.

Hooks, the worker, the sweep, `mcp-proxy` and `setup` know rules 2 and 5 only. The debug log is one file for every product (`OPENVIKING_DEBUG_LOG`, by default `~/.openviking/logs/agy.jsonl`), whichever directory is read.

`ov-agy rule-search [--task-context TEXT] [--threshold P] [--json] [--cwd DIR]` reads none of these files and writes none. It takes the task from `--task-context` or stdin, searches the Rules (§2.5) and exits 0 when the server answered, also when no Rule matched, 1 when the search did not run, and 2 for input the server would refuse.

`ov-agy redact FILE` (§2.4) reads none of these files and writes none.

`ov-agy recall [--show] [--json] [--cwd DIR] [QUESTION]` (§2.3) reads none of these files and writes none. It recalls for one message, from the command line or stdin (at most 1 MiB), with the settings of `--cwd` or the current directory. A message the hook does not search for is not searched for here either. While `enabled` or `autoRecall` is off, or `bypassSession` or `bypassSessionPatterns` applies, it says that the hook does not search, and searches all the same. It exits 0 when the server answered or the message is not searched for, 1 when the search failed, and 2 without a question. `--show` adds the text the hook would inject, without control characters and with a tab as four spaces. `--json` prints one object, and every key is always there:

| Key | Content |
| :--- | :--- |
| `query` | What was sent, `null` when nothing was. |
| `skipped` | `null`, or why nothing was sent: `private`, `filtered` (`recallQueryFilters`), `command` (only a slash command) or `short` (`minQueryLength`). |
| `notes` | Sentences: a setting that keeps the hook from searching, what changed the question, an older endpoint, a part of the search that failed. |
| `base_url`, `peer`, `peer_scope` | The server, the peer or `null`, and `all` or `actor`. |
| `via` | The path that answered: `context`, `recall` or `find`, `null` without an answer. |
| `latency_ms`, `deadline_ms` | `null` when nothing was sent. |
| `error` | `null`, or why the search failed. `hits` is then empty. |
| `hits` | In the server's order, those of `find` by score, each with `uri`, `category`, `score`, `origin`, `detail` (`null` when the server does not say) and `injected`, which is whether the injected text names the address. |
| `stats` | The server's object as it came, `null` for `find`. |
| `injected_chars`, `block` | The length of the text the hook would inject, and with `--show` the text itself. |

---

## 7. Updates of the Plugin

agy installs the plugin from GitHub and never looks for a newer version. `ov-agy` looks for one itself and has agy install it.

**Which installation**: one that runs the program of a release from agy's own folder. The running file is named `ov-agy-v<version>` (`.exe` on Windows), as the launcher names what it downloads; the plugin's root is `~/.gemini/config/plugins/openviking` and no link; and the manifest there has the version of the program. For any other, such as a build from source, a linked checkout or a workspace plugin, there is no check and no notice, and `ov-agy update` replaces nothing.

**The setting**: `updates` in the personal settings, or `OPENVIKING_UPDATES`. `notify` is the default, `auto` also installs, and `off` (also `false`, `no`, `none`, `never`, `0`) looks for nothing. Any other value, `true` included, gives a warning and counts as `notify`. Repository files cannot set it.

**The check** is `ov-agy update --background`, which `SessionStart` starts detached, so that the conversation does not wait for it.

| Request | What it is for |
| :--- | :--- |
| `HEAD <releases>/latest` | GitHub redirects to `<releases>/tag/v<version>`, and the version is taken from that address. This is not the API, so its quota does not apply and no token is needed. |
| `GET <files>/checksums.txt` | Only for a newer version: the list must name `ov-agy-v<version>-<target>.tar.gz` (`.zip` on Windows) for this system. |

- Each request has 10 s and sends `User-Agent: ov-agy/<version>`, `Accept` and `Host`, nothing else. A tag that is not `v` and three numbers counts as no answer, and so does a list that cannot be read, as in the minutes in which a release is being made.
- An answer holds for 24 hours. After a check without one, the next conversation tries again once an hour has passed. The same goes for `auto` when there is something to install, because it was switched on after the check or the installation did not end. An installation that failed is tried again after 24 hours.
- `<releases>` is `https://github.com/<repository>/releases` or `OPENVIKING_AGY_RELEASES_URL`; the repository is `JamCh01/agy-openviking` or `OPENVIKING_AGY_RELEASE_REPO`. `<files>` is `<releases>/download/v<version>` or `OPENVIKING_RELEASE_BASE_URL` (older name `OPENVIKING_AGY_RELEASE_BASE_URL`), in which `{version}` stands for the version. `scripts/fetch-binary.sh` reads the last three as well.

**What is known** is in `~/.openviking/agy-plugin/update.json` (below `OPENVIKING_HOME`), one file for all agy products, because they share the plugin's folder:

| Key | Content |
| :--- | :--- |
| `tried_at_ms`, `checked_at_ms`, `error` | When the last check began, when the last one with an answer ended, and why the last one had none. A hook writes `tried_at_ms` before it starts the check, so that conversations which start together start one. |
| `latest`, `unusable` | The newest release, and why this installation cannot have it: it has no program for this system, or the mirror does not have it. |
| `failed` | The last installation that failed: `version`, `at_ms`, `why`. |
| `replaced` | The version that `auto` replaced, until a conversation has said so. |
| `told_at_ms` | When a conversation last said that there is a newer version. |

`locks/update-state.lock` is held for each change of the file, and `locks/update.lock` by whoever installs. While a program runs for the update, `update.out` and `update.err` hold its output.

`status` and `doctor` show this as `updates`, in JSON with `mode`, `standing` (`off`, `not_checked`, `unknown`, `check_failed`, `newest`, `available`, `unusable`, `failed`), `latest`, `checked_at_ms` and `summary`, the same in words. They look for nothing themselves.

**The installation**, by `ov-agy update` or with `auto` by the check. `ov-agy update` asks GitHub first, whatever `updates` says.

1. It takes the lock, or stops when another update runs.
2. It stops when agy would delete something of the user's with the folder: files that were changed or added (`git status`), or a commit that no branch or tag of GitHub has (`git for-each-ref --contains=HEAD refs/remotes refs/tags`). When the folder has no Git data to tell by, only `auto` stops.
3. Unless the program is there already, the `scripts/fetch-binary.sh` that is installed downloads it to `bin/ov-agy-v<version>`, next to the running one, and compares its SHA-256 digest. `--version` must print `ov-agy <version>`, or the file is deleted again. The other products get a hard link in their `bin`.
4. It runs `agy plugin install https://github.com/<repository>/tree/v<version>`, with the `agy` found first in the absolute directories of `PATH`, `~/.local/bin`, `/opt/homebrew/bin` and `/usr/local/bin`. That runs in the home directory, without the `ANTIGRAVITY_*`, `PLUGIN_*`, `GIT_DIR`, `GIT_WORK_TREE` and `GIT_INDEX_FILE` variables of whoever started it, and with `AGY_CLI_DISABLE_AUTO_UPDATE=1`.
5. The manifest must have the new version now. Then the programs of older versions go, except the one that runs.

`auto` installs only within the same major version. A new major version can need changes by hand, so the user is only told about it. After a failure nothing is installed, and the next conversation says why.

**agy** (CLI 1.6.4, tried in an empty home directory) makes a shallow clone of the tag. If that fails, it exits 1 and the folder stays as it was. Else it replaces the folder, keeps `plugin_data`, and leaves the plugin enabled or disabled as before, also when `hooks.json` changed. From then on the hooks of open conversations run the new version. An MCP server that is already running stays the old one until agy starts it again.

**What later versions must keep**, because the installed ones rely on it: tags named `v<version>` with GitHub's "latest" on the newest, the names of the archives and of `checksums.txt` with its format, `version` in `.antigravity-plugin/plugin.json`, the launcher that starts `bin/ov-agy-v<version>`, and the output of `ov-agy --version`.
