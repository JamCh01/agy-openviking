---
name: ov-doctor
description: >-
  Diagnose and fix the OpenViking plugin for agy: the plugin install (hooks,
  launcher, MCP server), the configuration (ovcli.conf, ov.conf, OPENVIKING_*
  variables, workspace files), the server (reachability, api key, root key,
  /ready, /mcp tools), memory extraction (which commits failed and why) and
  recent activity (last injection, recall, capture, offline queue, hook
  errors). Use when OpenViking memory is not working: no <openviking-context>
  block, empty recall, captures not landing, no new memories, missing or
  failing OpenViking MCP tools, 401/403, right after installing or switching
  servers or keys, or when the user runs /ov-doctor or asks for the plugin's
  status ("记忆没生效", "插件状态", "连不上 OpenViking").
---

# OpenViking Doctor (`ov-doctor`)

The plugin ships two read-only commands: `doctor` runs every check and suggests a fix for each problem; `status` shows in one screen what the plugin is doing right now.

## Step 1: Run the doctor

The plugin root is two directories above this `SKILL.md`; an installed plugin lives at `~/.gemini/config/plugins/openviking`. Your shell does not receive `PLUGIN_ROOT`, so call the launcher by its absolute path:

```bash
"$HOME/.gemini/config/plugins/openviking/scripts/ov-agy" doctor --cwd "$PWD"
```

If the plugin is installed elsewhere, take the `path` of the plugin named `openviking` from `agy plugin list --json`.

- `--json` prints the machine-readable report: `ok`, every finding under `sections`, and flat fields such as `health_ok`, `server_user`, `mcp_tool_count`, `extraction`, `data_dirs`.
- `--offline` skips the server checks; `--timeout-ms` sets the per-request timeout (default 3000).
- `--cwd <workspace>` evaluates the peer and workspace files of that workspace.
- `--host cli|desktop|ide` looks at another agy product, and `--host all` at every one. Each product has its own data directory, with its own last recall, capture and queue. Without the option the doctor reads the directory of the conversation you run it in, or else of the product that was active last, so pass it when the problem is in the other product. Exit 2 means the plugin has not run there.

The human report exits 1 when a check fails; `--json` exits 0. It has five sections:

1. **Plugin install**: binary and manifest versions, what the last check for updates found, enablement in agy, the five hooks, the launcher, the MCP server entry.
2. **Configuration**: enablement and its reason, which files or variables supplied the connection, url lint (an `/api/v1` or `/mcp` suffix, whitespace, a missing scheme), the masked key (a v2 key also shows the account and user it names), the root-key guard, the peer and its source, the recall and capture toggles, bypass patterns, `OPENVIKING_*` variables (secrets masked), proxy variables, the TLS roots (bundled, system store, `OPENVIKING_CA_CERTS`), the debug log.
3. **Server**: `/health` with and without the key (reachability, version, `auth_mode`, the identity the key resolves to, a root key), `/ready` (storage, vector index, embedder), `/api/v1/system/status`, a read of `viking://~/memories`, and an MCP `initialize` plus `tools/list` with the tool count.
4. **Memory extraction**: what the server made of the commits of the last 7 days: how many it extracted memories from, how many failed and why, how many still run. Left out with `--offline` and when the server cannot be used.
5. **Recent activity**: the last context injection, recall and capture, the offline queue, every agy data directory with its conversations and queues, and recent errors from the debug log. `--host all` repeats the first part for each product and puts the directories and the log under **All products**.

For a quick look instead, run `.../scripts/ov-agy status` (add `--offline` to skip the one `/health` request; `--host` works as above). Its `queue` line ends with the data directory it read and the product that directory belongs to.

## Step 2: Symptom, cause, fix

