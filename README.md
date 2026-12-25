<div align="center">
  <img src="assets/logo.svg" alt="agy-openviking logo" width="96" height="96" />
  <h1>agy-openviking</h1>
  <p>A Rust plugin that gives Google Antigravity CLI (<code>agy</code>) OpenViking's long-term memory and its hierarchical <code>viking://</code> context filesystem. No Node.js needed.</p>

  <p>
    <a href="https://github.com/JamCh01/agy-openviking/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/JamCh01/agy-openviking/ci.yml?branch=main&label=CI&logo=github" alt="CI Status" /></a>
    <a href="https://github.com/JamCh01/agy-openviking/releases"><img src="https://img.shields.io/github/v/release/JamCh01/agy-openviking?logo=github" alt="GitHub Release" /></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/License-Apache_2.0-blue.svg" alt="License: Apache-2.0" /></a>
    <a href="Cargo.toml"><img src="https://img.shields.io/badge/Rust-2021_Edition-DEA584?logo=rust&logoColor=white" alt="Rust 2021 Edition" /></a>
  </p>

  <p>
    <strong>English</strong> | <a href="README.zh-CN.md">简体中文</a> | <a href="README.zh-TW.md">繁體中文</a> | <a href="README.ja.md">日本語</a>
  </p>
</div>

---

## Table of Contents

- [Background](#background)
- [Install](#install)
- [Usage and Configuration](#usage-and-configuration)
- [Architecture and Components](#architecture-and-components)
- [Compared with the Official Plugin](#compared-with-the-official-plugin)
- [Related Efforts](#related-efforts)
- [Maintainers and Contributing](#maintainers-and-contributing)
- [License](#license)

## Background

[OpenViking](https://github.com/volcengine/OpenViking) keeps an agent's memories, team documentation, reusable skills and compiled architecture rules in one virtual filesystem, `viking://`. Its content is tiered, so that an agent can read step by step: **L0 (abstract) -> L1 (overview) -> L2 (full body)**.

`agy-openviking` (`ov-agy`) connects OpenViking to Google Antigravity CLI (`agy`) through all five of agy's extension points: an **MCP server, lifecycle hooks, a subagent, skills and rules**. It is a single native Rust binary and needs **neither Node.js nor Python at run time**.

- **It keeps out of agy's way.** `PreToolUse` runs before every file operation and `Stop` after every turn. Both run synchronously, start no async runtime and do `< 1 ms` of work. Every hook catches network timeouts and configuration errors and answers with safe fallback JSON and exit code `0`, so `agy` keeps working when OpenViking is offline.
- **It recalls once per user turn.** The first model call of a turn uses the current user input and transcript step. Tool iterations (`invocationNum > 0`) and wakeups after a model response skip recall.
- **It treats every checkout of a repository as the same one.** A linked Git worktree is followed back to the shared `.git/config` (`gitdir:` + `commondir`), and SSH (`git@github.com:Org/Repo.git`) and HTTPS (`https://github.com/Org/Repo.git`) remotes give the same repository `peer` identifier.
- **It does not save recalled memories as new ones.** Before a detached background worker saves a turn, it strips the injected `<openviking-context>`, `<openviking-session>` and `<available-skills>` blocks.
- **It queues messages while the server is down.** Unsent messages wait in a JSONL write-ahead log, `wal/<scope>/pending.jsonl` (locked with `fs4`, up to `10 MiB`), and are sent when the server is back.

## Install

### Prerequisites

1. **Google Antigravity CLI (`agy`)** on macOS or Linux. There is no prebuilt binary for Intel Macs, so [build the plugin from source](#build-from-source-local-development) there. Windows is untested: the hooks and the MCP server start `sh ./scripts/ov-agy`, so `sh` from Git for Windows must be on `PATH` (choose "Use Git and optional Unix tools from the Command Prompt" when installing it).
2. **OpenViking Server**, running locally (`http://127.0.0.1:1933`) or reachable over HTTPS.
   - **Idle commits**: agy has no session-end event, so let the server commit quiet conversations. This takes OpenViking 0.4.14 or later with `"memory": {"session_auto_commit": {"enabled": true}}` in its `ov.conf`.
   - **TLS**: `ov-agy` uses rustls and trusts the bundled Mozilla roots plus the operating system's trust store (macOS keychain, the Linux CA bundle, the Windows store; `SSL_CERT_FILE` / `SSL_CERT_DIR` replace that store when set). For a private CA outside the store, point `OPENVIKING_CA_CERTS` at its PEM file. For a server with a self-signed certificate, point it at that certificate, which has to name the server's host in its `subjectAltName`. `ov-agy doctor` says why a certificate is refused.

### One-Line Remote Install

```bash
agy plugin install https://github.com/JamCh01/agy-openviking
```

agy's `/plugin` marketplaces list only the catalogs Google curates, so the plugin installs from its GitHub repository, or from a local directory (see below).

> [!NOTE]
> OpenViking also ships an official Antigravity integration, the `openviking-memory` plugin (`curl -fsSL https://openviking.ai/install | bash -s -- --harness antigravity`). Install only one of the two. With both, every turn is recalled and captured twice, into `agy-…` and `ag-…` sessions, and agy lists every OpenViking tool twice. `ov-agy doctor` reports a second integration, including an OpenViking server in your own `~/.gemini/config/mcp_config.json`.
>
> - Remove the official plugin: `curl -fsSL https://openviking.ai/install | bash -s -- --uninstall --yes --harness antigravity`
> - Remove this one: `agy plugin uninstall openviking`

If there is no local Cargo build, the first start of `./scripts/ov-agy` downloads a prebuilt binary:

1. It reads the plugin `version` from `.antigravity-plugin/plugin.json`.
2. It downloads the archive for that version and your platform (`aarch64-apple-darwin`, `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl` or `x86_64-pc-windows-msvc`) into a temporary directory of its own.
3. It checks the archive's **SHA-256** digest against `checksums.txt`.
4. It puts the executable at `${PLUGIN_DATA}/bin/ov-agy-v<version>` with an atomic rename (`mv -f`), so `mcp-proxy` and `SessionStart` can start at the same time without a conflict.

The MCP server waits for this download. Hooks do not, because older versions of agy (CLI before 1.5.25, desktop app before 2.39.0) fail a tool call whose `PreToolUse` hook times out. Until the binary is cached, each hook answers at once (`ask` for `PreToolUse`, `{}` otherwise) and starts a single background download.

### Updating

agy does not update plugins. When a conversation starts, `ov-agy` therefore asks GitHub in the background for the newest release: at most once a day, or once an hour as long as that fails. If there is a newer version, one line at the start of a conversation says so, at most once a day. Only you see it, not the model. `ov-agy status`, `ov-agy doctor` and the status line show the version too. To install it:

```bash
~/.gemini/config/plugins/openviking/scripts/ov-agy update
```

The command downloads the new binary, checks its SHA-256 digest and tries it out. Then it has agy install the release, which replaces the whole plugin directory. The command therefore stops when you have changed or added something there. If a step fails, the installed version stays. A conversation that is open may keep the old MCP server until it ends. With `--check` the command only shows which version is the newest.

What happens by itself depends on `updates` in your personal settings or `OPENVIKING_UPDATES`:

- `notify` (default): you are told about a new version.
- `auto`: it is also installed in the background, and the next conversation tells you so. Code of a new release then runs on your machine before you have looked at it. A new major version is only announced.
- `off`: nobody looks for new versions. `ov-agy update` still works.

Repository files cannot set it. The check tells GitHub only which version you have. For a plugin built from source nobody looks, and `update` does not replace it. Version 0.4.1 and earlier cannot update themselves, so run the install command above once more. To go back to an older version, name its tag, as in `agy plugin install https://github.com/JamCh01/agy-openviking/tree/v0.4.1`. If you use `auto`, change that first, or the newest version comes back.

### Restricted Networks and Mirrors

In mainland China, on a corporate intranet or in an air-gapped environment, set `OPENVIKING_RELEASE_BASE_URL` to a mirror or proxy of the GitHub release files. `{version}` in the address stands for the version. The mirror must serve `ov-agy-v<version>-<target>.tar.gz` / `.zip` and `checksums.txt`:

```bash
export OPENVIKING_RELEASE_BASE_URL="https://mirror.example.com/JamCh01/agy-openviking/releases/download/v{version}"
```

With a fixed version in the address, `ov-agy` finds no files for a newer one and does not offer it. The check for a new version and the installation by agy need github.com itself.

### Build from Source (Local Development)

You need a stable Rust toolchain (`cargo`, Rust 2021 edition):

```bash
git clone https://github.com/JamCh01/agy-openviking.git
cd agy-openviking
cargo build --release
agy plugin validate --strict .
agy plugin install .
```

When the plugin directory contains `target/release/ov-agy` (or `target/debug/ov-agy`), `./scripts/ov-agy` runs that binary and downloads nothing.

## Usage and Configuration

### Quick Configuration (`~/.openviking/ovcli.conf`)

The plugin's setup command asks for the url and key, checks them against the server (reachable, key accepted, not the root key), and merges them into `~/.openviking/ovcli.conf`. The previous file is kept as `ovcli.conf.bak-<time>`; both are mode 0600:

```bash
~/.gemini/config/plugins/openviking/scripts/ov-agy setup
# without prompts, keeping the key out of shell history:
printf '%s\n' "$OV_KEY" | ~/.gemini/config/plugins/openviking/scripts/ov-agy setup --url https://ov.example.com --api-key-stdin --yes
```

`--dry-run` shows the merged file with the key masked, and `--no-verify` skips the server check. The OpenViking CLI's `ov config` writes the same file. To write it by hand, create `~/.openviking/ovcli.conf` (`chmod 600`):

```json
{
  "url": "http://127.0.0.1:1933",
  "api_key": "your-user-or-admin-api-key",
  "plugin": {
    "antigravity": {
      "enabled": true
    }
  }
}
```

> [!WARNING]
> **Never use `server.root_api_key` for `/mcp`.** OpenViking accepts that key (from `ov.conf`) for cluster administration only, and rejects it with `403 Forbidden` on `/mcp` and the tenant memory endpoints. Set up a **User** (or tenant **Admin**) API key with `ov config`, or connect to a local OpenViking without authentication on `127.0.0.1:1933`.

### Commands

| Command | What it does |
| :--- | :--- |
| `ov-agy doctor` | Checks the install, configuration, server and recent activity, and gives a fix for each problem. It also flags a second OpenViking integration in the same agy. |
| `ov-agy status` | Shows on one screen what the plugin is doing right now. |
| `ov-agy statusline` | Prints one line for agy's status bar (see below). |
| `ov-agy setup` | Writes a verified url and key to `ovcli.conf` (see above). |
| `ov-agy update` | Installs the newest release of the plugin. `--check` only shows which one it is (see [Updating](#updating)). |
| `ov-agy recall [question]` | Searches as automatic recall does and explains the result (see [Checking Recall and Extraction](#checking-recall-and-extraction)). |
| `ov-agy learned [id]` | Shows which memories each commit of a conversation added, changed or deleted (see [Checking Recall and Extraction](#checking-recall-and-extraction)). |
| `ov-agy retry [id]` | Lists the commits whose memories could not be extracted and, with `--yes`, has the server extract them again. |
| `ov-agy forget [id]` | Shows what OpenViking keeps of a conversation and, with `--yes`, deletes it (see [Deleting a Saved Conversation](#deleting-a-saved-conversation)). |
| `ov-agy import [id]` | Lists the agy conversations that the plugin has never captured and, with `--yes`, sends them to OpenViking (see [Importing Old Conversations](#importing-old-conversations)). |
| `ov-agy redact <file>` | Prints a text as credential redaction would send it. |
| `ov-agy rule-search` | Prints the compiled team Rules that apply to a task, for the `/ov-rule-search` skill. |

From a terminal, use the launcher's full path:

```bash
~/.gemini/config/plugins/openviking/scripts/ov-agy doctor
~/.gemini/config/plugins/openviking/scripts/ov-agy doctor --json
~/.gemini/config/plugins/openviking/scripts/ov-agy status
~/.gemini/config/plugins/openviking/scripts/ov-agy status --host desktop
```

agy keeps separate plugin data for its CLI, desktop app and IDE. `doctor` and `status` read the data used last or, inside a conversation, the data that holds it. `--host cli`, `desktop`, `ide` or `all` chooses; for a product the plugin has not run in, the command exits 2.

`doctor` reports ok/info/warn/fail findings in five sections:

- **Plugin install**: manifest, the last check for updates, hooks, launcher, MCP entry, enablement in agy, other OpenViking integrations.
- **Configuration**: sources, url lint, masked key, root-key guard, peer, toggles, proxy variables, TLS roots.
- **Server**: `/health` with the identity the key resolves to, `/ready`, `/api/v1/system/status`, a read of `viking://~/memories`, and MCP `tools/list`. For a server on this machine, also `ov.conf` settings that only plugins read or that leave idle commits off, and whether anything listens on its port.
- **Memory extraction**: how many commits of the last 7 days OpenViking extracted memories from, how many failed and why, and how many still run.
- **Recent activity**: last injection, recall and the path that answered it, capture, offline queues, and hook errors in the debug log.

The text report exits 1 when a check fails. `--json` exits 0 and carries `ok`.

`statusline` is for the status bar of the agy CLI. It prints a line such as `OpenViking capturing · recall 4 memories, 0.8 s`: whether this conversation is being captured, what the last recall found, how many entries wait in the offline queue, and whether there is a newer version of the plugin to install. It reads local files only. To turn it on, add this to `~/.gemini/antigravity-cli/settings.json`:

```json
{
  "statusLine": {
    "type": "command",
    "command": "sh ~/.gemini/config/plugins/openviking/scripts/ov-agy statusline",
    "stack_with_default": true
  }
}
```

### Checking Recall and Extraction

`ov-agy recall "<question>"` searches as automatic recall would for a message with this text, with the settings of the current directory. It prints the query that was sent, each hit with its score and where it comes from (this project, another one, or shared), what was left out, and the time it took. For a message that automatic recall does not search for, it says why. `--show` adds the text agy would get. The command also works while recall is switched off. The search belongs to no conversation: it leaves no session on the server and writes no file, and memories that a conversation has already been given are not left out.

After each commit, OpenViking extracts memories from the new messages in the background. `ov-agy learned <id>` shows which memories each commit of a conversation added, changed and deleted; `--diff` adds the changed lines. Without an id it takes the running conversation, or lists the recent ones.

An extraction can fail, for example when the language model behind the server has reached a limit. The server does not repeat it, and a later commit covers only its own messages. `ov-agy doctor` counts the failures of the last 7 days, and `ov-agy retry` lists them with the reasons (`--days N` looks further back). When the reason is the model's output limit, both name the server settings to change. With `--yes` the server extracts those commits again, the oldest failure first and one at a time (OpenViking 0.5.4+). Each one takes several model calls and some minutes; `--limit N` stops after N of them. The command also stops at a failure that the next commit would run into as well, such as a rate limit, a used-up quota or a refused key, and after two failures in a row.

OpenViking 0.6.0 and later can delete sessions that nobody has used for some days. It does so only on request (`ov task emit --task-type directory_expire`), never by itself. Afterwards `learned` and `forget` say that the session is gone and why that can be, `retry` finds no commit in it, and `forget --memories` can no longer tell which memories came from it. When the conversation goes on, the plugin creates the session again.

### Importing Old Conversations

`ov-agy import` is for conversations of agy that the plugin has never captured, such as those from before you installed it:

```bash
~/.gemini/config/plugins/openviking/scripts/ov-agy import         # lists what can be imported, sends nothing
~/.gemini/config/plugins/openviking/scripts/ov-agy import --yes   # sends the five oldest to OpenViking
```

`--limit N` changes the number, `--folder DIR` takes only the conversations that ran in that directory or below it, and `import <id> --yes` takes the ones you name. After each conversation the command waits until OpenViking has extracted its memories, then sends the next one. An extraction takes several model calls and some minutes, and a failure stops the command in the same cases as `ov-agy retry`. What you do later in an imported conversation is captured as usual.

Your current settings apply, as for any capture: private turns are not sent, directories where capture is off are skipped, and with `redactSecrets` on, credentials are removed first. Event tags that contain `{branch}` are left out, because the branch of that time is not known. These conversations are not imported: those whose directory no longer exists (their project cannot be determined), those of subagents, those that changed in the last 30 minutes, and those that OpenViking already has. The list says how many there are of each kind.

### Skills and Subagent

- **`/ov-doctor`** runs `ov-agy doctor` to check the plugin's health and configuration.
- **`openviking-memory` and `openviking-skills`** are called by the model itself, as in the Codex and Claude Code plugins. The first covers choosing between context search, `find`, list search and `grep`, reading `viking://` URIs, when (not) to write, and where memories are filed. The second covers finding, using, creating, sharing and migrating skills stored in OpenViking.
- **`/ov-ingest`** imports web docs, local specifications or Git repositories into `viking://resources/...` (`add_resource`) or packages reusable skills (`add_skill`), and follows the asynchronous L0/L1 indexing tasks until they finish.
- **`/ov-experience`** helps with troubleshooting. It searches `viking://~/memories/experiences` with `find` or `search`, then reads the full bodies of at most three matching Experiences with `read`, passing canonical `viking://` URIs verbatim.
- **`/ov-rule-search`** looks up the team's rules before unfamiliar modules, public contracts or security boundaries are modified. It runs `ov-agy rule-search`, which sends the task to `POST /api/v1/rules/search` with the plugin's credentials and prints the compiled team constraints that apply (`applies_when` / `exception` predicates). If the delivery is incomplete, the skill reads the Rules that were left out before acting. OpenViking 0.5.10 removed the MCP `rule_search` tool that the skill used before; this endpoint is older and takes the same input.
- **`/ov-forget`** deletes a conversation from OpenViking. It shows you what `ov-agy forget` would delete, asks whether the memories should go as well, and deletes only after you have answered.
- **The `viking-navigator` subagent** takes over broad surveys of `viking://resources` or `viking://~/memories` when you ask `agy` to delegate them. It sorts candidates by their L0 `.abstract.md` and L1 `.overview.md` summaries, then reads only selected L2 source documents.

### Keeping Something Out of Memory

Every finished turn is captured by default. To keep something out:

- **One message and its answer**: write `#nomem` anywhere in the message. Nothing is recalled for that turn and nothing of it is saved: not the message, the answers, the tool calls, nor subagents started in it. A line after the answer confirms it. Your next message is captured again, even when you send it while agy still works on the private one. agy keeps the private turn in its own context, so a later answer can repeat it.
- **A whole project**: put `{"capture": {"enabled": false}}` in `<repo>/.openviking/config.local.json`. For a single start of agy, set `OPENVIKING_BYPASS_SESSION=1`.
- **Only passwords and keys**: turn on [Credential Redaction](#credential-redaction).

### Deleting a Saved Conversation

`ov-agy forget` deletes what OpenViking keeps of a conversation. Use `/ov-forget` in agy, or run the command in a terminal:

```bash
~/.gemini/config/plugins/openviking/scripts/ov-agy forget        # lists the recent conversations
~/.gemini/config/plugins/openviking/scripts/ov-agy forget <id>   # shows what is kept of one
```

Neither of the two changes anything. The second one ends with the commands that delete:

- `forget <id> --yes` deletes the conversation's session, the sessions of its subagents and their turns in the offline queue. From then on no agy product on this machine captures the conversation.
- `forget <id> --yes --memories` also deletes the memories the conversation created. Decide on the memories first: once the sessions are gone, nothing lists them any more.

A memory that may hold something from another conversation stays, and the output lists it; you can still ask agy to delete it. If OpenViking shortened, merged or deleted any memory while it processed this conversation, all the memories it created stay. So does what the model stored with the MCP `remember` tool. A later conversation that only repeats a fact leaves no trace in the memory, so that memory is deleted.

This cannot be undone. agy's own copy of the conversation stays on your machine. If a step fails, the command says what is left and exits 1; run it again to finish.

### Credential Redaction

This is off by default. Turn it on with `OPENVIKING_REDACT_SECRETS=true` or with `redactSecrets` in your personal settings; repository files cannot set it. These credentials are then removed from captured messages, tool calls and results, the offline queue (also entries queued earlier), recall queries and rule searches, before anything is written or sent:

- passwords on command lines (`-p`, `--password`, `sshpass`, `mysql -p…`, `curl -u`, `openssl pass:`);
- what is typed at a password prompt, also a password that you gave the model in a message for it;
- secret environment and setting assignments, and `user:pass@host`;
- `Authorization`/Bearer/API-key headers;
- known token formats (GitHub, GitLab, Slack, OpenAI and Anthropic, AWS, Google, Stripe, npm, PyPI, Hugging Face, JWT);
- private key blocks;
- "password is …"/"密码是 …" statements;
- the configured OpenViking key and secret extra headers.

A value found once is also removed where nothing marks it as a secret: elsewhere in the same batch, in later messages, and in subagents of the conversation. Short values and plain words stay there, because ordinary text has them too. For this, `ov-agy` reads at most the last 2 MiB of the conversation; a password from before that goes only where one of the rules above applies.

Code, placeholders such as `$DB_PASSWORD` or `<password>`, hashes, ids and test output stay as they are.

To see what it does to a text, run `ov-agy redact <file>` (`-` reads stdin). It prints the redacted text, and on stderr how many values of each kind it replaced. It works whether redaction is on or off.

### Configuration Priority

With `OPENVIKING_CREDENTIAL_SOURCE=auto` (the default), `ov-agy` resolves settings in this order, highest priority first:

1. **Process environment variables** (`OPENVIKING_*`)
2. **Workspace local override**: `<repo>/.openviking/config.local.json`
3. **Workspace shared config**: `<repo>/.openviking/config.json`
4. **OpenViking CLI config**: `~/.openviking/ovcli.conf` (or `OPENVIKING_CLI_CONFIG_FILE`), including `plugin.antigravity.*` and `plugin.*`
5. **OpenViking server config**: `~/.openviking/ov.conf` (or `OPENVIKING_CONFIG_FILE`), including `server.*` and `antigravity.*`
6. **Built-in defaults**: `http://127.0.0.1:1933`. If neither config file nor `OPENVIKING_MEMORY_ENABLED` exists, the plugin stays silently disabled with no overhead.

Anyone can commit a repository's `.openviking/config.json` and `.openviking/config.local.json`. These two files may therefore set only `peer.{id,source}`, `recall.{enabled,peer_scope,dedup_turns,max_items,score_threshold}`, `capture.{enabled,commit_token_threshold,event_tags}`, `bypass.session_patterns` and `usage.{view,output}`. A personal registry entry in `~/.openviking/workspaces/` with the same keys outranks both for the repository it names.

Filters, debug logging, timeouts and other behavior come from your personal configuration or environment, and so do the server URL, API key, account and user. `ov-agy doctor` lists every ignored key. Offline queues are scoped to those connection details and the peer. The legacy `wal/pending.jsonl` is retained for manual recovery.

### Environment Variables Reference

| Variable | Default | Description |
| :--- | :--- | :--- |
| `OPENVIKING_MEMORY_ENABLED` | Auto (by config presence) | Master switch (`1`/`true`/`yes`/`on` or `0`/`false`/`no`/`off`). |
| `OPENVIKING_CREDENTIAL_SOURCE` | `auto` | Where credentials come from: `auto`, `cli` (config files only) or `env` (environment only). |
| `OPENVIKING_URL` / `OPENVIKING_BASE_URL` | `http://127.0.0.1:1933` | Base URL of the OpenViking HTTP server. |
| `OPENVIKING_MCP_URL` | `{base_url}/mcp` | Overrides the Streamable HTTP MCP endpoint URL. |
| `OPENVIKING_API_KEY` / `OPENVIKING_BEARER_TOKEN` | *(empty)* | User or tenant Admin API key, sent as `Authorization: Bearer`. |
| `OPENVIKING_ACCOUNT` | *(empty)* | Account for trusted mode, sent as `X-OpenViking-Account`. |
| `OPENVIKING_USER` | *(empty)* | User for trusted mode, sent as `X-OpenViking-User`. |
| `OPENVIKING_AUTH_MODE` | `api_key`, or `trusted` when an account or user is set | `trusted` sends the account and user headers; with `api_key` the key alone carries the identity. |
| `OPENVIKING_EXTRA_HEADERS` | *(empty)* | JSON object of extra request headers for a gateway in front of the server (for example Cloudflare Access). `Authorization`, `X-API-Key`, `Accept`, `Content-Type` and the MCP headers cannot be overridden. |
| `OPENVIKING_CA_CERTS` | *(empty)* | PEM bundle of extra trusted certificates, added to the bundled Mozilla roots and the system store: those of private CAs, or the self-signed one of the server itself. Also `caCerts` in the `plugin.antigravity` block of `ovcli.conf`; falls back to `NODE_EXTRA_CA_CERTS`, which the Node-based OpenViking plugins read. Repository files cannot set it. |
| `OPENVIKING_PEER_ID` | Auto (Git remote / dir) | Sets the repository peer identifier (`X-OpenViking-Actor-Peer`) explicitly. |
| `OPENVIKING_PEER_SOURCE` | `git` | How the peer is derived when none is set: `git` (the `origin` remote, else the repository root), `cwd`, `none`, or a template with `{git_remote}`, `{git_root}`, `{cwd}`, `{dir}` and `{harness}`. |
| `OPENVIKING_HOME` | `~/.openviking` | Base directory for OpenViking configuration and logs. |
| `OPENVIKING_CLI_CONFIG_FILE` | `~/.openviking/ovcli.conf` | Path of the OpenViking CLI config file (JSON). |
| `OPENVIKING_CONFIG_FILE` | `~/.openviking/ov.conf` | Path of the OpenViking server config file (JSON). |
| `OPENVIKING_PLUGIN_DATA` / `OPENVIKING_STATE_DIR` | `~/.openviking/agy-plugin` | Directory for turn state, locks, `wal/<scope>/pending.jsonl` and cached binaries. |
| `OPENVIKING_TIMEOUT_MS` | `15000` | HTTP request timeout in milliseconds (`500`–`300000`). |
| `OPENVIKING_AUTO_RECALL` | `true` | Recalls context automatically for each turn, in `PreInvocation`. |
| `OPENVIKING_AUTO_CAPTURE` | `true` | Captures turns in the background on `Stop` and runs the idle sweep on `SessionStart`. |
| `OPENVIKING_RECALL_LIMIT` | Server preset | An explicit value (1–50) is distributed across six coding sources, with at least one slot each. Legacy `find` defaults to 6. |
| `OPENVIKING_RECALL_MAX_TOKENS` | Server default | Token budget for context recall (64–32000). At four characters a token (1600 tokens when unset), it also caps what the `/recall` and `find` fallbacks inject. |
| `OPENVIKING_RECALL_COMPRESS` / `OPENVIKING_RECALL_REWRITE` | Off | Request server rewriting with `server` or `auto` (`recallCompress`, upstream's name, or the older `recallRewrite`; agy has no local compressor, so `client` leaves it off). A rewrite always gets the long recall deadline. |
| `OPENVIKING_RECALL_COMPRESS_MAX_BULLETS` | Server default | Bullet limit for a rewrite (`1`–`20`), sent as `rewrite_max_bullets` only with one. |
| `OPENVIKING_RECALL_TIMEOUT_MS` | *(unset)* | The longest a short prompt waits for recall in `PreInvocation` (`1000`–`25000`). Unset, that is as long as a long one waits, which gives a slow server the time it needs. For five minutes after a recall that timed out, or until the server answers one, it is 3.8 s, so a server that hangs does not hold up every prompt. |
| `OPENVIKING_RECALL_LONG_TIMEOUT_MS` | `15000` | Deadline for a long prompt (`1000`–`25000`, never below a short one that is set). Raise it when your server often takes longer. Where a short prompt has less time, the deadline rises in a straight line from the short one at 500 characters to this one at 4000; a CJK character counts as three. The server needs the time: against a production server, prompts of 4000 characters and more took 4–7 s, once 9.4 s. The prompt is always searched whole, because a shortened query returned different memories in every test. |
| `OPENVIKING_RECALL_CONTEXT_TIMEOUT_MS` | *(unset)* | One fixed deadline for every prompt (`recallContextTimeoutMs`, upstream's name; `1000`–`25000`, `0` keeps the rules above). Any deadline stops 1 s before the hook's 27 s budget runs out. |
| `OPENVIKING_RECALL_EVENTS_DECAY_PROTECTION` | `30d` | Event memories keep their full score this long after their last update, then decay (`off`, or a duration such as `7d` or `12h`). |
| `OPENVIKING_RECALL_QUERY_EXPANSION` | `off` | `auto` or `off`. The server's query expansion makes every recall slower, so recall sends `off` unless you choose a mode or set `OPENVIKING_RECALL_TIMEOUT_MS` to 10 s or more. With expansion on, recall waits 5 s longer, the server's own limit for that step. |
| `OPENVIKING_RECALL_ON_ERROR` | `false` | Experimental (`recallOnError` in your personal settings; repository files cannot set it). When a command the model ran exits with a non-zero code and prints an error message, `ov-agy` searches your experience memories for the command and its error lines before the model's next step and shows it up to 3 that mention the same terms. At most 5 searches per conversation, one per distinct failure, each cut off after 2 s; none in subagents and private turns, or with automatic recall off. The command and its error lines go to your OpenViking server, without credentials when `redactSecrets` is on. |
| `OPENVIKING_SKILL_EXPERIENCE` | `false` | Experimental (`skillExperience` in your personal settings; repository files cannot set it). When the model opens the `SKILL.md` of a skill, `ov-agy` searches your experience memories for the skill before the model's next step and shows it up to 3 that name the skill or share two distinctive words with its name and description. At most 5 searches per conversation, one per skill, each cut off after 2 s; none in subagents and private turns, or with automatic recall off. The skill's name and description go to your OpenViking server, without credentials when `redactSecrets` is on. |
| `OPENVIKING_NO_AUTO_INJECT` | `false` | Skip the startup block (profiles, memory index, skills). Per-prompt recall stays on. |
| `OPENVIKING_PROFILE_TOKEN_BUDGET` | `10000` | Tokens for the startup profiles and memory index (`500`–`50000`). |
| `OPENVIKING_SKILL_CATALOG` | `true` | Include the `<available-skills>` catalog in the startup block. |
| `OPENVIKING_SKILL_CATALOG_TOKEN_BUDGET` | `1200` | Tokens for the skill catalog; names only when descriptions do not fit. |
| `OPENVIKING_RESOURCE_INDEX` | `false` | Lists the documents and repositories that OpenViking has indexed in the startup block (`resourceIndex` in your personal settings; repository files cannot set it): first what is named like the current repository, then the newest, at most 20 entries and 1,500 characters. The memory index makes room for the list, up to a quarter of `OPENVIKING_SESSION_START_MAX_BYTES`. |
| `OPENVIKING_SESSION_START_TIMEOUT_MS` | `10000` | Budget for building the startup block (`1000`–`28000`), inside the hook's 30 s limit. Raise it for a slow server whose profile would otherwise be skipped. |
| `OPENVIKING_SESSION_START_MAX_BYTES` | `9500` | UTF-8 cap on the startup block. The profile, index and catalog budgets shrink to fit under it (about 4 bytes per token), so a large memory index is trimmed with "+N more" lines. Only when the profiles leave no room for it is the index left out, then the catalog. |
| `OPENVIKING_RECALL_DEDUP_TURNS` | `5` | For how many turns the server does not repeat a memory (`0`–`20`). |
| `OPENVIKING_SCORE_THRESHOLD` | `0.35` | Minimum relevance score of a recalled entry (`0.0`–`1.0`). |
| `OPENVIKING_MIN_QUERY_LENGTH` | `3` | Prompts shorter than this many characters trigger no recall (`1`–`64`). |
| `OPENVIKING_RECALL_PEER_SCOPE` | `all` | Which peers recall searches: `all` or `actor`. |
| `OPENVIKING_RECALL_EXCLUDE_URIS` | *(empty)* | `viking://` URI prefixes to exclude from recall, comma-separated or as a JSON array. |
| `OPENVIKING_RECALL_QUERY_FILTERS` | *(empty)* | `sed`-style (`s/pat/rep/g`, `d/pat/`, `k/pat/`) or regex drop rules applied before recall. |
| `OPENVIKING_CAPTURE_FILTERS` | *(empty)* | `sed`-style or regex redaction/drop rules (supports `user:` / `assistant:` prefixes) before capture. |
| `OPENVIKING_REDACT_SECRETS` | `false` | Removes credentials before anything is written or sent; see [Credential Redaction](#credential-redaction). Repository files cannot set it. |
| `OPENVIKING_CAPTURE_TOOL_CALLS` | `true` | Captures tool calls and their results (file reads, commands, MCP calls) as `tool` parts. Set `false` to send only the conversation text. |
| `OPENVIKING_CAPTURE_TOOL_MAX_CHARS` | `1000000` | Upper limit for abnormally large tool payloads (`200`–`1000000`); the server externalizes large output itself. Longer values keep their head and tail around an omission marker. |
| `OPENVIKING_CAPTURE_MODE` | `semantic` | `semantic` captures every finished turn. `keyword` captures a batch only when the user's words in it ask to remember something or state a preference, decision or personal fact (the upstream trigger list, in English and Chinese). |
| `OPENVIKING_CAPTURE_ASSISTANT_TURNS` | `true` | Set `false` to capture only the user's messages, without answers or tool calls. |
| `OPENVIKING_PRIVATE_MARKER` | `#nomem` | A message that contains this marker makes its turn private: nothing is recalled for it and nothing of it is captured (`privateMarker` in your personal settings; repository files cannot set it). The marker must stand on its own; upper and lower case are the same, and a full-width `＃` works too. `off` disables it. Another marker needs at least 3 characters and no spaces. |
| `OPENVIKING_COMMIT_TOKEN_THRESHOLD` | `100000` | The server commits a session holding this many pending tokens (`1000`–`1000000`); sent as the session's `auto_commit_policy.pending_token_threshold`, as in the upstream plugins since OpenViking 0.5.8. A repository may set `capture.commit_token_threshold`. |
| `OPENVIKING_COMMIT_IDLE_SECONDS` | `1800` | The server commits a session idle this long (`0` for none; values under `300` count as `300`). Needs `memory.session_auto_commit.enabled` in the server's `ov.conf`. `OPENVIKING_AGY_IDLE_TTL_MS` is still read as a fallback. |
| `OPENVIKING_COMMIT_EVERY_TURNS` | *(unset)* | Optional extra trigger, sent as the policy's `message_count_threshold` (`1`–`1000`). |
| `OPENVIKING_EVENT_TAGS` | *(empty)* | Up to 16 comma-separated `key=value` tags for the event memories extracted from your sessions, for example `team=infra,branch={branch}` (`eventTags` in your personal settings, `capture.event_tags` in a repository). `{branch}` is the branch checked out when the turn is captured. The MCP `search` tool can filter events by them (`tags`). A commit uses the tags of that moment, so turns captured before a branch switch and committed after it get the new branch. |
| `OPENVIKING_IDLE_SWEEP` | `true` | Set `false` to stop `SessionStart` from starting the idle sweep (offline-queue replay, the fallback idle commit, retiring old state). |
| `OPENVIKING_SKIP_SUBAGENT_SESSIONS` | `false` | Do not capture agy subagent conversations. By default each subagent is captured as a session of its own (`agy-<subagent id>`), as the Claude Code plugin does; the official Antigravity integration does not capture them. |
| `OPENVIKING_AUTO_COMMIT_ON_COMPACT` | `true` | Commit the session when agy compacts the conversation. |
| `OPENVIKING_RESUME_ARCHIVE_INJECT` | `false` | After `/compact`, has the server write a summary of the conversation and gives it to the model once it is written, up to 10 minutes later. The summary covers what was captured since the last commit and builds on the newest earlier one. Each compaction costs the server one more model call, and when the summary fails, the memories of that commit are not extracted either. Needs `OPENVIKING_AUTO_COMMIT_ON_COMPACT`. |
| `OPENVIKING_RESUME_ARCHIVE_MAX_CHARS` | `6000` | Size limit for that summary, in characters. |
| `OPENVIKING_USAGE_VIEW` | `summary` | The per-answer source line: `summary`, `expanded` (one line per source) or `off`. |
| `OPENVIKING_USAGE_OUTPUT` | `notice` | `notice` shows the line to the user only; `footer` asks the model to end its answer with the sources it used. |
| `OPENVIKING_BYPASS_SESSION` | `false` | Every hook skips the server. |
| `OPENVIKING_BYPASS_SESSION_PATTERNS` | *(empty)* | Comma-separated globs (`**` crosses `/`) matched against the conversation id, `agy-<id>` and the workspace path; a match skips recall and capture. |
| `OPENVIKING_PENDING_TTL_DAYS` / `OPENVIKING_PENDING_MAX_RETRIES` | `7` / `50` | Offline-queue entries older than this, or retried this often, are dropped. |
| `OPENVIKING_DEBUG` | `false` | Appends structured diagnostic events to `OPENVIKING_DEBUG_LOG` (never `stdout`). |
| `OPENVIKING_DEBUG_LOG` | `~/.openviking/logs/agy.jsonl` | File path for JSONL diagnostic logs when `OPENVIKING_DEBUG=true`. |
| `OPENVIKING_UPDATES` | `notify` | What happens when there is a newer version of the plugin (`updates` in your personal settings; repository files cannot set it): `notify` tells you, `auto` also installs it, and with `off` nobody looks for one (see [Updating](#updating)). |
| `OPENVIKING_RELEASE_BASE_URL` | GitHub Releases URL | URL prefix from which prebuilt binaries are downloaded. `{version}` in it stands for the version (see [Restricted Networks and Mirrors](#restricted-networks-and-mirrors)). |

## Architecture and Components

```mermaid
flowchart LR
    AGY["Antigravity CLI (agy)"]
    HOOKS["Lifecycle Hooks\n(session-start / pre-invocation / post-invocation / pre-tool / stop)"]
    MCP["ov-agy mcp-proxy\n(stdio <-> Streamable HTTP)"]
    WORKER["Detached ov-agy worker"]
    WAL[("Offline WAL\nwal/{scope}/pending.jsonl")]
    OV["OpenViking Server\n(/health, /api/v1/*, /mcp)"]

    AGY -->|"stdin/stdout JSON"| HOOKS
    AGY <-->|"stdio JSON-RPC"| MCP
    HOOKS -->|"context recall, legacy /recall and find fallback"| OV
    HOOKS -.->|"spawn on each Stop, idle sweep at start"| WORKER
    MCP <-->|"JSON & SSE, 16 in flight, 400·404 / 401 recovery"| OV
    WORKER -->|"sanitized turns & commit"| OV
    WORKER <-->|"queue on outage / replay"| WAL
```

| Component | Entrypoint / File | What it does |
| :--- | :--- | :--- |
| **MCP Proxy** | `ov-agy mcp-proxy` (`mcp_config.json`) | Forwards agy's MCP requests to the server. |
| **`SessionStart` Hook** | `sh ./scripts/ov-agy hook session-start` | Injects profiles, the memory index and the skill catalog. |
| **`PreInvocation` Hook** | `sh ./scripts/ov-agy hook pre-invocation` | Recalls context for each user turn. |
| **`PostInvocation` Hook** | `sh ./scripts/ov-agy hook post-invocation` | Shows you which OpenViking sources a turn used. |
| **`PreToolUse` Hook** | `sh ./scripts/ov-agy hook pre-tool` | Stops file tools from opening `viking://` paths. |
| **`Stop` Hook & Worker** | `sh ./scripts/ov-agy hook stop` -> `ov-agy worker` | Saves finished turns in the background. |
| **Idle Sweep** | `ov-agy sweep` (started by `SessionStart`) | Replays offline queues and retires old state. |
| **Commands** | `scripts/ov-agy doctor` / `status` / `statusline` / `setup` / `update` / `recall` / `learned` / `retry` / `forget` / `import` / `redact` / `rule-search` | See [Commands](#commands). |
| **Subagent** | `agents/viking-navigator.md` | Explores `viking://` trees in the background. |
| **Skills** | `skills/*/SKILL.md` | See [Skills and Subagent](#skills-and-subagent). |
| **Always-On Rule** | `rules/openviking-context.md` | Tells the model how to work with `viking://` paths. |

With agy 1.5.16, ACP `session/load` restores conversation history without a second `SessionStart`. The next prompt runs semantic recall, and capture continues from the saved cursor.

### MCP Proxy

- It negotiates the workspace with agy using MCP `roots/list` and forwards JSON/SSE requests to `{base_url}/mcp`, up to 16 at once. Replies may come back out of order.
- `initialize` keeps its place, and so does `notifications/initialized` on a server that keeps a session. On a stateless server that notification goes on a task of its own, so `tools/list` does not wait for its round trip.
- An expired session is reinitialized on HTTP 400 or 404, as in the upstream plugin.
- After a 401/403 the proxy rereads `ovcli.conf` and `ov.conf`. If they changed (`ov config switch`, `ov-agy setup`), it reconnects once with the new key.
- A request that outlives the 60 s timeout gets JSON-RPC error `-32004`.

### `SessionStart`

- It checks connectivity and injects an `<openviking-session>` status block plus `<openviking-context source="startup">`: the user and project profiles, the memory index and the skill catalog, within `sessionStartMaxBytes`. With `OPENVIKING_RESOURCE_INDEX` on, a list of the indexed documents and repositories follows.
- When the server does not answer, refuses the key or answers with an error, the conversation starts with one line that says so. Only you see it, not the model. Another such line names a newer version of the plugin (see [Updating](#updating)). A conversation that you resume gets neither.
- It also starts the idle sweep.
- agy runs hooks inside subagents too, with a `rootConversationId` that names the top-level conversation. A subagent gets no startup block.

### `PreInvocation`

- It identifies the user turn from `lastUserInput` and the transcript (preferring `transcript_full.jsonl`) and recalls coding context for it. Subagents and bare slash commands such as `/compact` get no recall.
- The prompt is searched whole, and recall waits up to 15 s for the server. After a recall that timed out, short prompts wait at most 3.8 s for the next five minutes.
- Event memories keep their full score for 30 days (`events_time_decay_protection`).
- When the context search fails inside the server (5xx), recall uses `find` over memories and skills instead. A server that does not know this search or a field of it (404, 405, or a 400/422 naming the field), as OpenViking before 0.4.23, is asked for its older `/api/v1/search/recall` preset first. A recall narrowed by `OPENVIKING_RECALL_PEER_SCOPE=actor` or `OPENVIKING_RECALL_EXCLUDE_URIS` stops instead of searching wider.
- With `OPENVIKING_RECALL_ON_ERROR` on, it also searches your experience memories after a command has failed; with `OPENVIKING_SKILL_EXPERIENCE` on, it does so after the model has opened a skill.
- After `/compact` it injects the startup block again (`source="compaction"`) and commits the session. On a server with `session_history` (0.5.7+) it also tells the model how to look up details the compaction summary dropped. With `OPENVIKING_RESUME_ARCHIVE_INJECT` on, a later step of the model gets the server's summary of the conversation (`source="session-summary"`).
- The injected block tells the model that recalled context is the user's own saved history, not an external source or established fact. Recalled text cannot open or close a context block of its own (`openviking-context`, `relevant-memories`, in any letter case).

### `PostInvocation`

After a turn's final answer, it shows a user-only line naming the OpenViking sources the turn used, such as `OpenViking · 3 sources · 2 memories · 1 read` (`usageView`). The model never sees it.

### `PreToolUse`

- It runs for file tools only (`read_file`, `write_file`, `edit_file`, `view_file`, `list_dir`, `grep_search`, `find_by_name` and the like).
- A call whose path starts with `viking://` is blocked. The reply names the OpenViking MCP tool to use instead, with an example call in the server's parameter names: `read`, `write`, `edit`, `list`, `glob`, `grep` or `search`, and `add_skill` for a write into a skill. A URI quoted in the file body or search pattern is allowed.
- Every other file call gets `ask`, which leaves agy's normal permission flow in charge. The agy CLI before 1.5.30 and the desktop app before 2.41.1 deny a call whose hook replies without a decision, and `allow` would bypass your own rules.
- Tools without a local path, such as `search_web`, are not matched, because since agy 1.5.27 `ask` makes them prompt, or fail in `-p` runs.

### `Stop` and the Worker

- Every Stop that did not end in an error sends the finished messages to `agy-{conversationId}` in batches of 100. Text is sent verbatim, without NUL characters, and without credentials when `redactSecrets` is on. Each tool call is paired with its result as a `tool` part; a result still running waits for a later Stop.
- Each message carries its transcript step as `turn_id` and the step's time as `created_at`.
- `OPENVIKING_CAPTURE_MODE=keyword` keeps only batches in which the user asks to remember something or states a preference, decision or personal fact.
- After the session's first write the worker sets the session's `auto_commit_policy`, so the server commits it at `commitTokenThreshold` pending tokens or after `commitIdleSeconds` idle (OpenViking 0.4.14+; on older servers the worker commits at the threshold itself). The policy and the event tags go out again in three cases: they have changed, the settings name another server, or there are new messages more than a day after the last time, because the server may have deleted the session in the meantime.
- The worker also replays the matching offline queue and records the pass in `last-capture.json`.

### Idle Sweep

It replays offline queues and removes state that has been idle for 30 days once agy has deleted the transcript. As a fallback for servers without the idle scheduler, it commits a conversation still pending 30 minutes after `commitIdleSeconds`, unless the server reports it already committed.

### Subagent and Always-On Rule

- `viking-navigator` is read-only and runs in the background (`inheritMcp: true`, `commandExecutionPolicy: off`). It explores `viking://` trees from L0 to L1 to L2 and returns a short summary with exact URIs, so the main context window does not bloat.
- The rule (`trigger: always_on`) tells the model to keep `viking://` URIs away from local file tools, to address the home directory as `viking://~`, to read from L0 to L1 to L2, and to trust the live workspace over recalled notes.

## Compared with the Official Plugin

OpenViking ships its own Antigravity integration, the `openviking-memory` plugin (see [Install](#install)). On December 25, 2026, v0.5.0 of this plugin and the official plugin 1.0.10 ran the same sessions in the real agy CLI 1.6.4: 7 launches and 25 turns, with synthetic prompts. Reads went to an OpenViking v0.6.0 server and writes to a local server that recorded them. It was one run on one machine, so treat the timings as rough. The harness is in [`bench/`](bench/README.md#live-runs-in-the-real-agy-ov-bench-live).

| Check | v0.5.0 | Official 1.0.10 |
| :--- | :--- | :--- |
| Recall for a 33-character Chinese prompt | 10 memories, 0.7 s | 10 memories, 0.7 s |
| Recall for an 8,448-character prompt | 10 memories, 3.5 s | 10 memories, 3.5 s |
| Recall for a 10,169-character prompt | 10 memories, 3.6 s | 10 memories, 5.6 s |
| Injected at session start | 7,943 characters | 26,160 characters |
| Injected after `/compact`, with recall | 12,295 characters | 29,807 characters |
| Session committed after `/compact` | yes | no |
| Captured messages with a timestamp | 24 of 24 | 0 of 22 |
| Parts stored per tool call (the call and its result) | 1 | 2 |
| `read_file` given a `viking://` path | denied | denied |
| Queued messages sent to a different server after a switch | 0 | 1 |
| Made-up credentials sent with redaction on, of 6 | 0 | no such option |
| Hook failures | 0 | 0 |

- Both plugins got the same 10 memories for each of these prompts. Most of the time goes to the server, whose speed varies. In the session with v0.5.0 the model called two more tools, hence 24 messages instead of 22.
- Redaction is off by default (`redactSecrets`). With it off, both sent all 6 credentials, and 2 of them also went into search queries. With it on, v0.5.0 kept 5 strings that only look like credentials.
- After a two-turn outage, both delivered the queued messages on the first turn after it, each once and in order. When the session then moved to another server and API key, the official plugin sent a message queued for the old server to the new one.
- In replays against a local server that answers at once, the hooks of v0.5.0 took 26–58 ms and those of the official plugin 68–200 ms, each a median of 20 runs. The MCP proxies held 8 MB and 93 MB of memory.
- MCP startup, from `initialize` to `tools/list`, was measured once per plugin: 1.4 s with v0.5.0 and 1.1 s with the official plugin. Nearly all of it is round trips to the server, so a single sample cannot compare them.
- The official plugin was better in two checks outside this run. For a short prompt it waited for a server that took 5 to 10 s, while v0.5.0 gave up after 3.8 s. It accepted a self-signed certificate made with `openssl req -x509`, which v0.5.0 refused. v0.5.1 fixes both. In the replay suites of [`bench/`](bench/README.md), everything else came out the same as with v0.5.0.
- The official plugin runs wherever Node.js does. This one needs no runtime, but there is no prebuilt binary for Intel Macs.

## Related Efforts

- [volcengine/OpenViking](https://github.com/volcengine/OpenViking): the open-source context database for AI agents. It provides the `viking://` L0/L1/L2 virtual filesystem, memory extraction and a Streamable HTTP MCP server.
- [Google Antigravity Documentation](https://antigravity.google/docs): the official documentation for Antigravity CLI (`agy`) plugins, lifecycle hooks, MCP servers, subagents, skills and rules.
- [Wire Contract Specification](docs/WIRE_CONTRACT.md): the complete HTTP REST, Streamable HTTP MCP and Antigravity hook stdin/stdout JSON contract that `ov-agy` implements.

## Maintainers and Contributing

Maintained by [@JamCh01](https://github.com/JamCh01). Issues and Pull Requests are welcome at [JamCh01/agy-openviking](https://github.com/JamCh01/agy-openviking/issues).

Before submitting a Pull Request, run all the checks locally:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
agy plugin validate --strict .
```

Rust code follows the [Google Rust Style Guide](https://google.github.io/styleguide/rustguide.html), and commit messages follow the [Angular Commit Message Guidelines](https://github.com/angular/angular/blob/main/contributing-docs/commit-message-guidelines.md).

## License

Licensed under the [Apache License, Version 2.0](LICENSE).

`agy-openviking` (`ov-agy`) is an independent, clean-room external client. It talks to OpenViking only over its documented public HTTP REST (`/health`, `/api/v1/*`) and Streamable HTTP MCP (`/mcp`) protocols, and neither links nor redistributes internal server source code.