| Symptom | Usual cause | Where to look, what to do |
| --- | --- | --- |
| No `<openviking-context source="startup">` block when a session starts | Plugin disabled, server unreachable within the start budget (`OPENVIKING_SESSION_START_TIMEOUT_MS`, default 10 s), or the first session after install while the binary downloads | Configuration and Server sections. After a fresh install, start a second session once the download finishes. |
| Startup block present, but nothing recalled for prompts | Recall timed out, nothing relevant, a short prompt, recall off, or a bypass pattern | `status` shows the last recall and the deadline it had (`… ms of 15000`): `failed` with a timeout means the server took longer. If the Server section finds it healthy, it is only slow: raise `OPENVIKING_RECALL_LONG_TIMEOUT_MS` (default 15000, at most 25000), and `OPENVIKING_RECALL_TIMEOUT_MS`, which limits short prompts, if it is set. A deadline of 3800 without that setting means that a recall had timed out in the five minutes before; `no_relevant` is normal for unrelated prompts. `via find` means the server's context search failed: read the server's log. `via recall` means the server is older than 0.4.23: upgrade it. |
| OpenViking MCP tools missing in agy | The MCP server did not start (binary download blocked, plugin disabled) | Plugin install section. Behind a firewall, set `OPENVIKING_RELEASE_BASE_URL` to a mirror of the release assets. |
| MCP tools fail with 401 or 403 | Key rejected, a root key, or a gateway rule | Server section. After `ov config switch` or `ov-agy setup`, the running proxy picks the new key up on the next 401/403; a 403 with a valid user key usually means a gateway in front of the server. |
| MCP tool fails with `-32004` | The request outlived the proxy's 60 s timeout | The server may still finish it. Narrow the query, or read fewer URIs at once. |
| Work is not showing up in memory | Not committed yet, queued offline, or rejected | `status` shows the last capture. `commit pending, policy set/kept` is normal: the server commits at 100000 pending tokens or after 30 idle minutes, and the plugin at `/compact`. Idle commits need `memory.session_auto_commit.enabled` in the server's `ov.conf`; without it the sweep commits a conversation still pending an hour after it went quiet. `policy unsupported` means a server older than 0.4.14. Queued turns replay once the server takes them, also those from before a refused key (401/403) was replaced; rejected ones (such as 400, 404 or 422) are not sent again. |
| Turns are captured and committed, but no memories come of them | The extraction failed: the server's language model refused (rate limit, quota, key), timed out or reached its output limit. The server does not try again by itself | The Memory extraction section names the reasons, and for the output limit the settings to change. Settle them first: the `vlm` settings in the server's `ov.conf` and the account they use. Then `.../scripts/ov-agy retry` lists the failed commits, and `--yes` has the server extract them again. Ask the user before you add `--yes`, because each one costs several calls of that model. `.../scripts/ov-agy learned <conversation id>` shows what each commit of a conversation did. |
| Subagent conversations show up as sessions of their own | agy runs hooks inside subagents; each is captured as `agy-<subagent id>` | Normal, as in the Claude Code plugin (the official Antigravity integration skips them). Set `OPENVIKING_SKIP_SUBAGENT_SESSIONS=1` (or `skipSubagentSessions`) to skip them. |
| Memories land under the wrong project | The peer comes from the repository's `origin` remote, a workspace `peer.id`, or `OPENVIKING_PEER_ID` | Configuration section, `peer ... (source=...)`. Set `{"peer": {"id": "..."}}` in `.openviking/config.json` to choose it. |
| A file tool call on a `viking://` path is denied | The plugin's guard: those are database URIs | The deny reason names the OpenViking MCP tool to use, with an example call; files inside a skill go through `add_skill`. |
| Every OpenViking tool appears twice, or each turn is captured twice | A second OpenViking integration: the official `openviking-memory` plugin, another copy of this one, or an OpenViking server in `~/.gemini/config/mcp_config.json` | The Plugin install section names it. Keep one: `agy plugin uninstall openviking` removes this plugin, `curl -fsSL https://openviking.ai/install \| bash -s -- --uninstall --yes --harness antigravity` the official one. |
| Server on this machine: nothing listens on its port, or `ov.conf` warnings | `openviking-server` is not running, or its `ov.conf` holds what only plugins read (a top-level `antigravity` block, `server.url`), because of which a server before 0.4.22 refuses to start | Server section. Start the server; move plugin settings to `plugin.antigravity` in `ovcli.conf`. |
| "agy last wrote plugin state to …" | `OPENVIKING_PLUGIN_DATA`, `PLUGIN_DATA` or `OPENVIKING_STATE_DIR` names a different data directory than the hooks use | Run it again with the option the warning names, or without the variable, to see the queue as the hooks do. |
| Proxy warning for the server host | `HTTPS_PROXY`/`ALL_PROXY` set without a `NO_PROXY` entry | Add the host (for a local server `127.0.0.1,localhost`) to `NO_PROXY` in the environment that starts agy. |
| TLS error against a self-hosted server | The certificate does not chain to a trusted root: ov-agy trusts the bundled Mozilla roots, the system store (or what `SSL_CERT_FILE` / `SSL_CERT_DIR` name instead) and `OPENVIKING_CA_CERTS` | The Configuration section's `TLS roots` line shows what is loaded. Add the CA to the system store, or set `OPENVIKING_CA_CERTS=/path/to/ca.pem` in the environment that starts agy. For a self-signed certificate, use the certificate itself. When `doctor` says that the certificate does not name this host or is not valid at this time, trusting it does not help: the server needs another certificate. |
| A newer version of the plugin is available, or installing it failed | agy does not update plugins, so the plugin looks for new releases itself | The `updates` line of the Plugin install section has the version and the reason. `.../scripts/ov-agy update` installs the newest release and says what is in the way. It has agy replace the plugin's folder, so ask the user before you run it. `updates` in the `plugin.antigravity` block of `~/.openviking/ovcli.conf` sets what happens by itself: `notify`, `auto` or `off`. |
| "Ignoring … in workspace config.json" | A personal setting in a repository file | Move it into the `plugin.antigravity` block of `~/.openviking/ovcli.conf`. |

Fixes for configuration problems:

- **No credentials or the wrong server**: `ov config` (OpenViking CLI) or the plugin's own `scripts/ov-agy setup`, which checks the url and key against the server, then merges them into `~/.openviking/ovcli.conf` with a backup and mode 0600. For scripts: `printf '%s\n' "$KEY" | ov-agy setup --url https://ov.example.com --api-key-stdin --yes`.
- **Root key (403 on `/mcp` and tenant data)**: `server.root_api_key` is for administration only. Create a user key with it, then switch to that key.
- **Plugin disabled in agy**: `agy plugin enable openviking`, or turn it on in agy's Customizations page.

## Safety rules

- Never print raw API keys, and never dump `~/.openviking/ovcli.conf` or `~/.openviking/ov.conf` verbatim; the doctor already masks secrets.
- Ask the user before changing `~/.openviking/ovcli.conf`, running `setup` or `update`, or restarting `openviking-server`.
