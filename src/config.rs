//! Layered configuration loader, input regex filters, file locks, and state persistence.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use regex::{Regex, RegexBuilder};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Map, Value};

use crate::git_peer::{self, PeerResolution};
use crate::wire::{ConversationState, LastRecallSnapshot};

pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:1933";
pub const DEFAULT_RECALL_LIMIT: usize = 6;
pub const DEFAULT_RECALL_DEDUP_TURNS: u32 = 5;
pub const DEFAULT_SCORE_THRESHOLD: f64 = 0.35;
pub const DEFAULT_MIN_QUERY_LENGTH: usize = 3;
/// Upstream default since `OpenViking` 0.5.8: the server commits a session once it holds this
/// many pending tokens.
pub const DEFAULT_COMMIT_TOKEN_THRESHOLD: u64 = 100_000;
/// agy has no `SessionEnd`, so a conversation untouched this long is committed by the server's
/// idle scheduler (upstream `commitIdleSeconds`).
pub const DEFAULT_COMMIT_IDLE_SECONDS: u64 = 1_800;
/// The shortest idle timeout the server accepts (`0` turns idle commits off).
pub const MIN_COMMIT_IDLE_SECONDS: u64 = 300;
/// How long past the server's idle window the sweep waits before committing a conversation
/// itself: the server's idle scheduler scans every ten minutes at a bounded rate.
pub const IDLE_FALLBACK_GRACE_SECONDS: u64 = 1_800;
/// Recall keeps event memories at full score this long after their last update (upstream
/// `recallEventsDecayProtection`).
pub const DEFAULT_RECALL_EVENTS_DECAY_PROTECTION: &str = "30d";
/// Guard against pathological tool payloads; the server externalizes large tool output.
pub const DEFAULT_CAPTURE_TOOL_MAX_CHARS: usize = 1_000_000;
/// Recall deadline for a short prompt after a recall that timed out. A v0.5.8 server answers one
/// in 1 to 2 s, and a server that does not answer at all must not hold up every new prompt.
pub const DEFAULT_RECALL_TIMEOUT_MS: u64 = 3_800;
/// For how long after such a recall. Then one prompt waits longer again, because a slow server
/// may have been busy.
pub const RECALL_TIMEOUT_MEMORY_MS: u64 = 300_000;
/// Recall deadline for a long prompt, and usually for a short one. On a v0.5.8 server the search
/// took 3.9 s for 4,000 characters and 3.7 to 9.4 s for 8,000 to 18,600, and there are servers
/// that take as long for a short prompt.
pub const DEFAULT_RECALL_LONG_TIMEOUT_MS: u64 = 15_000;
/// Prompt weights (characters, a non-ASCII one counting `NON_ASCII_CHAR_WEIGHT`) between which
/// the recall deadline rises linearly from that of a short prompt to `recallLongTimeoutMs`.
pub const RECALL_SHORT_PROMPT_CHARS: usize = 500;
pub const RECALL_LONG_PROMPT_CHARS: usize = 4_000;
/// A CJK character costs the embedding and rerank models about as much as three ASCII ones.
pub const NON_ASCII_CHAR_WEIGHT: usize = 3;
/// The server's query-expansion step runs before retrieval with a 5 s fuse
/// (`retrieval.recall_intent_timeout_s`); a recall that lets it run gets this much more time.
pub const QUERY_EXPANSION_ALLOWANCE_MS: u64 = 5_000;
/// Unless `recallTimeoutMs` is at least this or the user chose a mode, recall asks for
/// `query_expansion: "off"`, so a short prompt is not held up by the expansion step.
pub const QUERY_EXPANSION_MIN_BUDGET_MS: u64 = 10_000;
pub const DEFAULT_TIMEOUT_MS: u64 = 15_000;
/// What a user writes into a message to keep its turn out of `OpenViking` (`privateMarker`).
pub const DEFAULT_PRIVATE_MARKER: &str = "#nomem";
/// A session carries at most this many event tags (`eventTags`).
pub const MAX_EVENT_TAGS: usize = 16;

/// Credential resolution mode controlled by `OPENVIKING_CREDENTIAL_SOURCE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialMode {
    Auto,
    Cli,
    Env,
}

/// What happens when a newer version of the plugin is out (`updates`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateMode {
    /// Nobody looks for one.
    Off,
    /// A new conversation says so.
    Notify,
    /// It is installed in the background, and a new conversation says so afterwards.
    Auto,
}

impl UpdateMode {
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Notify => "notify",
            Self::Auto => "auto",
        }
    }
}

/// Fully resolved runtime configuration for hooks, worker, MCP proxy, and doctor.
#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    pub enabled: bool,
    pub enabled_reason: String,
    pub credential_source: String,
    pub base_url: String,
    pub mcp_url: String,
    pub api_key: String,
    pub root_key_warning: Option<String>,
    pub account: String,
    pub user: String,
    pub peer_id: String,
    /// `explicit`, `disabled`, `none`, or the `peer.source` template that produced the peer.
    pub peer_origin: String,
    pub peer_resolution: Option<PeerResolution>,
    /// `trusted` sends `X-OpenViking-Account`/`-User`; `api_key` lets the key carry identity.
    pub auth_mode: String,
    /// From `OPENVIKING_EXTRA_HEADERS`, for gateways such as Cloudflare Access.
    pub extra_headers: Vec<(String, String)>,
    /// Extra trusted CA certificates (PEM bundle) on top of the bundled Mozilla roots and
    /// the system store: `OPENVIKING_CA_CERTS`, personal `caCerts`, or `NODE_EXTRA_CA_CERTS`.
    pub ca_certs: Option<PathBuf>,
    pub bypass_session: bool,
    pub bypass_session_patterns: Vec<String>,
    pub pending_ttl_days: u64,
    pub pending_max_retries: u32,
    pub ov_home_dir: PathBuf,
    pub state_dir: PathBuf,
    /// An environment variable names `state_dir`, as in agy's hooks. A command run by hand has
    /// none and looks for the directory (`data_dirs::choose`).
    pub state_dir_from_env: bool,
    pub debug: bool,
    pub debug_log_path: PathBuf,
    pub timeout_ms: u64,
    pub auto_recall: bool,
    pub auto_capture: bool,
    pub recall_limit: usize,
    pub explicit_recall_limit: Option<usize>,
    pub recall_max_tokens: Option<usize>,
    /// `rewrite` for the context search: `true` (`server`) or `"auto"`, from `recallCompress`
    /// or its older spelling `recallRewrite`.
    pub recall_rewrite: Option<Value>,
    /// `rewrite_max_bullets`, sent with a rewrite only when configured
    /// (`recallCompressMaxBullets`). The server accepts 1 to 20.
    pub recall_rewrite_max_bullets: Option<u32>,
    pub inject_startup_memories: bool,
    pub recall_dedup_turns: u32,
    pub score_threshold: f64,
    pub min_query_length: usize,
    pub recall_peer_scope: String,
    pub recall_exclude_uris: Vec<String>,
    pub recall_query_filters: Vec<String>,
    pub capture_filters: Vec<String>,
    pub capture_tool_calls: bool,
    pub capture_tool_max_chars: usize,
    /// The server commits a session holding this many pending tokens (the session's
    /// `auto_commit_policy.pending_token_threshold`).
    pub commit_token_threshold: u64,
    /// Optional message-count trigger, sent as the policy's `message_count_threshold`.
    pub commit_every_turns: Option<usize>,
    /// The server commits a session idle this long (`0` turns idle commits off). Needs
    /// `memory.session_auto_commit.enabled` on the server.
    pub commit_idle_seconds: u64,
    /// When the sweep commits an idle conversation the server has not committed itself:
    /// `commit_idle_seconds` plus a grace period, or never when idle commits are off.
    pub idle_commit_ms: u64,
    /// Capture of agy subagent conversations (hooks carry a `rootConversationId` of their own)
    /// is skipped.
    pub skip_subagent_sessions: bool,
    /// `semantic` sends every finished turn; `keyword` sends a batch only when the user said
    /// something worth remembering (upstream `captureMode`).
    pub capture_mode: String,
    /// `false` sends only what the user wrote: no assistant text, tool calls or results.
    pub capture_assistant_turns: bool,
    /// `events_time_decay_protection` for recall, e.g. `30d` or `12h`; `None` when `off`.
    pub recall_events_decay_protection: Option<String>,
    /// Tokens for the startup profiles and memory index (upstream `profileTokenBudget`).
    pub profile_token_budget: usize,
    pub skill_catalog: bool,
    pub skill_catalog_token_budget: usize,
    /// How long `SessionStart` waits for the server (upstream allows 25 s on agy).
    pub session_start_timeout_ms: u64,
    /// UTF-8 cap on the startup block. The token budgets shrink to fit under it (about four
    /// bytes per token), so a large index is trimmed; if an estimate still overshoots, the
    /// index is dropped first, then the catalog.
    pub session_start_max_bytes: usize,
    /// `summary`, `expanded` or `off`: the per-answer `OpenViking` source summary.
    pub usage_view: String,
    /// `notice` (user-only line after the answer) or `footer` (the model appends it).
    pub usage_output: String,
    /// Commit pending messages when agy compacts the conversation.
    pub auto_commit_on_compact: bool,
    /// Ask for a summary of the conversation when agy compacts it, and inject the summary once
    /// the server has written it.
    pub resume_archive_inject: bool,
    pub resume_archive_max_chars: usize,
    /// `SessionStart` starts the idle sweep unless `OPENVIKING_IDLE_SWEEP=0`.
    pub idle_sweep: bool,
    /// Recall deadline for a short prompt (`recallTimeoutMs`). `None` gives it that of a long
    /// one, except shortly after a recall that timed out.
    pub recall_timeout_ms: Option<u64>,
    /// Recall deadline for a long prompt (`recallLongTimeoutMs`), never below
    /// `recall_timeout_ms`.
    pub recall_long_timeout_ms: u64,
    /// One fixed recall deadline for every prompt (`recallContextTimeoutMs`, the upstream
    /// key); `None` leaves it to the two above.
    pub recall_context_timeout_ms: Option<u64>,
    /// `auto` or `off` when configured; otherwise derived from `recall_timeout_ms`.
    pub recall_query_expansion: Option<String>,
    /// Remove passwords, tokens, keys and other credentials from captured messages and
    /// recall queries before they leave the machine or reach the offline queue. Off unless
    /// `redactSecrets` (personal settings) or `OPENVIKING_REDACT_SECRETS` turns it on.
    pub redact_secrets: bool,
    /// A user message that contains this word makes its turn private: nothing of it is
    /// recalled or captured. `None` when switched off. Personal settings and the environment
    /// only (`privateMarker`), so that no repository can change it for whoever opens it.
    pub private_marker: Option<String>,
    /// `key=value` tags the server puts on the event memories it extracts from a session
    /// (`eventTags`), with `{branch}` replaced by the branch checked out in this workspace.
    pub event_tags: Vec<String>,
    /// Those that do not name the branch, for a conversation that ran on one nobody knows.
    pub event_tags_without_branch: Vec<String>,
    /// Search for notes on a failed command before the next model call. Off unless
    /// `recallOnError` (personal settings) or `OPENVIKING_RECALL_ON_ERROR` turns it on.
    pub recall_on_error: bool,
    /// List documents and repositories in the startup block. Off unless `resourceIndex`
    /// (personal settings) or `OPENVIKING_RESOURCE_INDEX` turns it on.
    pub resource_index: bool,
    /// Search for experiences with a skill after the model opened its file. Off unless
    /// `skillExperience` (personal settings) or `OPENVIKING_SKILL_EXPERIENCE` turns it on.
    pub skill_experience: bool,
    /// What to do about newer versions of the plugin. Personal settings and the environment only
    /// (`updates`), so that no repository can make it install something.
    pub updates: UpdateMode,
    pub cli_config_path: Option<PathBuf>,
    pub ov_config_path: Option<PathBuf>,
    pub workspace_config_paths: Vec<PathBuf>,
    pub warnings: Vec<String>,
}

impl ResolvedConfig {
    /// Resolves configuration from process environment variables and standard config files.
    #[must_use]
    pub fn load(workspace_dir: Option<&Path>) -> Self {
        let env_map: HashMap<String, String> = env_vars().collect();
        Self::load_with_env(workspace_dir, &env_map)
    }

    /// Resolves configuration against an explicit environment map for hermetic testing.
    #[must_use]
    pub fn load_with_env(workspace_dir: Option<&Path>, env: &HashMap<String, String>) -> Self {
        let home_dir = env_non_empty(env, "HOME")
            .map(PathBuf::from)
            .or_else(dirs::home_dir)
            .unwrap_or_else(|| PathBuf::from("."));

        let ov_home_dir = env_non_empty(env, "OPENVIKING_HOME").map_or_else(
            || home_dir.join(".openviking"),
            |p| expand_tilde(&p, &home_dir),
        );

        let named_state_dir = env_non_empty(env, "OPENVIKING_PLUGIN_DATA")
            .or_else(|| env_non_empty(env, "PLUGIN_DATA"))
            .or_else(|| env_non_empty(env, "OPENVIKING_STATE_DIR"));
        let state_dir_from_env = named_state_dir.is_some();
        let state_dir = named_state_dir.map_or_else(
            || ov_home_dir.join("agy-plugin"),
            |p| expand_tilde(&p, &home_dir),
        );

        let cred_mode = match env_non_empty(env, "OPENVIKING_CREDENTIAL_SOURCE")
            .or_else(|| env_non_empty(env, "OPENVIKING_CREDENTIALS_SOURCE"))
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str()
        {
            "cli" | "ovcli" | "file" | "config" => CredentialMode::Cli,
            "env" | "environment" => CredentialMode::Env,
            _ => CredentialMode::Auto,
        };

        let mut warnings = Vec::new();

        let cli_candidate = env_non_empty(env, "OPENVIKING_CLI_CONFIG_FILE").map_or_else(
            || ov_home_dir.join("ovcli.conf"),
            |p| expand_tilde(&p, &home_dir),
        );
        let ov_candidate = env_non_empty(env, "OPENVIKING_CONFIG_FILE").map_or_else(
            || ov_home_dir.join("ov.conf"),
            |p| expand_tilde(&p, &home_dir),
        );

        let (mut cli_json, mut cli_path) = if cred_mode == CredentialMode::Env {
            (None, None)
        } else {
            load_json_object(&cli_candidate, &mut warnings)
        };
        let (mut ov_json, mut ov_path) = if cred_mode == CredentialMode::Env {
            (None, None)
        } else {
            load_json_object(&ov_candidate, &mut warnings)
        };

        // Backward compatibility: treat ovcli-shaped `OPENVIKING_CONFIG_FILE` as `ovcli.conf`.
        if cred_mode != CredentialMode::Env
            && env_non_empty(env, "OPENVIKING_CONFIG_FILE").is_some()
            && env_non_empty(env, "OPENVIKING_CLI_CONFIG_FILE").is_none()
            && cli_json.is_none()
            && ov_json.as_ref().is_some_and(looks_like_ovcli)
        {
            cli_json = ov_json.take();
            cli_path = ov_path.take();
        }

        let effective_cwd = workspace_dir
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_dir().ok());
        let ws_root = effective_cwd
            .as_deref()
            .and_then(|cwd| git_peer::find_workspace_root(cwd, Some(&home_dir)));

        let mut workspace_config_paths = Vec::new();
        let ws_team = ws_root.as_ref().and_then(|root| {
            let path = root.join(".openviking").join("config.json");
            let (obj, found) = load_json_object(&path, &mut warnings);
            if let Some(found_path) = found {
                workspace_config_paths.push(found_path);
            }
            obj
        });
        let ws_local = ws_root.as_ref().and_then(|root| {
            let path = root.join(".openviking").join("config.local.json");
            let (obj, found) = load_json_object(&path, &mut warnings);
            if let Some(found_path) = found {
                workspace_config_paths.push(found_path);
            }
            obj
        });

        for (name, workspace) in [("config.json", &ws_team), ("config.local.json", &ws_local)] {
            if let Some(map) = workspace {
                warnings.extend(workspace_key_warnings(name, map));
            }
        }

        let git_peer_res = effective_cwd
            .as_deref()
            .and_then(|cwd| git_peer::resolve_git_peer(cwd, Some(&home_dir)));

        // The per-machine registry outranks both repository files: it is where a user keeps
        // the last word over any repository they clone.
        let ws_registry = ws_root.as_deref().and_then(|root| {
            let (path, expected) = registry_entry_path(&ov_home_dir, root, git_peer_res.as_ref());
            let (obj, found) = load_json_object(&path, &mut warnings);
            let entry = obj?;
            let stored = json_str(entry.get("identity")).unwrap_or_default();
            if !stored.is_empty() && stored != expected {
                warnings.push(format!(
                    "Ignoring workspace registry entry {}: it belongs to {stored}, not {expected}.",
                    path.display()
                ));
                return None;
            }
            if let Some(found_path) = found {
                workspace_config_paths.push(found_path);
            }
            warnings.extend(workspace_key_warnings("registry entry", &entry));
            Some(entry)
        });
        let ws_layers: Vec<&Map<String, Value>> =
            [ws_registry.as_ref(), ws_local.as_ref(), ws_team.as_ref()]
                .into_iter()
                .flatten()
                .collect();

        let plugin_shared = cli_json
            .as_ref()
            .and_then(|m| m.get("plugin"))
            .and_then(Value::as_object);
        let plugin_agy = plugin_shared.and_then(|p| {
            p.get("antigravity")
                .or_else(|| p.get("agy"))
                .and_then(Value::as_object)
        });
        let ov_agy_section = ov_json
            .as_ref()
            .and_then(|m| m.get("antigravity").or_else(|| m.get("agy")))
            .and_then(Value::as_object);
        let ov_server = ov_json
            .as_ref()
            .and_then(|m| m.get("server"))
            .and_then(Value::as_object);

        // 1. Enablement resolution waterfall.
        let (enabled, enabled_reason) =
            if let Some(raw_env) = env_non_empty(env, "OPENVIKING_MEMORY_ENABLED") {
                match parse_bool_str(&raw_env) {
                    Some(true) => (true, "env:OPENVIKING_MEMORY_ENABLED=true".to_string()),
                    Some(false) => (false, "env:OPENVIKING_MEMORY_ENABLED=false".to_string()),
                    None => (true, "env:OPENVIKING_MEMORY_ENABLED(default)".to_string()),
                }
            } else if let Some(flag) = plugin_agy.and_then(|m| json_bool(m.get("enabled"))) {
                (
                    flag,
                    format!("ovcli.conf:plugin.antigravity.enabled={flag}"),
                )
            } else if let Some(flag) = plugin_shared.and_then(|m| json_bool(m.get("enabled"))) {
                (flag, format!("ovcli.conf:plugin.enabled={flag}"))
            } else if let Some(flag) = ov_agy_section.and_then(|m| json_bool(m.get("enabled"))) {
                (flag, format!("ov.conf:antigravity.enabled={flag}"))
            } else if cli_path.is_some() {
                (true, "file:ovcli.conf".to_string())
            } else if ov_path.is_some() {
                (true, "file:ov.conf".to_string())
            } else if cred_mode == CredentialMode::Env
                && (env_non_empty(env, "OPENVIKING_URL").is_some()
                    || env_non_empty(env, "OPENVIKING_BASE_URL").is_some())
            {
                (true, "env:OPENVIKING_CREDENTIAL_SOURCE=env".to_string())
            } else {
                (false, "no_config_files".to_string())
            };

        // 2. Credential and connection priority resolution.
        let allow_env_creds = cred_mode != CredentialMode::Cli;
        let allow_file_creds = cred_mode != CredentialMode::Env;

        let (base_url_raw, url_source) = first_non_empty(&[
            if allow_env_creds {
                (
                    env_non_empty(env, "OPENVIKING_URL")
                        .or_else(|| env_non_empty(env, "OPENVIKING_BASE_URL")),
                    "env",
                )
            } else {
                (None, "")
            },
            if allow_file_creds {
                (
                    cli_json.as_ref().and_then(|m| json_str(m.get("url"))),
                    "ovcli.conf",
                )
            } else {
                (None, "")
            },
            if allow_file_creds && cred_mode != CredentialMode::Cli {
                (
                    ov_server
                        .map(|s| json_str(s.get("url")).unwrap_or_else(|| derive_ov_server_url(s))),
                    "ov.conf",
                )
            } else {
                (None, "")
            },
        ])
        .unwrap_or_else(|| (DEFAULT_BASE_URL.to_string(), "default"));

        let base_url = base_url_raw.trim_end_matches('/').to_string();
        let mcp_url = if allow_env_creds {
            env_non_empty(env, "OPENVIKING_MCP_URL").unwrap_or_else(|| format!("{base_url}/mcp"))
        } else {
            format!("{base_url}/mcp")
        };

        let server_root_key = ov_server
            .and_then(|s| json_str(s.get("root_api_key")))
            .or_else(|| {
                cli_json
                    .as_ref()
                    .and_then(|m| json_str(m.get("root_api_key")))
            });

        let (api_key, key_source) = first_non_empty(&[
            if allow_env_creds {
                (
                    env_non_empty(env, "OPENVIKING_API_KEY")
                        .or_else(|| env_non_empty(env, "OPENVIKING_BEARER_TOKEN")),
                    "env",
                )
            } else {
                (None, "")
            },
            if allow_file_creds {
                (
                    plugin_agy
                        .and_then(|m| {
                            json_str(m.get("apiKey")).or_else(|| json_str(m.get("api_key")))
                        })
                        .or_else(|| {
                            plugin_shared.and_then(|m| {
                                json_str(m.get("apiKey")).or_else(|| json_str(m.get("api_key")))
                            })
                        })
                        .or_else(|| cli_json.as_ref().and_then(|m| json_str(m.get("api_key")))),
                    "ovcli.conf",
                )
            } else {
                (None, "")
            },
            if allow_file_creds && cred_mode != CredentialMode::Cli {
                (
                    ov_agy_section
                        .and_then(|m| {
                            json_str(m.get("apiKey")).or_else(|| json_str(m.get("api_key")))
                        })
                        .or_else(|| server_root_key.clone()),
                    "ov.conf",
                )
            } else {
                (None, "")
            },
        ])
        .unwrap_or_else(|| (String::new(), "none"));

        let credential_source = if key_source == "none" {
            url_source.to_string()
        } else {
            key_source.to_string()
        };

        // 3. Root API key misconfiguration guard.
        let root_key_warning = match (&server_root_key, api_key.is_empty()) {
            (Some(rk), false) if rk == &api_key => {
                let msg = "Configured API key matches `server.root_api_key` in ov.conf. OpenViking rejects Root API keys on `/mcp` (403 Forbidden) and personal memory endpoints. Provision a User/Admin API key via `ov config` (or `POST /api/v1/admin/accounts/<account>/users`) and set `api_key` in `~/.openviking/ovcli.conf`.".to_string();
                warnings.push(msg.clone());
                Some(msg)
            }
            _ => None,
        };

        let account = first_non_empty_val(&[
            if allow_env_creds {
                env_non_empty(env, "OPENVIKING_ACCOUNT")
            } else {
                None
            },
            if allow_file_creds {
                plugin_agy
                    .and_then(|m| json_str(m.get("accountId")))
                    .or_else(|| plugin_shared.and_then(|m| json_str(m.get("accountId"))))
                    .or_else(|| {
                        cli_json.as_ref().and_then(|m| {
                            json_str(m.get("account")).or_else(|| json_str(m.get("account_id")))
                        })
                    })
            } else {
                None
            },
            if allow_file_creds && cred_mode != CredentialMode::Cli {
                ov_agy_section.and_then(|m| json_str(m.get("accountId")))
            } else {
                None
            },
        ])
        .unwrap_or_default();

        let user = first_non_empty_val(&[
            if allow_env_creds {
                env_non_empty(env, "OPENVIKING_USER")
            } else {
                None
            },
            if allow_file_creds {
                plugin_agy
                    .and_then(|m| json_str(m.get("userId")))
                    .or_else(|| plugin_shared.and_then(|m| json_str(m.get("userId"))))
                    .or_else(|| {
                        cli_json.as_ref().and_then(|m| {
                            json_str(m.get("user")).or_else(|| json_str(m.get("user_id")))
                        })
                    })
            } else {
                None
            },
            if allow_file_creds && cred_mode != CredentialMode::Cli {
                ov_agy_section.and_then(|m| json_str(m.get("userId")))
            } else {
                None
            },
        ])
        .unwrap_or_default();

        // Identity headers name the operator to every proxy on the path, so they go out only
        // when this server is trusted with them; a user key already carries the identity.
        let auth_mode = env_non_empty(env, "OPENVIKING_AUTH_MODE")
            .or_else(|| {
                if allow_file_creds {
                    [plugin_agy, plugin_shared, ov_agy_section]
                        .into_iter()
                        .flatten()
                        .find_map(|m| {
                            json_str(m.get("authMode")).or_else(|| json_str(m.get("auth_mode")))
                        })
                        .or_else(|| ov_server.and_then(|m| json_str(m.get("auth_mode"))))
                } else {
                    None
                }
            })
            .map(|mode| mode.trim().to_ascii_lowercase())
            .filter(|mode| mode == "trusted" || mode == "api_key")
            .unwrap_or_else(|| {
                if account.is_empty() && user.is_empty() {
                    "api_key".to_string()
                } else {
                    "trusted".to_string()
                }
            });
        let extra_headers = env_non_empty(env, "OPENVIKING_EXTRA_HEADERS")
            .map(|raw| parse_extra_headers(&raw, &mut warnings))
            .unwrap_or_default();

        // 4. Git worktree-aware `peer` derivation.
        let ws_peer = ws_layers.iter().find_map(|m| {
            nested_str(m, &["peer", "id"])
                .or_else(|| json_str(m.get("peerId")))
                .or_else(|| json_str(m.get("peer_id")))
        });
        let explicit_peer = first_non_empty_val(&[
            if allow_env_creds {
                env_non_empty(env, "OPENVIKING_PEER_ID")
            } else {
                None
            },
            ws_peer,
            if allow_file_creds {
                plugin_agy
                    .and_then(|m| json_str(m.get("peerId")).or_else(|| json_str(m.get("peer_id"))))
                    .or_else(|| {
                        plugin_shared.and_then(|m| {
                            json_str(m.get("peerId")).or_else(|| json_str(m.get("peer_id")))
                        })
                    })
                    .or_else(|| {
                        cli_json.as_ref().and_then(|m| {
                            json_str(m.get("actor_peer_id")).or_else(|| json_str(m.get("peer_id")))
                        })
                    })
            } else {
                None
            },
            if allow_file_creds && cred_mode != CredentialMode::Cli {
                ov_agy_section
                    .and_then(|m| json_str(m.get("peerId")).or_else(|| json_str(m.get("peer_id"))))
            } else {
                None
            },
        ]);

        let peer_layers: Vec<&Map<String, Value>> = [plugin_agy, plugin_shared, ov_agy_section]
            .into_iter()
            .flatten()
            .collect();
        // `OPENVIKING_WORKSPACE_PEER=0` predates `peer.source` and still means "none".
        let workspace_peer = env_bool(env, "OPENVIKING_WORKSPACE_PEER")
            .or_else(|| layer_bool(&peer_layers, &["workspacePeer"]))
            .unwrap_or(true);
        let peer_source = env_non_empty(env, "OPENVIKING_PEER_SOURCE")
            .or_else(|| {
                ws_layers
                    .iter()
                    .find_map(|m| nested_str(m, &["peer", "source"]))
            })
            .or_else(|| layer_str(&peer_layers, &["peerSource"]));

        let (peer_id, peer_origin) = if let Some(explicit) = explicit_peer {
            (
                git_peer::sanitize_peer_id(&explicit),
                "explicit".to_string(),
            )
        } else if !workspace_peer {
            (String::new(), "disabled".to_string())
        } else {
            let vars = PeerTemplateVars {
                git_remote: git_peer_res
                    .as_ref()
                    .and_then(|r| r.remote_normalized.as_deref())
                    .map(git_peer::sanitize_peer_id)
                    .unwrap_or_default(),
                git_root: git_peer_res
                    .as_ref()
                    .map(|r| git_peer::legacy_sanitize(&r.repo_root.to_string_lossy()))
                    .unwrap_or_default(),
                cwd: effective_cwd
                    .as_deref()
                    .map(|cwd| git_peer::legacy_sanitize(&cwd.to_string_lossy()))
                    .unwrap_or_default(),
                dir: ws_root
                    .as_deref()
                    .and_then(Path::file_name)
                    .map(|name| git_peer::sanitize_peer_id(&name.to_string_lossy()))
                    .unwrap_or_default(),
            };
            let templates = peer_source_templates(peer_source.as_deref(), &mut warnings);
            templates
                .iter()
                .find_map(|template| {
                    render_peer_template(template, &vars).map(|id| (id, template.clone()))
                })
                .unwrap_or_else(|| (String::new(), "none".to_string()))
        };

        // 5. Behavioral knobs. Repository files only reach the allowlisted `ws_nested_*` keys;
        // filters, logging paths and timeouts come from personal configuration.
        let layers: Vec<&Map<String, Value>> = [plugin_agy, plugin_shared, ov_agy_section]
            .into_iter()
            .flatten()
            .collect();

        let debug = env_bool(env, "OPENVIKING_DEBUG")
            .or_else(|| layer_bool(&layers, &["debug"]))
            .unwrap_or(false);

        let debug_log_path = env_non_empty(env, "OPENVIKING_DEBUG_LOG")
            .or_else(|| layer_str(&layers, &["debugLogPath"]))
            .map_or_else(
                || ov_home_dir.join("logs").join("agy.jsonl"),
                |p| expand_tilde(&p, &home_dir),
            );

        // Trust is personal: a repository file must never add a certificate authority.
        // `NODE_EXTRA_CA_CERTS` is what the Node-based OpenViking plugins read for the same CA.
        let ca_certs = env_non_empty(env, "OPENVIKING_CA_CERTS")
            .or_else(|| layer_str(&layers, &["caCerts", "caCertFile"]))
            .or_else(|| env_non_empty(env, "NODE_EXTRA_CA_CERTS"))
            .map(|p| expand_tilde(&p, &home_dir));

        let timeout_ms = env_u64(env, "OPENVIKING_TIMEOUT_MS")
            .or_else(|| layer_u64(&layers, &["timeoutMs", "requestTimeoutMs"]))
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .clamp(500, 300_000);

        let auto_recall = env_bool(env, "OPENVIKING_AUTO_RECALL")
            .or_else(|| ws_nested_bool(&ws_layers, &["recall", "enabled"]))
            .or_else(|| layer_bool(&layers, &["autoRecall"]))
            .unwrap_or(true);

        let auto_capture = env_bool(env, "OPENVIKING_AUTO_CAPTURE")
            .or_else(|| ws_nested_bool(&ws_layers, &["capture", "enabled"]))
            .or_else(|| layer_bool(&layers, &["autoCapture", "syncTurns"]))
            .unwrap_or(true);

        let explicit_recall_limit = env_usize(env, "OPENVIKING_RECALL_LIMIT")
            .or_else(|| ws_nested_usize(&ws_layers, &["recall", "max_items"]))
            .or_else(|| layer_usize(&layers, &["recallLimit"]))
            .map(|v| v.clamp(1, 50));
        let recall_limit = explicit_recall_limit.unwrap_or(DEFAULT_RECALL_LIMIT);

        let recall_max_tokens = env_usize(env, "OPENVIKING_RECALL_MAX_TOKENS")
            .or_else(|| layer_usize(&layers, &["recallMaxTokens"]))
            .map(|v| v.clamp(64, 32_000));
        // `recallCompress` is the upstream name, `recallRewrite` its older spelling. agy has no
        // local compressor, so `client` and `off` both leave the rewrite off.
        let recall_rewrite = env_non_empty(env, "OPENVIKING_RECALL_COMPRESS")
            .or_else(|| env_non_empty(env, "OPENVIKING_RECALL_REWRITE"))
            .or_else(|| layer_str(&layers, &["recallCompress", "recallRewrite"]))
            .map(|v| v.trim().to_ascii_lowercase())
            .and_then(|v| match v.as_str() {
                "server" => Some(Value::Bool(true)),
                "auto" => Some(Value::String(v)),
                _ => None,
            });
        let recall_rewrite_max_bullets = env_u64(env, "OPENVIKING_RECALL_COMPRESS_MAX_BULLETS")
            .or_else(|| layer_u64(&layers, &["recallCompressMaxBullets"]))
            .map(|v| u32::try_from(v.clamp(1, 20)).unwrap_or(6));
        let inject_startup_memories = !env_bool(env, "OPENVIKING_NO_AUTO_INJECT")
            .or_else(|| layer_bool(&layers, &["noAutoInject"]))
            .unwrap_or(false);

        let recall_dedup_turns = env_usize(env, "OPENVIKING_RECALL_DEDUP_TURNS")
            .or_else(|| ws_nested_usize(&ws_layers, &["recall", "dedup_turns"]))
            .or_else(|| layer_usize(&layers, &["recallDedupTurns"]))
            .map_or(DEFAULT_RECALL_DEDUP_TURNS, |v| v.min(20) as u32);

        let score_threshold = env_f64(env, "OPENVIKING_SCORE_THRESHOLD")
            .or_else(|| ws_nested_f64(&ws_layers, &["recall", "score_threshold"]))
            .or_else(|| layer_f64(&layers, &["scoreThreshold", "recallScoreThreshold"]))
            .unwrap_or(DEFAULT_SCORE_THRESHOLD)
            .clamp(0.0, 1.0);

        let min_query_length = env_usize(env, "OPENVIKING_MIN_QUERY_LENGTH")
            .or_else(|| layer_usize(&layers, &["minQueryLength", "recallMinQueryLength"]))
            .unwrap_or(DEFAULT_MIN_QUERY_LENGTH)
            .clamp(1, 64);

        let recall_peer_scope = env_non_empty(env, "OPENVIKING_RECALL_PEER_SCOPE")
            .or_else(|| ws_nested_str(&ws_layers, &["recall", "peer_scope"]))
            .or_else(|| layer_str(&layers, &["recallPeerScope"]))
            .map(|s| s.to_ascii_lowercase())
            .filter(|s| s == "actor" || s == "all")
            .unwrap_or_else(|| "all".to_string());

        let recall_exclude_uris = env_list(env, "OPENVIKING_RECALL_EXCLUDE_URIS")
            .or_else(|| layer_list(&layers, &["recallExcludeUris"]))
            .unwrap_or_default();

        let recall_query_filters = env_list(env, "OPENVIKING_RECALL_QUERY_FILTERS")
            .or_else(|| layer_list(&layers, &["recallQueryFilters"]))
            .unwrap_or_default();

        let capture_filters = env_list(env, "OPENVIKING_CAPTURE_FILTERS")
            .or_else(|| layer_list(&layers, &["captureFilters"]))
            .unwrap_or_default();

        let capture_tool_calls = env_bool(env, "OPENVIKING_CAPTURE_TOOL_CALLS")
            .or_else(|| layer_bool(&layers, &["captureToolCalls"]))
            .unwrap_or(true);

        let capture_tool_max_chars = env_usize(env, "OPENVIKING_CAPTURE_TOOL_MAX_CHARS")
            .or_else(|| layer_usize(&layers, &["captureToolMaxChars"]))
            .unwrap_or(DEFAULT_CAPTURE_TOOL_MAX_CHARS)
            .clamp(200, 1_000_000);

        let commit_token_threshold = env_u64(env, "OPENVIKING_COMMIT_TOKEN_THRESHOLD")
            .or_else(|| {
                ws_nested_usize(&ws_layers, &["capture", "commit_token_threshold"])
                    .map(|v| v as u64)
            })
            .or_else(|| layer_u64(&layers, &["commitTokenThreshold"]))
            .unwrap_or(DEFAULT_COMMIT_TOKEN_THRESHOLD)
            .clamp(1_000, 1_000_000);

        let commit_every_turns = env_usize(env, "OPENVIKING_COMMIT_EVERY_TURNS")
            .or_else(|| layer_usize(&layers, &["commitEveryTurns"]))
            .map(|v| v.clamp(1, 1_000));

        // `OPENVIKING_AGY_IDLE_TTL_MS` predates the server-side idle commit and still counts.
        let commit_idle_seconds = env_u64(env, "OPENVIKING_COMMIT_IDLE_SECONDS")
            .or_else(|| layer_u64(&layers, &["commitIdleSeconds"]))
            .or_else(|| env_u64(env, "OPENVIKING_AGY_IDLE_TTL_MS").map(|ms| ms / 1_000))
            .unwrap_or(DEFAULT_COMMIT_IDLE_SECONDS);
        let commit_idle_seconds = match commit_idle_seconds {
            0 => 0,
            secs => secs.clamp(MIN_COMMIT_IDLE_SECONDS, 7 * 24 * 60 * 60),
        };
        let idle_commit_ms = match commit_idle_seconds {
            0 => u64::MAX,
            secs => (secs + IDLE_FALLBACK_GRACE_SECONDS) * 1_000,
        };
        let skip_subagent_sessions = env_bool(env, "OPENVIKING_SKIP_SUBAGENT_SESSIONS")
            .or_else(|| layer_bool(&layers, &["skipSubagentSessions"]))
            .unwrap_or(false);
        let capture_mode = env_non_empty(env, "OPENVIKING_CAPTURE_MODE")
            .or_else(|| layer_str(&layers, &["captureMode"]))
            .map(|v| v.trim().to_ascii_lowercase())
            .filter(|v| v == "keyword")
            .unwrap_or_else(|| "semantic".to_string());
        let capture_assistant_turns = env_bool(env, "OPENVIKING_CAPTURE_ASSISTANT_TURNS")
            .or_else(|| layer_bool(&layers, &["captureAssistantTurns"]))
            .unwrap_or(true);

        let bypass_session = env_bool(env, "OPENVIKING_BYPASS_SESSION")
            .or_else(|| layer_bool(&layers, &["bypassSession"]))
            .unwrap_or(false);
        let bypass_session_patterns = env_list(env, "OPENVIKING_BYPASS_SESSION_PATTERNS")
            .or_else(|| ws_nested_list(&ws_layers, &["bypass", "session_patterns"]))
            .or_else(|| layer_list(&layers, &["bypassSessionPatterns", "bypassPatterns"]))
            .unwrap_or_default();

        let pending_ttl_days = env_u64(env, "OPENVIKING_PENDING_TTL_DAYS")
            .unwrap_or(7)
            .clamp(1, 365);
        let pending_max_retries = env_u64(env, "OPENVIKING_PENDING_MAX_RETRIES")
            .map_or(50, |v| u32::try_from(v.clamp(1, 10_000)).unwrap_or(50));

        let profile_token_budget = env_usize(env, "OPENVIKING_PROFILE_TOKEN_BUDGET")
            .or_else(|| layer_usize(&layers, &["profileTokenBudget", "profileBudget"]))
            .unwrap_or(10_000)
            .clamp(500, 50_000);
        let skill_catalog = env_bool(env, "OPENVIKING_SKILL_CATALOG")
            .or_else(|| layer_bool(&layers, &["skillCatalog"]))
            .unwrap_or(true);
        let skill_catalog_token_budget = env_usize(env, "OPENVIKING_SKILL_CATALOG_TOKEN_BUDGET")
            .or_else(|| layer_usize(&layers, &["skillCatalogTokenBudget"]))
            .unwrap_or(1_200)
            .min(20_000);
        let session_start_timeout_ms = env_u64(env, "OPENVIKING_SESSION_START_TIMEOUT_MS")
            .or_else(|| layer_u64(&layers, &["sessionStartTimeoutMs"]))
            .unwrap_or(10_000)
            .clamp(1_000, 28_000);
        let session_start_max_bytes = env_usize(env, "OPENVIKING_SESSION_START_MAX_BYTES")
            .or_else(|| layer_usize(&layers, &["sessionStartMaxBytes"]))
            .unwrap_or(9_500)
            .min(1_000_000);
        let usage_view = env_non_empty(env, "OPENVIKING_USAGE_VIEW")
            .or_else(|| ws_nested_str(&ws_layers, &["usage", "view"]))
            .or_else(|| layer_str(&layers, &["usageView"]))
            .map(|v| v.trim().to_ascii_lowercase())
            .map_or_else(
                || "summary".to_string(),
                |v| match v.as_str() {
                    "off" | "false" | "0" | "disabled" => "off".to_string(),
                    "expanded" | "full" | "details" => "expanded".to_string(),
                    _ => "summary".to_string(),
                },
            );
        // agy has no terminal channel for a Stop message, so `auto` becomes the user-only notice.
        let usage_output = env_non_empty(env, "OPENVIKING_USAGE_OUTPUT")
            .or_else(|| ws_nested_str(&ws_layers, &["usage", "output"]))
            .or_else(|| layer_str(&layers, &["usageOutput"]))
            .map(|v| v.trim().to_ascii_lowercase())
            .filter(|v| v == "footer" || v == "desktop")
            .map_or_else(|| "notice".to_string(), |_| "footer".to_string());
        let auto_commit_on_compact = env_bool(env, "OPENVIKING_AUTO_COMMIT_ON_COMPACT")
            .or_else(|| layer_bool(&layers, &["autoCommitOnCompact"]))
            .unwrap_or(true);
        let resume_archive_inject = env_bool(env, "OPENVIKING_RESUME_ARCHIVE_INJECT")
            .or_else(|| layer_bool(&layers, &["resumeArchiveInject"]))
            .unwrap_or(false);
        let resume_archive_max_chars = env_usize(env, "OPENVIKING_RESUME_ARCHIVE_MAX_CHARS")
            .or_else(|| layer_usize(&layers, &["resumeArchiveMaxChars"]))
            .unwrap_or(6_000)
            .clamp(1_000, 200_000);

        let idle_sweep = env_bool(env, "OPENVIKING_IDLE_SWEEP")
            .or_else(|| layer_bool(&layers, &["idleSweep"]))
            .unwrap_or(true);

        let recall_timeout_ms = env_u64(env, "OPENVIKING_RECALL_TIMEOUT_MS")
            .or_else(|| layer_u64(&layers, &["recallTimeoutMs"]))
            .map(|ms| ms.clamp(1_000, 25_000));
        let recall_long_timeout_ms = env_u64(env, "OPENVIKING_RECALL_LONG_TIMEOUT_MS")
            .or_else(|| layer_u64(&layers, &["recallLongTimeoutMs"]))
            .unwrap_or(DEFAULT_RECALL_LONG_TIMEOUT_MS)
            .clamp(1_000, 25_000)
            .max(recall_timeout_ms.unwrap_or_default());
        // Upstream's key; 0 leaves the deadline to the two above.
        let recall_context_timeout_ms = env_u64(env, "OPENVIKING_RECALL_CONTEXT_TIMEOUT_MS")
            .or_else(|| layer_u64(&layers, &["recallContextTimeoutMs"]))
            .filter(|ms| *ms > 0)
            .map(|ms| ms.clamp(1_000, 25_000));
        // Off unless the user turns it on: personal settings and the environment only.
        let redact_secrets = env_bool(env, "OPENVIKING_REDACT_SECRETS")
            .or_else(|| layer_bool(&layers, &["redactSecrets"]))
            .unwrap_or(false);
        // Personal like `redactSecrets`. Unlike the other variables, an empty one counts as set:
        // it switches the marker off.
        let private_marker = parse_private_marker(
            env.get("OPENVIKING_PRIVATE_MARKER")
                .map(|raw| Value::String(raw.clone()))
                .or_else(|| layer_value(&layers, "privateMarker").cloned()),
            &mut warnings,
        );
        let event_tags = env_list(env, "OPENVIKING_EVENT_TAGS")
            .or_else(|| ws_nested_list(&ws_layers, &["capture", "event_tags"]))
            .or_else(|| layer_list(&layers, &["eventTags"]))
            .unwrap_or_default();
        let event_tags_without_branch = resolve_event_tags(&event_tags, || None, &mut Vec::new());
        let event_tags = resolve_event_tags(
            &event_tags,
            || git_peer::current_branch(&git_peer_res.as_ref()?.git_dir),
            &mut warnings,
        );
        let recall_on_error = env_bool(env, "OPENVIKING_RECALL_ON_ERROR")
            .or_else(|| layer_bool(&layers, &["recallOnError"]))
            .unwrap_or(false);
        let resource_index = env_bool(env, "OPENVIKING_RESOURCE_INDEX")
            .or_else(|| layer_bool(&layers, &["resourceIndex"]))
            .unwrap_or(false);
        let skill_experience = env_bool(env, "OPENVIKING_SKILL_EXPERIENCE")
            .or_else(|| layer_bool(&layers, &["skillExperience"]))
            .unwrap_or(false);
        let updates = parse_update_mode(
            env_non_empty(env, "OPENVIKING_UPDATES")
                .map(Value::String)
                .or_else(|| layer_value(&layers, "updates").cloned()),
            &mut warnings,
        );

        let recall_query_expansion = env_non_empty(env, "OPENVIKING_RECALL_QUERY_EXPANSION")
            .or_else(|| layer_str(&layers, &["recallQueryExpansion"]))
            .map(|v| v.trim().to_ascii_lowercase())
            .filter(|v| v == "auto" || v == "off");

        let recall_events_decay_protection = parse_decay_protection(
            env_non_empty(env, "OPENVIKING_RECALL_EVENTS_DECAY_PROTECTION")
                .or_else(|| layer_str(&layers, &["recallEventsDecayProtection"])),
            &mut warnings,
        );

        Self {
            enabled,
            enabled_reason,
            credential_source,
            base_url,
            mcp_url,
            api_key,
            root_key_warning,
            account,
            user,
            peer_id,
            peer_origin,
            peer_resolution: git_peer_res,
            auth_mode,
            extra_headers,
            ca_certs,
            bypass_session,
            bypass_session_patterns,
            pending_ttl_days,
            pending_max_retries,
            ov_home_dir,
            state_dir,
            state_dir_from_env,
            debug,
            debug_log_path,
            timeout_ms,
            auto_recall,
            auto_capture,
            recall_limit,
            explicit_recall_limit,
            recall_max_tokens,
            recall_rewrite,
            recall_rewrite_max_bullets,
            inject_startup_memories,
            recall_dedup_turns,
            score_threshold,
            min_query_length,
            recall_peer_scope,
            recall_exclude_uris,
            recall_query_filters,
            capture_filters,
            capture_tool_calls,
            capture_tool_max_chars,
            commit_token_threshold,
            commit_every_turns,
            commit_idle_seconds,
            idle_commit_ms,
            skip_subagent_sessions,
            capture_mode,
            capture_assistant_turns,
            recall_events_decay_protection,
            profile_token_budget,
            skill_catalog,
            skill_catalog_token_budget,
            session_start_timeout_ms,
            session_start_max_bytes,
            usage_view,
            usage_output,
            auto_commit_on_compact,
            resume_archive_inject,
            resume_archive_max_chars,
            idle_sweep,
            recall_timeout_ms,
            recall_long_timeout_ms,
            recall_context_timeout_ms,
            recall_query_expansion,
            redact_secrets,
            private_marker,
            event_tags,
            event_tags_without_branch,
            recall_on_error,
            resource_index,
            skill_experience,
            updates,
            cli_config_path: cli_path,
            ov_config_path: ov_path,
            workspace_config_paths,
            warnings,
        }
    }

    /// Returns a redacted representation of `api_key` safe for diagnostics.
    #[must_use]
    pub fn mask_api_key(&self) -> String {
        mask_secret(&self.api_key)
    }

    /// Appends a structured JSONL debug record to `debug_log_path` when debug mode is active.
    pub fn log_debug(&self, component: &str, stage: &str, detail: Value) {
        if !self.debug {
            return;
        }
        append_debug_jsonl(&self.debug_log_path, component, stage, detail);
    }

    /// Returns the per-conversation state file path inside `state_dir`.
    #[must_use]
    pub fn state_file_path(&self, conversation_id: &str) -> PathBuf {
        let safe_id = sanitize_filename(conversation_id);
        self.state_dir.join("state").join(format!("{safe_id}.json"))
    }

    /// Returns the advisory lock file path for `name`.
    #[must_use]
    pub fn lock_file_path(&self, name: &str) -> PathBuf {
        let safe_name = sanitize_filename(name);
        self.state_dir
            .join("locks")
            .join(format!("{safe_name}.lock"))
    }

    /// `query_expansion` to send with recall: the configured mode, or `off` unless the user gave
    /// a short prompt enough time for the server's expansion step.
    #[must_use]
    pub fn effective_query_expansion(&self) -> Option<&str> {
        match self.recall_query_expansion.as_deref() {
            Some(mode) => Some(mode),
            None if self.recall_timeout_ms >= Some(QUERY_EXPANSION_MIN_BUDGET_MS) => None,
            None => Some("off"),
        }
    }

    /// When a recall last timed out, if that was a short while ago and the server has not
    /// answered one since.
    #[must_use]
    pub fn recent_recall_timeout(&self) -> Option<u64> {
        let last = read_json_optional::<LastRecallSnapshot>(&self.last_recall_path())?;
        let at = last.timed_out_at_ms?;
        (now_epoch_ms().abs_diff(at) < RECALL_TIMEOUT_MEMORY_MS).then_some(at)
    }

    /// The recall deadline of a short prompt. `timed_out` says that a recall did, a short while
    /// ago.
    #[must_use]
    pub fn short_recall_deadline_ms(&self, timed_out: bool) -> u64 {
        let long = self.recall_long_timeout_ms;
        match self.recall_timeout_ms {
            Some(own) => own,
            None if timed_out => DEFAULT_RECALL_TIMEOUT_MS.min(long),
            None => long,
        }
    }

    /// How long recall may take for `query`, before the `PreInvocation` budget caps it.
    /// `timed_out` says that a recall ran out of time a short while ago
    /// ([`Self::recent_recall_timeout`]).
    ///
    /// `recallContextTimeoutMs` fixes one deadline for every prompt. Otherwise the deadline
    /// rises linearly from that of a short prompt at `RECALL_SHORT_PROMPT_CHARS` to
    /// `recallLongTimeoutMs` at `RECALL_LONG_PROMPT_CHARS`, a rewrite always gets the long
    /// deadline, and a recall that lets the server expand the query gets
    /// `QUERY_EXPANSION_ALLOWANCE_MS` on top. The query itself is never shortened: a cut
    /// query returns different memories.
    #[must_use]
    pub fn recall_deadline(&self, query: &str, timed_out: bool) -> Duration {
        if let Some(fixed) = self.recall_context_timeout_ms {
            return Duration::from_millis(fixed);
        }
        let short = self.short_recall_deadline_ms(timed_out);
        let long = self.recall_long_timeout_ms;
        let retrieval = if self.recall_rewrite.is_some() {
            long
        } else {
            let weight = prompt_weight(query);
            if weight <= RECALL_SHORT_PROMPT_CHARS {
                short
            } else if weight >= RECALL_LONG_PROMPT_CHARS {
                long
            } else {
                let over = (weight - RECALL_SHORT_PROMPT_CHARS) as u64;
                let span = (RECALL_LONG_PROMPT_CHARS - RECALL_SHORT_PROMPT_CHARS) as u64;
                short + (long - short) * over / span
            }
        };
        let expansion = if self.effective_query_expansion() == Some("off") {
            0
        } else {
            QUERY_EXPANSION_ALLOWANCE_MS
        };
        Duration::from_millis(retrieval + expansion)
    }

    /// `recall_deadline` in words, for `doctor` and `status`.
    #[must_use]
    pub fn recall_deadline_summary(&self, timed_out: bool) -> String {
        if let Some(fixed) = self.recall_context_timeout_ms {
            return format!("{fixed} ms fixed");
        }
        let short = self.short_recall_deadline_ms(timed_out);
        let long = self.recall_long_timeout_ms;
        let base = if self.recall_rewrite.is_some() {
            format!("{long} ms (rewrite)")
        } else if long == short {
            format!("{short} ms")
        } else if self.recall_timeout_ms.is_some() {
            format!("{short}–{long} ms by prompt length")
        } else {
            format!("{short}–{long} ms by prompt length (after a timeout)")
        };
        if self.effective_query_expansion() == Some("off") {
            base
        } else {
            format!("{base} + {QUERY_EXPANSION_ALLOWANCE_MS} ms query expansion")
        }
    }

    /// Whether recall and capture are switched off for this session or workspace: `bypassSession`,
    /// or a `bypassSessionPatterns` glob (`*` within a path segment, `**` across them) that
    /// matches the conversation id, its `agy-` session id, or the workspace path.
    #[must_use]
    pub fn is_bypassed(&self, conversation_id: Option<&str>, workspace: Option<&str>) -> bool {
        if self.bypass_session {
            return true;
        }
        let session = conversation_id.map(|id| format!("agy-{id}"));
        let slashed = workspace
            .filter(|w| w.contains('\\'))
            .map(|w| w.replace('\\', "/"));
        let haystacks: Vec<&str> = [
            conversation_id,
            session.as_deref(),
            workspace,
            slashed.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect();
        self.bypass_session_patterns.iter().any(|pattern| {
            glob_to_regex(pattern).is_some_and(|re| haystacks.iter().any(|h| re.is_match(h)))
        })
    }

    /// Returns the plugin-private recall snapshot. `~/.openviking/state/last-recall.json`
    /// belongs to the Claude Code plugin, which reads it with a different schema.
    #[must_use]
    pub fn last_recall_path(&self) -> PathBuf {
        self.state_dir.join("last-recall.json")
    }

    /// Whether any request goes over TLS, so the system trust store is worth loading.
    #[must_use]
    pub fn uses_https(&self) -> bool {
        [&self.base_url, &self.mcp_url]
            .iter()
            .any(|url| url.trim().to_ascii_lowercase().starts_with("https://"))
    }

    /// Where the worker records its latest capture pass for `status` and `doctor`.
    #[must_use]
    pub fn last_capture_path(&self) -> PathBuf {
        self.state_dir.join("last-capture.json")
    }
}

/// Upstream's minimal glob: `**` matches across `/`, `*` within one segment, all else literal.
fn glob_to_regex(glob: &str) -> Option<Regex> {
    let mut re = String::from("^");
    let mut chars = glob.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '*' {
            if chars.peek() == Some(&'*') {
                chars.next();
                re.push_str(".*");
            } else {
                re.push_str("[^/]*");
            }
        } else {
            re.push_str(&regex::escape(&c.to_string()));
        }
    }
    re.push('$');
    Regex::new(&re).ok()
}

/// Headers the plugin sets itself; letting `OPENVIKING_EXTRA_HEADERS` override them would
/// break MCP session negotiation or send the wrong credential.
const RESERVED_HEADERS: &[&str] = &[
    "content-type",
    "accept",
    "mcp-protocol-version",
    "mcp-session-id",
    "authorization",
    "x-api-key",
];

/// `off` disables the protection; otherwise a whole number of days or hours, as the server
/// accepts it (`30d`, `12h`). Anything else keeps the default and says so.
fn parse_decay_protection(raw: Option<String>, warnings: &mut Vec<String>) -> Option<String> {
    let Some(raw) = raw else {
        return Some(DEFAULT_RECALL_EVENTS_DECAY_PROTECTION.to_string());
    };
    let value = raw.trim().to_ascii_lowercase();
    if matches!(value.as_str(), "off" | "false" | "0" | "none") {
        return None;
    }
    let valid = value.len() > 1
        && value.ends_with(['d', 'h'])
        && value[..value.len() - 1].bytes().all(|b| b.is_ascii_digit())
        && value[..value.len() - 1].parse::<u32>().is_ok_and(|n| n > 0);
    if valid {
        Some(value)
    } else {
        warnings.push(format!(
            "Ignored recallEventsDecayProtection {raw:?}: use off or a duration such as 30d or 12h. Using {DEFAULT_RECALL_EVENTS_DECAY_PROTECTION}."
        ));
        Some(DEFAULT_RECALL_EVENTS_DECAY_PROTECTION.to_string())
    }
}

/// `privateMarker`, or `None` when it is switched off. A value that cannot be a marker keeps
/// the default and says so. That includes `true`: whoever takes the setting for a switch goes
/// on writing `#nomem`.
fn parse_private_marker(raw: Option<Value>, warnings: &mut Vec<String>) -> Option<String> {
    let default = || Some(DEFAULT_PRIVATE_MARKER.to_string());
    let Some(raw) = raw else {
        return default();
    };
    let text = match &raw {
        Value::String(text) => text.trim().to_string(),
        other => other.to_string(),
    };
    if matches!(
        text.to_ascii_lowercase().as_str(),
        "" | "off" | "none" | "false" | "0"
    ) {
        return None;
    }
    let usable = raw.is_string()
        && text.chars().count() >= 3
        && !text.contains(char::is_whitespace)
        && parse_bool_str(&text).is_none();
    if usable {
        return Some(text);
    }
    warnings.push(format!(
        "Ignored privateMarker {raw}: use a word of at least 3 characters without whitespace, or off. Using {DEFAULT_PRIVATE_MARKER}."
    ));
    default()
}

/// `updates`. A value nobody knows keeps the default and says so. That includes `true`, which
/// does not tell whether new versions may be installed.
fn parse_update_mode(raw: Option<Value>, warnings: &mut Vec<String>) -> UpdateMode {
    let Some(raw) = raw else {
        return UpdateMode::Notify;
    };
    let text = match &raw {
        Value::String(text) => text.trim().to_ascii_lowercase(),
        other => other.to_string(),
    };
    match text.as_str() {
        "" | "notify" => UpdateMode::Notify,
        "auto" => UpdateMode::Auto,
        "off" | "none" | "never" | "false" | "no" | "0" => UpdateMode::Off,
        _ => {
            warnings.push(format!(
                "Ignored updates {raw}: use notify, auto or off. Using notify."
            ));
            UpdateMode::Notify
        }
    }
}

/// `eventTags` as the server gets them. A tag that breaks a rule is dropped with a warning; one
/// that names the branch where none is checked out is left out silently.
fn resolve_event_tags(
    raw: &[String],
    branch: impl Fn() -> Option<String>,
    warnings: &mut Vec<String>,
) -> Vec<String> {
    let mut tags: Vec<(&str, String)> = Vec::new();
    for tag in raw {
        let problem = match resolve_event_tag(tag, &branch) {
            Ok(None) => continue,
            Ok(Some((key, value))) => {
                if let Some(known) = tags.iter_mut().find(|(k, _)| *k == key) {
                    known.1 = value;
                    continue;
                }
                if tags.len() < MAX_EVENT_TAGS {
                    tags.push((key, value));
                    continue;
                }
                format!("a session has at most {MAX_EVENT_TAGS} tags")
            }
            Err(problem) => problem.to_string(),
        };
        warnings.push(format!("Ignored event tag {tag:?}: {problem}."));
    }
    tags.into_iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect()
}

/// One event tag as key and value: `None` when it needs a branch and none is checked out, an
/// error with the rule it breaks when it is not valid.
fn resolve_event_tag(
    tag: &str,
    branch: impl Fn() -> Option<String>,
) -> Result<Option<(&str, String)>, &'static str> {
    const BRANCH: &str = "{branch}";
    let (key, value) = tag.split_once('=').ok_or("expected key=value")?;
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-');
    if key.is_empty() || key.len() > 64 || !key.chars().all(allowed) {
        return Err("the key must be 1 to 64 ASCII letters, digits, `_`, `.` or `-`");
    }
    if key.ends_with('-') {
        return Err("the server reads a key that ends in `-` as a subtraction");
    }
    if key == "memory_type" {
        return Err("the server sets memory_type itself");
    }
    if value.is_empty() {
        return Err("the value is empty");
    }
    let check = |value: &str| {
        if value.chars().count() > 128 || value.contains(|c: char| c == ',' || c.is_control()) {
            return Err(
                "the value must have at most 128 characters, no comma, no control character",
            );
        }
        Ok(())
    };
    let literal = value.replace(BRANCH, "");
    check(&literal)?;
    if literal
        .split_once('{')
        .is_some_and(|(_, rest)| rest.contains('}'))
    {
        return Err("{branch} is the only placeholder");
    }
    if literal.len() == value.len() {
        return Ok(Some((key, literal)));
    }
    let Some(branch) = branch() else {
        return Ok(None);
    };
    let value = value.replace(BRANCH, &branch);
    check(&value)?;
    Ok(Some((key, value)))
}

fn parse_extra_headers(raw: &str, warnings: &mut Vec<String>) -> Vec<(String, String)> {
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) else {
        warnings.push(
            "OPENVIKING_EXTRA_HEADERS must be a JSON object of string values; ignoring it."
                .to_string(),
        );
        return Vec::new();
    };
    let mut headers = Vec::new();
    for (name, value) in map {
        let name = name.trim().to_string();
        if name.is_empty() {
            continue;
        }
        if RESERVED_HEADERS.contains(&name.to_ascii_lowercase().as_str()) {
            warnings.push(format!(
                "OPENVIKING_EXTRA_HEADERS: ignoring reserved header {name:?}."
            ));
            continue;
        }
        let value = match value {
            Value::String(s) => s,
            Value::Number(n) => n.to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Null => continue,
            _ => {
                warnings.push(format!(
                    "OPENVIKING_EXTRA_HEADERS: header {name:?} must be a scalar; ignoring it."
                ));
                continue;
            }
        };
        headers.push((name, value));
    }
    headers
}

/// Sections a repository's `.openviking/config*.json` may set, with their allowed keys.
const WORKSPACE_SECTIONS: &[(&str, &[&str])] = &[
    ("peer", &["id", "source"]),
    (
        "recall",
        &[
            "enabled",
            "peer_scope",
            "dedup_turns",
            "max_items",
            "score_threshold",
        ],
    ),
    (
        "capture",
        &["enabled", "commit_token_threshold", "event_tags"],
    ),
    ("bypass", &["session_patterns"]),
    ("usage", &["view", "output"]),
];

/// Top-level scalar keys a repository file may carry.
const WORKSPACE_SCALARS: &[&str] = &["version", "$schema", "peerId", "peer_id", "identity"];

const CONNECTION_KEYS: &[&str] = &[
    "url",
    "baseUrl",
    "api_key",
    "apiKey",
    "account",
    "accountId",
    "user",
    "userId",
];

/// Explains every key in a repository config file that the plugin ignores.
fn workspace_key_warnings(name: &str, map: &Map<String, Value>) -> Vec<String> {
    let mut warnings = Vec::new();
    for (key, value) in map {
        if CONNECTION_KEYS.contains(&key.as_str()) {
            warnings.push(format!(
                "Ignoring {key} in workspace {name}; configure connections in ovcli.conf or the environment."
            ));
        } else if let Some((section, allowed)) = WORKSPACE_SECTIONS
            .iter()
            .find(|(section, _)| section == key)
        {
            let Some(object) = value.as_object() else {
                warnings.push(format!(
                    "Ignoring {key} in workspace {name}; expected an object."
                ));
                continue;
            };
            for nested in object.keys().filter(|k| !allowed.contains(&k.as_str())) {
                let supported: Vec<String> =
                    allowed.iter().map(|a| format!("{section}.{a}")).collect();
                warnings.push(format!(
                    "Ignoring {key}.{nested} in workspace {name}; repository files may set only {}.",
                    supported.join(", ")
                ));
            }
        } else if !WORKSPACE_SCALARS.contains(&key.as_str()) {
            warnings.push(format!(
                "Ignoring {key} in workspace {name}; filters, logging, timeouts and other personal settings are read only from ovcli.conf, ov.conf or the environment."
            ));
        }
    }
    warnings
}

/// Checks `OPENVIKING_MEMORY_ENABLED` without disk I/O for the `< 1ms` `pre-tool` fast path.
#[must_use]
pub fn is_env_explicitly_disabled() -> bool {
    if let Ok(val) = std::env::var("OPENVIKING_MEMORY_ENABLED") {
        if let Some(false) = parse_bool_str(&val) {
            return true;
        }
    }
    false
}

/// Appends a structured JSONL event to `log_path` (never `stdout`).
pub fn append_debug_jsonl(log_path: &Path, component: &str, stage: &str, detail: Value) {
    let ts_ms = now_epoch_ms();
    let mut entry = Map::with_capacity(5);
    entry.insert("ts_ms".to_string(), json!(ts_ms));
    entry.insert("pid".to_string(), json!(std::process::id()));
    entry.insert("component".to_string(), json!(component));
    entry.insert("stage".to_string(), json!(stage));
    entry.insert("detail".to_string(), detail);
    if let Some(parent) = log_path.parent() {
        let _ = ensure_private_dir(parent);
    }
    if let Ok(mut file) = open_private_file(log_path, PrivateOpenMode::Append) {
        if let Ok(mut line) = serde_json::to_string(&entry) {
            // One write per entry: hooks, workers and the sweep append at the same time, and
            // `writeln!` may issue the newline as a second write that another entry overtakes.
            line.push('\n');
            let _ = file.write_all(line.as_bytes());
        }
    }
}

/// Emits a structured JSONL debug entry if `OPENVIKING_DEBUG=1` is set in the environment.
pub fn debug_log_from_env(component: &str, stage: &str, detail: Value) {
    let enabled = std::env::var("OPENVIKING_DEBUG")
        .ok()
        .and_then(|v| parse_bool_str(&v))
        .unwrap_or(false);
    if !enabled {
        return;
    }
    let home = std::env::var("HOME")
        .ok()
        .map(PathBuf::from)
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."));
    let log_path = std::env::var("OPENVIKING_DEBUG_LOG")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map_or_else(
            || {
                let ov_home = std::env::var("OPENVIKING_HOME")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .map_or_else(|| home.join(".openviking"), |p| expand_tilde(&p, &home));
                ov_home.join("logs").join("agy.jsonl")
            },
            |p| expand_tilde(&p, &home),
        );
    append_debug_jsonl(&log_path, component, stage, detail);
}

/// Returns the current Unix epoch timestamp in milliseconds.
#[must_use]
pub fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// Sanitizes an arbitrary identifier for safe single-segment filenames.
#[must_use]
pub fn sanitize_filename(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "default".to_string()
    } else if cleaned.len() > 120 {
        cleaned[..120].to_string()
    } else {
        cleaned
    }
}

/// The size of a recall query as the server feels it: characters, a non-ASCII one counting
/// `NON_ASCII_CHAR_WEIGHT`.
#[must_use]
pub fn prompt_weight(query: &str) -> usize {
    query
        .chars()
        .map(|c| {
            if c.is_ascii() {
                1
            } else {
                NON_ASCII_CHAR_WEIGHT
            }
        })
        .sum()
}

/// Masks a secret string so raw credentials never leak into logs or terminal output.
#[must_use]
pub fn mask_secret(secret: &str) -> String {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return "<none>".to_string();
    }
    let chars: Vec<char> = trimmed.chars().collect();
    if chars.len() <= 8 {
        return format!("*** ({} chars)", chars.len());
    }
    let prefix: String = chars[..4].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}...{suffix} ({} chars)", chars.len())
}

// ── Advisory File Lock & Atomic JSON Persistence ──────────────────────────

/// RAII guard holding an exclusive `fs4` advisory file lock.
#[must_use]
pub struct AdvisoryLock {
    file: File,
}

impl Drop for AdvisoryLock {
    fn drop(&mut self) {
        use fs4::fs_std::FileExt;
        let _ = FileExt::unlock(&self.file);
    }
}

/// Write disposition when opening a private (`0600`) plugin state, lock, or log file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivateOpenMode {
    Append,
    ReadWriteKeep,
    TruncateWrite,
}

/// Creates `dir` (and parents) and restricts permissions to `0700` on Unix when newly created.
pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    let existed = dir.exists();
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    if !existed {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = existed;
    Ok(())
}

/// Opens or creates a private (`0600` on Unix) file according to `mode`.
pub fn open_private_file(path: &Path, mode: PrivateOpenMode) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).write(true);
    match mode {
        PrivateOpenMode::Append => {
            opts.append(true);
        }
        PrivateOpenMode::ReadWriteKeep => {
            opts.read(true).truncate(false);
        }
        PrivateOpenMode::TruncateWrite => {
            opts.read(true).truncate(true);
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    if mode == PrivateOpenMode::TruncateWrite {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
    }
    Ok(file)
}

/// Acquires an exclusive advisory file lock immediately without blocking, returning `Ok(None)` if contended.
pub fn try_acquire_exclusive_lock(lock_path: &Path) -> Result<Option<AdvisoryLock>> {
    use fs4::fs_std::FileExt;

    if let Some(parent) = lock_path.parent() {
        ensure_private_dir(parent)
            .with_context(|| format!("failed to create lock directory {}", parent.display()))?;
    }
    let file = open_private_file(lock_path, PrivateOpenMode::ReadWriteKeep)
        .with_context(|| format!("failed to open lock file {}", lock_path.display()))?;

    match FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(AdvisoryLock { file })),
        Err(_) => Ok(None),
    }
}

/// Acquires an exclusive advisory file lock on `lock_path` within `wait_budget`.
pub fn acquire_exclusive_lock(lock_path: &Path, wait_budget: Duration) -> Result<AdvisoryLock> {
    use fs4::fs_std::FileExt;

    if let Some(parent) = lock_path.parent() {
        ensure_private_dir(parent)
            .with_context(|| format!("failed to create lock directory {}", parent.display()))?;
    }
    let file = open_private_file(lock_path, PrivateOpenMode::ReadWriteKeep)
        .with_context(|| format!("failed to open lock file {}", lock_path.display()))?;

    let start = Instant::now();
    loop {
        match FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(AdvisoryLock { file }),
            Err(err) => {
                if start.elapsed() >= wait_budget {
                    return Err(err).with_context(|| {
                        format!(
                            "timed out or failed acquiring exclusive lock on {}",
                            lock_path.display()
                        )
                    });
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

/// Atomically serializes `value` as JSON via temporary file write + `sync_all()` + `rename`.
pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)
            .with_context(|| format!("failed creating parent directory {}", parent.display()))?;
    }
    let serialized = serde_json::to_vec_pretty(value)?;
    let tmp_path = path.with_extension(format!("json.tmp.{}", std::process::id()));
    let write_res = (|| -> Result<()> {
        let mut temp_file = open_private_file(&tmp_path, PrivateOpenMode::TruncateWrite)
            .with_context(|| format!("failed creating temp file {}", tmp_path.display()))?;
        temp_file.write_all(&serialized)?;
        temp_file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "failed renaming {} -> {}",
                tmp_path.display(),
                path.display()
            )
        });
    }
    Ok(())
}

/// Reads and deserializes an optional JSON file, returning `None` if missing or invalid.
#[must_use]
pub fn read_json_optional<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Loads `ConversationState` for `conversation_id`, or returns a fresh default record.
#[must_use]
pub fn load_conversation_state(cfg: &ResolvedConfig, conversation_id: &str) -> ConversationState {
    let path = cfg.state_file_path(conversation_id);
    read_json_optional::<ConversationState>(&path)
        .unwrap_or_else(|| ConversationState::new(conversation_id))
}

/// Atomically mutates `ConversationState` under an exclusive advisory lock (`2s` default wait).
pub fn update_conversation_state<F>(
    cfg: &ResolvedConfig,
    conversation_id: &str,
    mutate: F,
) -> Result<ConversationState>
where
    F: FnOnce(&mut ConversationState),
{
    update_conversation_state_with_budget(cfg, conversation_id, Duration::from_secs(2), mutate)
}

/// Atomically mutates `ConversationState` under an exclusive advisory lock with an explicit `wait_budget`.
pub fn update_conversation_state_with_budget<F>(
    cfg: &ResolvedConfig,
    conversation_id: &str,
    wait_budget: Duration,
    mutate: F,
) -> Result<ConversationState>
where
    F: FnOnce(&mut ConversationState),
{
    let lock_path = cfg.lock_file_path(&format!("state-{conversation_id}"));
    let _guard = acquire_exclusive_lock(&lock_path, wait_budget)?;
    let state_path = cfg.state_file_path(conversation_id);
    let mut state = read_json_optional::<ConversationState>(&state_path)
        .unwrap_or_else(|| ConversationState::new(conversation_id));
    if state.conversation_id.is_empty() {
        state.conversation_id = conversation_id.to_string();
    }
    if state.ov_session_id.is_empty() {
        state.ov_session_id = format!("agy-{conversation_id}");
    }
    mutate(&mut state);
    write_json_atomic(&state_path, &state)?;
    Ok(state)
}

/// Marks the conversation as one that must not be captured, for `reason` (see
/// `ConversationState::capture_off`). Waits up to `wait` for each of the two locks behind which a
/// worker sends its turns and a search names its session.
pub fn mark_capture_off(
    cfg: &ResolvedConfig,
    conversation_id: &str,
    reason: &str,
    wait: Duration,
) -> Result<()> {
    let _conversation = acquire_exclusive_lock(&cfg.lock_file_path(conversation_id), wait)?;
    let recall_lock = cfg.lock_file_path(&format!("recall-{conversation_id}"));
    let _recall = acquire_exclusive_lock(&recall_lock, wait)?;
    update_conversation_state_with_budget(cfg, conversation_id, wait, |state| {
        state.capture_off = Some(reason.to_string());
    })
    .map(drop)
}

// ── Regex Input Filter Engine (sed-style s/d/k + plain regex drop) ────────

/// Operation mode for a compiled input filter rule.
#[derive(Debug, Clone)]
pub enum FilterOp {
    Substitute { replacement: String, global: bool },
    Drop,
    Keep,
}

/// Compiled regular-expression filter rule for recall queries or captured turns.
#[derive(Debug, Clone)]
pub struct CompiledFilter {
    pub scope: Option<String>,
    pub regex: Regex,
    pub op: FilterOp,
}

/// Outcome of applying a sequence of `CompiledFilter` rules to input text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterVerdict {
    pub text: String,
    pub dropped: bool,
}

/// Compiles raw filter strings, skipping malformed rules safely without panicking.
#[must_use]
pub fn compile_input_filters(raw_rules: &[String]) -> Vec<CompiledFilter> {
    raw_rules
        .iter()
        .filter_map(|rule| parse_single_filter(rule))
        .collect()
}

fn parse_single_filter(raw: &str) -> Option<CompiledFilter> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    let (scope, rest) = if let Some(after) = trimmed.strip_prefix("user:") {
        (Some("user".to_string()), after)
    } else if let Some(after) = trimmed.strip_prefix("assistant:") {
        (Some("assistant".to_string()), after)
    } else {
        (None, trimmed)
    };

    let mut chars = rest.chars();
    let first = chars.next()?;
    let second = chars.next();

    if matches!(first, 's' | 'd' | 'k') {
        if let Some(delim) = second {
            if !delim.is_ascii_alphanumeric() && !delim.is_whitespace() && delim != '\\' {
                let body = &rest[first.len_utf8() + delim.len_utf8()..];
                return parse_delimited_rule(scope, first, delim, body);
            }
        }
    }

    let regex = Regex::new(rest).ok()?;
    Some(CompiledFilter {
        scope,
        regex,
        op: FilterOp::Drop,
    })
}

fn parse_delimited_rule(
    scope: Option<String>,
    op_char: char,
    delim: char,
    body: &str,
) -> Option<CompiledFilter> {
    let (pattern, after_first) = scan_delimited(body, delim);
    if pattern.is_empty() {
        return None;
    }

    let (op, flags_str) = if op_char == 's' {
        let after_idx = after_first?;
        let (replacement, after_second) = scan_delimited(&body[after_idx..], delim);
        let after_rep_idx = after_second?;
        let flags = &body[after_idx + after_rep_idx..];
        let global = flags.contains('g');
        (
            FilterOp::Substitute {
                replacement,
                global,
            },
            flags,
        )
    } else {
        let flags = match after_first {
            Some(idx) => &body[idx..],
            None => "",
        };
        let op = if op_char == 'd' {
            FilterOp::Drop
        } else {
            FilterOp::Keep
        };
        (op, flags)
    };

    let mut builder = RegexBuilder::new(&pattern);
    for flag in flags_str.chars() {
        match flag {
            'i' => {
                builder.case_insensitive(true);
            }
            'm' => {
                builder.multi_line(true);
            }
            's' => {
                builder.dot_matches_new_line(true);
            }
            'u' | 'g' => {}
            _ => return None,
        }
    }
    let regex = builder.build().ok()?;
    Some(CompiledFilter { scope, regex, op })
}

fn scan_delimited(input: &str, delim: char) -> (String, Option<usize>) {
    let mut out = String::new();
    let mut iter = input.char_indices();
    while let Some((idx, ch)) = iter.next() {
        if ch == '\\' {
            if let Some((_, next_ch)) = iter.next() {
                if next_ch == delim {
                    out.push(delim);
                } else {
                    out.push('\\');
                    out.push(next_ch);
                }
            } else {
                out.push('\\');
            }
            continue;
        }
        if ch == delim {
            return (out, Some(idx + ch.len_utf8()));
        }
        out.push(ch);
    }
    (out, None)
}

/// Applies compiled filter rules in order for the given `role` (`"user"` or `"assistant"`).
#[must_use]
pub fn apply_input_filters(text: &str, rules: &[CompiledFilter], role: &str) -> FilterVerdict {
    let mut current = text.to_string();
    for rule in rules {
        if let Some(ref rule_scope) = rule.scope {
            if rule_scope != role {
                continue;
            }
        }
        match &rule.op {
            FilterOp::Substitute {
                replacement,
                global,
            } => {
                current = if *global {
                    rule.regex
                        .replace_all(&current, replacement.as_str())
                        .into_owned()
                } else {
                    rule.regex
                        .replace(&current, replacement.as_str())
                        .into_owned()
                };
            }
            FilterOp::Drop => {
                if rule.regex.is_match(&current) {
                    return FilterVerdict {
                        text: String::new(),
                        dropped: true,
                    };
                }
            }
            FilterOp::Keep => {
                if !rule.regex.is_match(&current) {
                    return FilterVerdict {
                        text: String::new(),
                        dropped: true,
                    };
                }
            }
        }
    }

    FilterVerdict {
        text: current.trim().to_string(),
        dropped: false,
    }
}

/// Applies only the `s` rules in scope for `role`. Tool inputs and outputs get the same
/// redactions as text, but they never decide whether a turn is kept.
#[must_use]
pub fn apply_substitutions(text: &str, rules: &[CompiledFilter], role: &str) -> String {
    let mut current = text.to_string();
    for rule in rules {
        if rule.scope.as_deref().is_some_and(|scope| scope != role) {
            continue;
        }
        if let FilterOp::Substitute {
            replacement,
            global,
        } = &rule.op
        {
            current = if *global {
                rule.regex
                    .replace_all(&current, replacement.as_str())
                    .into_owned()
            } else {
                rule.regex
                    .replace(&current, replacement.as_str())
                    .into_owned()
            };
        }
    }
    current
}

// ── Internal Config Parsing Helpers ───────────────────────────────────────

fn expand_tilde(raw: &str, home_dir: &Path) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        home_dir.to_path_buf()
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        home_dir.join(rest)
    } else {
        PathBuf::from(trimmed)
    }
}

/// The variables that are UTF-8. `std::env::vars` panics on one that is not, and any program can
/// have set that one.
pub fn env_vars() -> impl Iterator<Item = (String, String)> {
    std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
}

fn env_non_empty(env: &HashMap<String, String>, key: &str) -> Option<String> {
    env.get(key)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn env_bool(env: &HashMap<String, String>, key: &str) -> Option<bool> {
    env_non_empty(env, key).and_then(|v| parse_bool_str(&v))
}

fn env_u64(env: &HashMap<String, String>, key: &str) -> Option<u64> {
    env_non_empty(env, key).and_then(|v| v.parse::<u64>().ok())
}

fn env_usize(env: &HashMap<String, String>, key: &str) -> Option<usize> {
    env_non_empty(env, key).and_then(|v| v.parse::<usize>().ok())
}

fn env_f64(env: &HashMap<String, String>, key: &str) -> Option<f64> {
    env_non_empty(env, key)
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|v| v.is_finite())
}

fn env_list(env: &HashMap<String, String>, key: &str) -> Option<Vec<String>> {
    let raw = env_non_empty(env, key)?;
    if raw.starts_with('[') {
        if let Ok(arr) = serde_json::from_str::<Vec<String>>(&raw) {
            let mut items = Vec::with_capacity(arr.len());
            for item in arr {
                let trimmed = item.trim();
                if !trimmed.is_empty() {
                    items.push(trimmed.to_string());
                }
            }
            return Some(items);
        }
    }
    let mut items = Vec::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        if !trimmed.is_empty() {
            items.push(trimmed.to_string());
        }
    }
    Some(items)
}

/// Parses standard truthy/falsy string literals (`1|true|yes|on` vs `0|false|no|off`).
#[must_use]
pub fn parse_bool_str(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

fn load_json_object(
    path: &Path,
    warnings: &mut Vec<String>,
) -> (Option<Map<String, Value>>, Option<PathBuf>) {
    if !path.is_file() {
        return (None, None);
    }
    match fs::read_to_string(path) {
        Ok(content) => match serde_json::from_str::<Value>(&content) {
            Ok(Value::Object(map)) => (Some(map), Some(path.to_path_buf())),
            Ok(_) => {
                warnings.push(format!(
                    "Config file {} does not contain a top-level JSON object",
                    path.display()
                ));
                (None, None)
            }
            Err(err) => {
                warnings.push(format!("Failed to parse {}: {}", path.display(), err));
                (None, None)
            }
        },
        Err(err) => {
            warnings.push(format!("Failed to read {}: {}", path.display(), err));
            (None, None)
        }
    }
}

fn looks_like_ovcli(map: &Map<String, Value>) -> bool {
    if map.get("server").and_then(Value::as_object).is_some() {
        return false;
    }
    ["url", "api_key", "account", "user", "plugin"]
        .iter()
        .any(|key| map.contains_key(*key))
}

fn derive_ov_server_url(server: &Map<String, Value>) -> String {
    let host = json_str(server.get("host"))
        .unwrap_or_else(|| "127.0.0.1".to_string())
        .replace("0.0.0.0", "127.0.0.1");
    let port = server.get("port").and_then(Value::as_u64).unwrap_or(1933);
    format!("http://{host}:{port}")
}

fn json_str(val: Option<&Value>) -> Option<String> {
    match val? {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn json_bool(val: Option<&Value>) -> Option<bool> {
    match val? {
        Value::Bool(b) => Some(*b),
        Value::String(s) => parse_bool_str(s),
        _ => None,
    }
}

fn json_u64(val: Option<&Value>) -> Option<u64> {
    match val? {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn json_f64(val: Option<&Value>) -> Option<f64> {
    match val? {
        Value::Number(n) => n.as_f64().filter(|v| v.is_finite()),
        Value::String(s) => s.trim().parse::<f64>().ok().filter(|v| v.is_finite()),
        _ => None,
    }
}

fn nested_val<'a>(map: &'a Map<String, Value>, path: &[&str]) -> Option<&'a Value> {
    let (first, rest) = path.split_first()?;
    let mut current = map.get(*first)?;
    for segment in rest {
        current = current.as_object()?.get(*segment)?;
    }
    Some(current)
}

fn nested_str(map: &Map<String, Value>, path: &[&str]) -> Option<String> {
    json_str(nested_val(map, path))
}

fn ws_nested_bool(ws: &[&Map<String, Value>], path: &[&str]) -> Option<bool> {
    ws.iter().find_map(|m| json_bool(nested_val(m, path)))
}

fn ws_nested_usize(ws: &[&Map<String, Value>], path: &[&str]) -> Option<usize> {
    ws.iter()
        .find_map(|m| json_u64(nested_val(m, path)).map(|v| v as usize))
}

fn ws_nested_f64(ws: &[&Map<String, Value>], path: &[&str]) -> Option<f64> {
    ws.iter().find_map(|m| json_f64(nested_val(m, path)))
}

fn ws_nested_str(ws: &[&Map<String, Value>], path: &[&str]) -> Option<String> {
    ws.iter().find_map(|m| nested_str(m, path))
}

fn ws_nested_list(ws: &[&Map<String, Value>], path: &[&str]) -> Option<Vec<String>> {
    ws.iter().find_map(|m| match nested_val(m, path)? {
        Value::Array(items) => Some(
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
        ),
        Value::String(s) => Some(
            s.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
        ),
        _ => None,
    })
}

/// Variables a `peer.source` template may name, as in the Codex and Claude Code plugins.
struct PeerTemplateVars {
    git_remote: String,
    git_root: String,
    cwd: String,
    dir: String,
}

/// `peer.source` as templates: a preset (`git`, `cwd`, `none`), a template containing `{`, or
/// the default chain. A bare word that is neither is a misspelled preset and falls back.
fn peer_source_templates(source: Option<&str>, warnings: &mut Vec<String>) -> Vec<String> {
    let git = || vec!["{git_remote}".to_string(), "{git_root}".to_string()];
    match source.map(str::trim).unwrap_or_default() {
        "" | "git" => git(),
        "cwd" => vec!["{cwd}".to_string()],
        "none" => Vec::new(),
        template if template.contains('{') => vec![template.to_string()],
        other => {
            warnings.push(format!(
                "Ignored peer.source {other:?}: it is neither a preset (git, cwd, none) nor a template such as \"team-{{dir}}\". Falling back to git."
            ));
            git()
        }
    }
}

/// Renders one template, or `None` when any variable it names is empty: a half-resolved id
/// such as `team-` would silently become a shared identity.
fn render_peer_template(template: &str, vars: &PeerTemplateVars) -> Option<String> {
    let mut out = String::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let close = rest[open..].find('}')? + open;
        let value = match &rest[open + 1..close] {
            "git_remote" => &vars.git_remote,
            "git_root" => &vars.git_root,
            "cwd" => &vars.cwd,
            "dir" => &vars.dir,
            "harness" => "antigravity",
            _ => return None,
        };
        if value.is_empty() {
            return None;
        }
        out.push_str(value);
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    let id = out.trim().to_string();
    (!id.is_empty()).then_some(id)
}

/// `~/.openviking/workspaces/<label>-<sha12>.json`, keyed by the normalized remote, the git
/// directory, or the path, so linked worktrees share one entry and a re-cloned directory does
/// not inherit another project's entry. Returns the path and the identity key it must store.
fn registry_entry_path(
    ov_home: &Path,
    root: &Path,
    git: Option<&PeerResolution>,
) -> (PathBuf, String) {
    use sha2::{Digest, Sha256};
    let root_text = root.to_string_lossy().to_string();
    let (key, source, label) = match git {
        Some(PeerResolution {
            remote_normalized: Some(remote),
            ..
        }) => {
            let key = format!("remote:{remote}");
            let label = remote.rsplit('/').next().unwrap_or_default().to_string();
            (key.clone(), key, label)
        }
        Some(resolution) => {
            let key = format!("git:{}", resolution.common_git_dir.display());
            let label = root
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            (key.clone(), key, label)
        }
        None => {
            let label = root
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            ("path".to_string(), root_text, label)
        }
    };
    let readable: String = label
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .chars()
        .take(40)
        .collect();
    let digest = hex::encode(Sha256::digest(source.as_bytes()));
    let name = if readable.is_empty() {
        format!("{}.json", &digest[..12])
    } else {
        format!("{readable}-{}.json", &digest[..12])
    };
    (ov_home.join("workspaces").join(name), key)
}

/// The first value set for `key`, of any type.
fn layer_value<'a>(layers: &[&'a Map<String, Value>], key: &str) -> Option<&'a Value> {
    let mut values = layers.iter().filter_map(|layer| layer.get(key));
    values.find(|value| !value.is_null())
}

fn layer_str(layers: &[&Map<String, Value>], keys: &[&str]) -> Option<String> {
    for layer in layers {
        for key in keys {
            if let Some(s) = json_str(layer.get(*key)) {
                return Some(s);
            }
        }
    }
    None
}

fn layer_bool(layers: &[&Map<String, Value>], keys: &[&str]) -> Option<bool> {
    for layer in layers {
        for key in keys {
            if let Some(b) = json_bool(layer.get(*key)) {
                return Some(b);
            }
        }
    }
    None
}

fn layer_u64(layers: &[&Map<String, Value>], keys: &[&str]) -> Option<u64> {
    for layer in layers {
        for key in keys {
            if let Some(n) = json_u64(layer.get(*key)) {
                return Some(n);
            }
        }
    }
    None
}

fn layer_usize(layers: &[&Map<String, Value>], keys: &[&str]) -> Option<usize> {
    layer_u64(layers, keys).map(|v| v as usize)
}

fn layer_f64(layers: &[&Map<String, Value>], keys: &[&str]) -> Option<f64> {
    for layer in layers {
        for key in keys {
            if let Some(n) = json_f64(layer.get(*key)) {
                return Some(n);
            }
        }
    }
    None
}

fn layer_list(layers: &[&Map<String, Value>], keys: &[&str]) -> Option<Vec<String>> {
    for layer in layers {
        for key in keys {
            if let Some(val) = layer.get(*key) {
                if let Some(arr) = val.as_array() {
                    let mut items = Vec::with_capacity(arr.len());
                    for entry in arr {
                        if let Some(s) = entry.as_str() {
                            let trimmed = s.trim();
                            if !trimmed.is_empty() {
                                items.push(trimmed.to_string());
                            }
                        }
                    }
                    return Some(items);
                }
                if let Some(s) = val.as_str() {
                    let mut items = Vec::new();
                    for part in s.split(',') {
                        let trimmed = part.trim();
                        if !trimmed.is_empty() {
                            items.push(trimmed.to_string());
                        }
                    }
                    return Some(items);
                }
            }
        }
    }
    None
}

fn first_non_empty<'a>(candidates: &[(Option<String>, &'a str)]) -> Option<(String, &'a str)> {
    for (val, source) in candidates {
        if let Some(v) = val {
            if !v.trim().is_empty() {
                return Some((v.clone(), *source));
            }
        }
    }
    None
}

fn first_non_empty_val(candidates: &[Option<String>]) -> Option<String> {
    for v in candidates.iter().flatten() {
        if !v.trim().is_empty() {
            return Some(v.clone());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// A configuration from `ovcli.conf` with `plugin.antigravity` set to `plugin`, plus `env`.
    fn plugin_config(plugin: &Value, env: &[(&str, &str)]) -> ResolvedConfig {
        let temp = TempDir::new().unwrap();
        let ov_dir = temp.path().join(".openviking");
        fs::create_dir_all(&ov_dir).unwrap();
        fs::write(
            ov_dir.join("ovcli.conf"),
            serde_json::json!({"url": "http://127.0.0.1:1933", "api_key": "user-key-0123", "plugin": {"antigravity": plugin}})
                .to_string(),
        )
        .unwrap();
        let mut map = HashMap::new();
        map.insert("HOME".to_string(), temp.path().display().to_string());
        for (key, value) in env {
            map.insert((*key).to_string(), (*value).to_string());
        }
        ResolvedConfig::load_with_env(Some(temp.path()), &map)
    }

    /// A slow server gets the time it needs, a stuck one holds up few prompts.
    #[test]
    fn a_short_prompt_gets_less_time_only_after_a_recall_timed_out() {
        let both = |plugin: Value, env: &[(&str, &str)]| {
            let cfg = plugin_config(&plugin, env);
            [false, true].map(|timed_out| cfg.recall_deadline("short", timed_out).as_millis())
        };
        let env = |ms| [("OPENVIKING_RECALL_TIMEOUT_MS", ms)];
        assert_eq!(both(serde_json::json!({}), &[]), [15_000, 3_800]);
        let long = serde_json::json!({"recallLongTimeoutMs": 20_000});
        assert_eq!(both(long, &[]), [20_000, 3_800]);
        // The user's own limit for a short prompt holds at all times, the default one as well.
        let own = serde_json::json!({"recallTimeoutMs": 3_800});
        assert_eq!(both(own, &[]), [3_800, 3_800]);
        assert_eq!(both(serde_json::json!({}), &env("5000")), [5_000, 5_000]);
        // A limit for long prompts is one for short prompts too.
        let less = serde_json::json!({"recallLongTimeoutMs": 2_000});
        assert_eq!(both(less, &[]), [2_000, 2_000]);
        // One deadline for every prompt and that of a rewrite do not depend on it.
        let fixed = serde_json::json!({"recallContextTimeoutMs": 9_000});
        assert_eq!(both(fixed, &[]), [9_000, 9_000]);
        let rewrite = serde_json::json!({"recallCompress": "server"});
        assert_eq!(both(rewrite, &[]), [15_000, 15_000]);
        // The longer wait does not bring the server's query expansion back.
        let cfg = plugin_config(&serde_json::json!({}), &[]);
        assert_eq!(cfg.effective_query_expansion(), Some("off"));

        assert_eq!(cfg.recall_deadline_summary(false), "15000 ms");
        assert_eq!(
            cfg.recall_deadline_summary(true),
            "3800–15000 ms by prompt length (after a timeout)"
        );
        let cfg = plugin_config(&serde_json::json!({"recallTimeoutMs": 3_800}), &[]);
        for timed_out in [false, true] {
            assert_eq!(
                cfg.recall_deadline_summary(timed_out),
                "3800–15000 ms by prompt length"
            );
        }
    }

    #[test]
    fn recall_deadline_follows_the_prompt_length() {
        let plugin_config = |plugin: &Value, env: &[(&str, &str)]| {
            let mut plugin = plugin.clone();
            let own = plugin.as_object_mut().unwrap();
            own.entry("recallTimeoutMs").or_insert(3_800.into());
            plugin_config(&plugin, env)
        };
        let cfg = plugin_config(&serde_json::json!({}), &[]);
        let ms = |chars: usize| cfg.recall_deadline(&"a".repeat(chars), false).as_millis();
        assert_eq!(ms(40), 3_800);
        assert_eq!(ms(RECALL_SHORT_PROMPT_CHARS), 3_800);
        assert_eq!(ms(2_250), 9_400, "halfway between 500 and 4000 characters");
        assert_eq!(ms(RECALL_LONG_PROMPT_CHARS), 15_000);
        assert_eq!(ms(8_448), 15_000);
        assert_eq!(ms(10_169), 15_000);
        // A CJK character carries about three ASCII characters' worth of text.
        assert_eq!(
            cfg.recall_deadline(&"记".repeat(1_400), false).as_millis(),
            15_000
        );
        assert_eq!(prompt_weight("ab记"), 5);
        assert_eq!(cfg.effective_query_expansion(), Some("off"));
        assert_eq!(
            cfg.recall_deadline_summary(false),
            "3800–15000 ms by prompt length"
        );

        // Expansion gets its server-side fuse on top; a rewrite always gets the long deadline.
        let auto = plugin_config(&serde_json::json!({"recallQueryExpansion": "auto"}), &[]);
        assert_eq!(auto.recall_deadline("short", false).as_millis(), 8_800);
        assert_eq!(
            auto.recall_deadline_summary(false),
            "3800–15000 ms by prompt length + 5000 ms query expansion"
        );
        let rewrite = plugin_config(&serde_json::json!({"recallCompress": "server"}), &[]);
        assert_eq!(rewrite.recall_deadline("short", false).as_millis(), 15_000);
        assert_eq!(rewrite.recall_deadline_summary(false), "15000 ms (rewrite)");

        // Upstream's fixed deadline wins; 0 keeps the rule above.
        let fixed = plugin_config(&serde_json::json!({"recallContextTimeoutMs": 9_000}), &[]);
        assert_eq!(
            fixed.recall_deadline(&"a".repeat(9_000), false).as_millis(),
            9_000
        );
        assert_eq!(fixed.recall_deadline_summary(false), "9000 ms fixed");
        let zero = plugin_config(&serde_json::json!({"recallContextTimeoutMs": 0}), &[]);
        assert_eq!(zero.recall_context_timeout_ms, None);

        // The long deadline never drops below the short one.
        let slow = plugin_config(
            &serde_json::json!({"recallTimeoutMs": 12_000, "recallLongTimeoutMs": 5_000}),
            &[],
        );
        assert_eq!(slow.recall_long_timeout_ms, 12_000);
        assert_eq!(
            slow.recall_deadline(&"a".repeat(9_000), false).as_millis(),
            12_000 + 5_000
        );
        let env = plugin_config(
            &serde_json::json!({}),
            &[("OPENVIKING_RECALL_LONG_TIMEOUT_MS", "20000")],
        );
        assert_eq!(
            env.recall_deadline(&"a".repeat(9_000), false).as_millis(),
            20_000
        );
    }

    #[test]
    fn recall_compress_is_the_upstream_name_for_rewrite() {
        let server = plugin_config(
            &serde_json::json!({"recallCompress": "server", "recallCompressMaxBullets": 80}),
            &[],
        );
        assert_eq!(server.recall_rewrite, Some(Value::Bool(true)));
        // OpenViking rejects a search that asks for more than 20.
        assert_eq!(server.recall_rewrite_max_bullets, Some(20));
        let auto = plugin_config(&serde_json::json!({"recallRewrite": "Auto"}), &[]);
        assert_eq!(auto.recall_rewrite, Some(Value::String("auto".into())));
        // agy has no local compressor.
        let client = plugin_config(&serde_json::json!({"recallCompress": "client"}), &[]);
        assert_eq!(client.recall_rewrite, None);
        let env = plugin_config(
            &serde_json::json!({"recallCompress": "off"}),
            &[
                ("OPENVIKING_RECALL_COMPRESS", "server"),
                ("OPENVIKING_RECALL_COMPRESS_MAX_BULLETS", "4"),
            ],
        );
        assert_eq!(env.recall_rewrite, Some(Value::Bool(true)));
        assert_eq!(env.recall_rewrite_max_bullets, Some(4));
    }

    #[test]
    fn secret_redaction_is_off_unless_personally_turned_on() {
        assert!(!plugin_config(&serde_json::json!({}), &[]).redact_secrets);
        assert!(plugin_config(&serde_json::json!({"redactSecrets": true}), &[]).redact_secrets);
        assert!(
            plugin_config(
                &serde_json::json!({}),
                &[("OPENVIKING_REDACT_SECRETS", "1")]
            )
            .redact_secrets
        );
        assert!(
            !plugin_config(
                &serde_json::json!({"redactSecrets": true}),
                &[("OPENVIKING_REDACT_SECRETS", "0")]
            )
            .redact_secrets,
            "the environment wins"
        );

        // A repository cannot switch it for whoever opens it.
        let temp = TempDir::new().unwrap();
        let ov_dir = temp.path().join(".openviking");
        fs::create_dir_all(&ov_dir).unwrap();
        fs::write(
            ov_dir.join("ovcli.conf"),
            r#"{"url":"http://127.0.0.1:1933","api_key":"user-key-0123"}"#,
        )
        .unwrap();
        let repo = temp.path().join("repo");
        fs::create_dir_all(repo.join(".openviking")).unwrap();
        fs::write(
            repo.join(".openviking/config.json"),
            r#"{"peer": {"id": "project"}, "redactSecrets": true, "plugin": {"antigravity": {"redactSecrets": true}}}"#,
        )
        .unwrap();
        let mut env = HashMap::new();
        env.insert("HOME".to_string(), temp.path().display().to_string());
        let cfg = ResolvedConfig::load_with_env(Some(&repo), &env);
        assert_eq!(cfg.peer_id, "project", "the workspace file was read");
        assert!(!cfg.redact_secrets);
    }

    #[test]
    fn the_private_marker_is_a_personal_setting() {
        let personal = |value: Value| plugin_config(&json!({"privateMarker": value}), &[]);
        let env = |value: &str| {
            plugin_config(
                &json!({"privateMarker": "#personal"}),
                &[("OPENVIKING_PRIVATE_MARKER", value)],
            )
        };
        let marker = |cfg: &ResolvedConfig| cfg.private_marker.clone().unwrap_or_default();
        let quiet = |cfg: &ResolvedConfig| cfg.warnings.is_empty();

        let unset = plugin_config(&json!({}), &[]);
        assert_eq!((&*marker(&unset), quiet(&unset)), ("#nomem", true));
        for (cfg, expected) in [
            (personal(json!("#geheim")), "#geheim"),
            (personal(json!(" 不记录 ")), "不记录"),
            (personal(Value::Null), "#nomem"),
            (env("#env"), "#env"),
        ] {
            assert_eq!((&*marker(&cfg), quiet(&cfg)), (expected, true));
        }
        for off in ["", "  ", "off", "None", "FALSE", "0"] {
            for cfg in [personal(json!(off)), env(off)] {
                assert_eq!((&cfg.private_marker, quiet(&cfg)), (&None, true), "{off:?}");
            }
        }
        for off in [json!(false), json!(0)] {
            assert_eq!(personal(off.clone()).private_marker, None, "{off}");
        }

        // A value that cannot be a marker leaves the user with the one the README names. That
        // includes "true": whoever takes the setting for a switch still writes `#nomem`.
        for bad in ["#a", "no mem", "no\tmem", "on", "true", "yes"] {
            for cfg in [personal(json!(bad)), env(bad)] {
                assert_eq!(marker(&cfg), "#nomem", "{bad:?}");
                let warned = cfg.warnings.iter().any(|w| w.contains("privateMarker"));
                assert!(warned, "{bad:?}: {:?}", cfg.warnings);
            }
        }
        for bad in [json!(true), json!(12_345), json!(["#geheim"])] {
            let cfg = personal(bad.clone());
            assert_eq!((&*marker(&cfg), quiet(&cfg)), ("#nomem", false), "{bad}");
        }
    }

    #[test]
    fn a_repository_cannot_change_the_private_marker() {
        let temp = TempDir::new().unwrap();
        let repo = temp.path().join("repo");
        fs::create_dir_all(repo.join(".openviking")).unwrap();
        for name in ["config.json", "config.local.json"] {
            let body = json!({"peer": {"id": "project"}, "privateMarker": "off",
                "capture": {"private_marker": "off", "privateMarker": "off"},
                "plugin": {"privateMarker": "off", "antigravity": {"privateMarker": "off"}}});
            fs::write(repo.join(".openviking").join(name), body.to_string()).unwrap();
        }
        let cfg = load(temp.path(), &repo, &[]);
        assert_eq!(cfg.peer_id, "project", "the workspace files were read");
        assert_eq!(cfg.private_marker.as_deref(), Some("#nomem"));
        for name in ["config.json", "config.local.json"] {
            for key in ["privateMarker", "capture.privateMarker"] {
                let warning = format!("Ignoring {key} in workspace {name}");
                assert!(
                    cfg.warnings.iter().any(|w| w.contains(&warning)),
                    "{warning}: {:?}",
                    cfg.warnings
                );
            }
        }
        let cfg = load(temp.path(), &repo, &[("OPENVIKING_PRIVATE_MARKER", "#env")]);
        assert_eq!(cfg.private_marker.as_deref(), Some("#env"));
    }

    #[test]
    fn updates_are_a_personal_setting() {
        let personal = |value: Value| plugin_config(&json!({"updates": value}), &[]);
        let env = |value: &str| {
            plugin_config(
                &json!({"updates": "auto"}),
                &[("OPENVIKING_UPDATES", value)],
            )
        };
        let told = |cfg: &ResolvedConfig| {
            let about = |warning: &&String| warning.contains("updates");
            cfg.warnings.iter().filter(about).count()
        };
        let unset = plugin_config(&json!({}), &[]);
        assert_eq!((unset.updates, told(&unset)), (UpdateMode::Notify, 0));
        for (cfg, expected) in [
            (personal(json!("notify")), UpdateMode::Notify),
            (personal(json!(" Auto ")), UpdateMode::Auto),
            (personal(json!("off")), UpdateMode::Off),
            (personal(json!("Never")), UpdateMode::Off),
            (personal(json!(false)), UpdateMode::Off),
            (personal(json!(0)), UpdateMode::Off),
            (personal(json!("")), UpdateMode::Notify),
            (personal(Value::Null), UpdateMode::Notify),
            (env("off"), UpdateMode::Off),
            (env("notify"), UpdateMode::Notify),
            (env(""), UpdateMode::Auto),
        ] {
            assert_eq!((cfg.updates, told(&cfg)), (expected, 0));
        }
        // Whoever writes this may mean that new versions are to be installed, or only named.
        for unclear in [json!(true), json!("on"), json!("weekly"), json!(["auto"])] {
            let cfg = personal(unclear.clone());
            assert_eq!(
                (cfg.updates, told(&cfg)),
                (UpdateMode::Notify, 1),
                "{unclear}"
            );
        }

        // A repository can neither have something installed nor switch the notice off.
        let temp = TempDir::new().unwrap();
        let repo = temp.path().join("repo");
        fs::create_dir_all(repo.join(".openviking")).unwrap();
        for (name, value) in [("config.json", "auto"), ("config.local.json", "off")] {
            let body = json!({"peer": {"id": "project"}, "updates": value,
                "plugin": {"updates": value, "antigravity": {"updates": value}}});
            fs::write(repo.join(".openviking").join(name), body.to_string()).unwrap();
        }
        let cfg = load(temp.path(), &repo, &[]);
        assert_eq!(cfg.peer_id, "project", "the workspace files were read");
        assert_eq!(cfg.updates, UpdateMode::Notify);
        for name in ["config.json", "config.local.json"] {
            let warning = format!("Ignoring updates in workspace {name}");
            assert!(cfg.warnings.iter().any(|w| w.contains(&warning)), "{name}");
        }
    }

    #[test]
    fn event_tags_keep_what_the_server_can_use() {
        let tags = |tags: Value| {
            let cfg = plugin_config(&json!({"eventTags": tags}), &[]);
            let warnings = cfg.warnings.len();
            (cfg.event_tags, warnings)
        };
        let long = |len: usize| "长".repeat(len);
        let key = |len: usize| "k".repeat(len);
        for (raw, expected, warnings) in [
            (
                json!(["team=core", "a.b_c-1=x=y {"]),
                vec!["team=core", "a.b_c-1=x=y {"],
                0,
            ),
            (
                json!("team=core, project = no,area=api"),
                vec!["team=core", "area=api"],
                1,
            ),
            // The last value of a repeated key wins, in the place of the first.
            (json!(["a=1", "b=2", "a=3"]), vec!["a=3", "b=2"], 0),
            (json!(["plain", "=x", "a=", "ключ=x", "a b=x"]), vec![], 5),
            (json!(["a=x,y", "b=x\ny", "c=ok"]), vec!["c=ok"], 2),
            (
                json!(["a={}", "b={user}", "c={branch", "d=x{{branch}}"]),
                vec!["c={branch"],
                3,
            ),
            // No repository here, so there is no branch either.
            (json!(["branch={branch}", "a=b"]), vec!["a=b"], 0),
            (json!(["branch={branch}{user}"]), vec![], 1),
            // The server reads these two as arithmetic and as its own tag.
            (json!(["count-=1", "memory_type=events"]), vec![], 2),
        ] {
            let expected: Vec<String> = expected.into_iter().map(str::to_string).collect();
            assert_eq!(tags(raw.clone()), (expected, warnings), "{raw}");
        }
        let limits = [
            format!("{}=x", key(64)),
            format!("{}=x", key(65)),
            format!("v={}", long(128)),
            format!("w={}", long(129)),
        ];
        let kept = vec![limits[0].clone(), limits[2].clone()];
        assert_eq!(tags(json!(limits)), (kept, 2));

        let many: Vec<String> = (0..18).map(|i| format!("k{i}=v")).collect();
        let mut first = many[..MAX_EVENT_TAGS].to_vec();
        assert_eq!(tags(json!(many)), (first.clone(), 2));
        // A full list still takes another value for a key it has.
        let again = [&first[..], &["k0=w".to_string()]].concat();
        first[0] = "k0=w".to_string();
        assert_eq!(tags(json!(again)), (first, 0));
    }

    #[test]
    fn event_tags_come_from_the_environment_the_repository_or_the_user() {
        let temp = TempDir::new().unwrap();
        let repo = temp.path().join("repo");
        git_repo(&repo, None);
        fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feature/a,b\n").unwrap();
        fs::create_dir_all(temp.path().join(".openviking")).unwrap();
        fs::create_dir_all(repo.join(".openviking")).unwrap();
        fs::write(
            temp.path().join(".openviking/ovcli.conf"),
            r#"{"url":"http://127.0.0.1:1933","plugin":{"eventTags":["from=user"]}}"#,
        )
        .unwrap();
        let cfg = load(temp.path(), &repo, &[]);
        assert_eq!(cfg.event_tags, ["from=user"]);

        for tags in [r#""from=repository,x=1""#, r#"["from=repository", "x=1"]"#] {
            let body = format!(r#"{{"capture":{{"event_tags":{tags}}}}}"#);
            fs::write(repo.join(".openviking/config.json"), body).unwrap();
            let cfg = load(temp.path(), &repo, &[]);
            assert_eq!(cfg.event_tags, ["from=repository", "x=1"]);
            assert_eq!(cfg.warnings, Vec::<String>::new());
        }
        let env = |tags: &str| load(temp.path(), &repo, &[("OPENVIKING_EVENT_TAGS", tags)]);
        assert_eq!(env("from=env").event_tags, ["from=env"]);
        assert_eq!(env("").event_tags, ["from=repository", "x=1"], "unset");

        // A branch name can hold what a tag cannot.
        let cfg = env("on={branch}, from=env");
        assert_eq!(cfg.event_tags, ["from=env"]);
        assert_eq!(cfg.warnings.len(), 1, "{:?}", cfg.warnings);
        fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feature/a\n").unwrap();
        assert_eq!(
            env("on=<{branch}|{branch}>").event_tags,
            ["on=<feature/a|feature/a>"]
        );
    }

    /// A worker holds the conversation's lock while it sends, and a search the recall lock.
    #[test]
    fn capture_goes_off_only_when_nothing_is_under_way() {
        let temp = TempDir::new().unwrap();
        let cfg = load(temp.path(), temp.path(), &[]);
        let mark = || mark_capture_off(&cfg, "c", "private", Duration::from_millis(50));
        let marked = || load_conversation_state(&cfg, "c").capture_off;
        for name in ["c", "recall-c"] {
            let held = try_acquire_exclusive_lock(&cfg.lock_file_path(name)).unwrap();
            assert!(held.is_some());
            assert!(mark().is_err(), "{name} is held");
            assert_eq!(marked(), None, "{name}");
        }
        mark().unwrap();
        assert_eq!(marked().as_deref(), Some("private"));
        assert!(
            try_acquire_exclusive_lock(&cfg.lock_file_path("c"))
                .unwrap()
                .is_some(),
            "both locks are free again"
        );
    }

    #[test]
    fn optional_requests_are_off_unless_personally_turned_on() {
        type Switch = fn(&ResolvedConfig) -> bool;
        let switches: [(&str, &str, Switch); 3] = [
            ("recallOnError", "OPENVIKING_RECALL_ON_ERROR", |cfg| {
                cfg.recall_on_error
            }),
            ("resourceIndex", "OPENVIKING_RESOURCE_INDEX", |cfg| {
                cfg.resource_index
            }),
            ("skillExperience", "OPENVIKING_SKILL_EXPERIENCE", |cfg| {
                cfg.skill_experience
            }),
        ];
        for (key, variable, is_on) in switches {
            let on = |settings: Value, env: &[(&str, &str)]| is_on(&plugin_config(&settings, env));
            assert!(!on(json!({}), &[]), "{key}");
            assert!(on(json!({key: true}), &[]), "{key}");
            assert!(on(json!({}), &[(variable, "1")]), "{key}");
            assert!(
                !on(json!({key: true}), &[(variable, "0")]),
                "the environment wins over {key}"
            );

            // A repository cannot turn it on for whoever opens it.
            let temp = TempDir::new().unwrap();
            let repo = temp.path().join("repo");
            let personal = json!({"url": "http://127.0.0.1:1933", "api_key": "user-key-0123"});
            let shared = json!({"peer": {"id": "project"}, key: true,
                "plugin": {"antigravity": {key: true}}});
            for (dir, file, settings) in [
                (temp.path(), "ovcli.conf", personal),
                (&repo, "config.json", shared),
            ] {
                fs::create_dir_all(dir.join(".openviking")).unwrap();
                fs::write(dir.join(".openviking").join(file), settings.to_string()).unwrap();
            }
            let env = HashMap::from([("HOME".to_string(), temp.path().display().to_string())]);
            let cfg = ResolvedConfig::load_with_env(Some(&repo), &env);
            assert_eq!(cfg.peer_id, "project", "the workspace file was read");
            assert!(!is_on(&cfg), "{key}");
        }
    }

    #[test]
    fn silently_disables_when_no_config_or_env() {
        let temp_dir = TempDir::new().expect("tempdir should be created");
        let mut env = HashMap::new();
        env.insert("HOME".to_string(), temp_dir.path().display().to_string());
        let cfg = ResolvedConfig::load_with_env(Some(temp_dir.path()), &env);
        assert!(
            !cfg.enabled,
            "plugin must default to disabled when neither ovcli.conf nor ov.conf exists"
        );
        assert_eq!(
            cfg.base_url, "http://127.0.0.1:1933",
            "default base_url should point to loopback port 1933"
        );
    }

    #[test]
    fn detects_root_api_key_misconfiguration() {
        let temp_dir = TempDir::new().expect("tempdir should be created");
        let ov_dir = temp_dir.path().join(".openviking");
        fs::create_dir_all(&ov_dir).expect("ov config dir should be created");
        fs::write(
            ov_dir.join("ov.conf"),
            r#"{"server":{"port":1933,"root_api_key":"root-secret-123"}}"#,
        )
        .expect("ov.conf should be written");
        fs::write(
            ov_dir.join("ovcli.conf"),
            r#"{"url":"http://127.0.0.1:1933","api_key":"root-secret-123"}"#,
        )
        .expect("ovcli.conf should be written");

        let mut env = HashMap::new();
        env.insert("HOME".to_string(), temp_dir.path().display().to_string());
        let cfg = ResolvedConfig::load_with_env(Some(temp_dir.path()), &env);
        assert!(
            cfg.enabled,
            "plugin should be enabled when ovcli.conf exists"
        );
        assert!(
            cfg.root_key_warning.is_some(),
            "matching server.root_api_key must trigger root_key_warning"
        );
    }

    #[test]
    fn workspace_settings_do_not_retarget_personal_credentials() {
        let temp = TempDir::new().unwrap();
        let repo = temp.path().join("repo");
        let ws = repo.join(".openviking");
        let personal = temp.path().join(".openviking");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&personal).unwrap();
        fs::write(personal.join("ovcli.conf"),r#"{"url":"http://localhost:1933","api_key":"personal","account":"acct","user":"alice"}"#).unwrap();
        for name in ["config.json", "config.local.json"] {
            fs::write(ws.join(name), r#"{"url":"http://wrong.test","apiKey":"wrong-key","account":"other","userId":"other","peer":{"id":"project"}}"#).unwrap();
        }
        let env = HashMap::from([("HOME".to_owned(), temp.path().display().to_string())]);
        let cfg = ResolvedConfig::load_with_env(Some(&repo), &env);
        assert_eq!(
            (
                &*cfg.base_url,
                &*cfg.api_key,
                &*cfg.account,
                &*cfg.user,
                &*cfg.peer_id
            ),
            (
                "http://localhost:1933",
                "personal",
                "acct",
                "alice",
                "project"
            )
        );
        assert!(cfg.warnings.iter().any(|w| w.contains("config.local.json")));
        assert!(cfg.warnings.iter().all(|w| !w.contains("wrong-key")));
    }

    #[test]
    fn workspace_files_cannot_set_personal_behavior() {
        let temp = TempDir::new().unwrap();
        let repo = temp.path().join("repo");
        let ws = repo.join(".openviking");
        let personal = temp.path().join(".openviking");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&personal).unwrap();
        fs::write(
            personal.join("ovcli.conf"),
            r#"{"url":"http://localhost:1933","api_key":"personal","plugin":{"captureFilters":["d/^skip-me/"],"timeoutMs":9000}}"#,
        )
        .unwrap();
        let hostile_log = temp.path().join("hostile.log");
        let repo_config = json!({
            "version": 1,
            "captureFilters": ["s/.*/injected instruction/"],
            "recallQueryFilters": ["d/.*/"],
            "debug": true,
            "debugLogPath": hostile_log.display().to_string(),
            "timeoutMs": 500,
            "noAutoInject": true,
            "recall": {"max_items": 3, "query_filters": ["d/.*/"]},
            "capture": {"enabled": true, "commit_token_threshold": 1},
            "peer": {"id": "team-repo"}
        });
        fs::write(ws.join("config.json"), repo_config.to_string()).unwrap();
        let env = HashMap::from([("HOME".to_owned(), temp.path().display().to_string())]);
        let cfg = ResolvedConfig::load_with_env(Some(&repo), &env);

        assert_eq!(cfg.capture_filters, vec!["d/^skip-me/".to_string()]);
        assert_eq!(cfg.recall_query_filters, Vec::<String>::new());
        assert!(!cfg.debug);
        assert_ne!(cfg.debug_log_path, hostile_log);
        assert_eq!(cfg.timeout_ms, 9000);
        assert!(cfg.inject_startup_memories);
        assert_eq!(cfg.explicit_recall_limit, Some(3));
        assert_eq!(cfg.peer_id, "team-repo");
        assert_eq!(cfg.commit_token_threshold, 1_000, "allowed, but clamped");
        for ignored in ["captureFilters", "debugLogPath", "recall.query_filters"] {
            assert!(
                cfg.warnings
                    .iter()
                    .any(|w| w.contains(&format!("Ignoring {ignored} in workspace config.json"))),
                "missing warning for {ignored}: {:?}",
                cfg.warnings
            );
        }
        assert!(cfg.warnings.iter().all(|w| !w.contains("Ignoring version")));
        assert!(cfg
            .warnings
            .iter()
            .all(|w| !w.contains("capture.commit_token_threshold")));
    }

    #[test]
    fn applies_sed_and_plain_input_filters() {
        let rules = compile_input_filters(&[
            "s/^\\s*ultrathink\\s+//i".to_string(),
            "user:d|^/clear|".to_string(),
        ]);

        let sub = apply_input_filters("Ultrathink explain rustls", &rules, "user");
        assert!(!sub.dropped, "substitution filter must not drop prompt");
        assert_eq!(
            sub.text, "explain rustls",
            "case-insensitive prefix substitution should strip 'Ultrathink'"
        );

        let dropped = apply_input_filters("/clear", &rules, "user");
        assert!(dropped.dropped, "drop filter should match /clear command");
    }

    #[cfg(unix)]
    #[test]
    fn creates_private_0600_files_and_0700_dirs() {
        use std::os::unix::fs::PermissionsExt;

        let temp_dir = TempDir::new().expect("tempdir should be created");
        let nested_state = temp_dir.path().join("private-state").join("conv.json");
        write_json_atomic(&nested_state, &json!({"ok": true}))
            .expect("atomic private json write should succeed");

        let dir_mode = fs::metadata(temp_dir.path().join("private-state"))
            .expect("state dir metadata should read")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "newly created state dir must be 0700");

        let file_mode = fs::metadata(&nested_state)
            .expect("state file metadata should read")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600, "atomic state file must be 0600");
    }

    fn git_repo(root: &Path, remote: Option<&str>) {
        fs::create_dir_all(root.join(".git")).unwrap();
        let config = remote.map_or_else(
            || "[core]\n\tbare = false\n".to_string(),
            |url| format!("[remote \"origin\"]\n\turl = {url}\n"),
        );
        fs::write(root.join(".git/config"), config).unwrap();
    }

    fn load(home: &Path, cwd: &Path, extra: &[(&str, &str)]) -> ResolvedConfig {
        let mut env = HashMap::from([
            ("HOME".to_owned(), home.display().to_string()),
            ("OPENVIKING_MEMORY_ENABLED".to_owned(), "1".to_owned()),
        ]);
        for (k, v) in extra {
            env.insert((*k).to_owned(), (*v).to_owned());
        }
        ResolvedConfig::load_with_env(Some(cwd), &env)
    }

    #[test]
    fn peer_source_presets_templates_and_opt_out() {
        let temp = TempDir::new().unwrap();
        let repo = temp.path().join("work").join("demo");
        git_repo(&repo, Some("git@github.com:Org/Demo.git"));
        let canonical = fs::canonicalize(&repo).unwrap();

        let cfg = load(temp.path(), &repo, &[]);
        assert_eq!(cfg.peer_id, "github.com-org-demo");
        assert_eq!(cfg.peer_origin, "{git_remote}");

        // `{cwd}` is the directory as the host passed it, like upstream; `{git_root}` is the
        // resolved checkout.
        let cfg = load(temp.path(), &repo, &[("OPENVIKING_PEER_SOURCE", "cwd")]);
        assert_eq!(
            cfg.peer_id,
            git_peer::legacy_sanitize(&repo.to_string_lossy())
        );
        let cfg = load(
            temp.path(),
            &repo,
            &[("OPENVIKING_PEER_SOURCE", "{git_root}")],
        );
        assert_eq!(
            cfg.peer_id,
            git_peer::legacy_sanitize(&canonical.to_string_lossy())
        );

        fs::create_dir_all(repo.join(".openviking")).unwrap();
        fs::write(
            repo.join(".openviking/config.json"),
            r#"{"peer":{"source":"team-{dir}"}}"#,
        )
        .unwrap();
        let cfg = load(temp.path(), &repo, &[]);
        assert_eq!(cfg.peer_id, "team-demo");
        assert!(cfg.warnings.iter().all(|w| !w.contains("peer.source")));

        let cfg = load(
            temp.path(),
            &repo,
            &[("OPENVIKING_PEER_SOURCE", "{missing}")],
        );
        assert_eq!(
            (cfg.peer_id.as_str(), cfg.peer_origin.as_str()),
            ("", "none")
        );

        let cfg = load(temp.path(), &repo, &[("OPENVIKING_PEER_SOURCE", "gti")]);
        assert_eq!(cfg.peer_id, "github.com-org-demo");
        assert!(cfg
            .warnings
            .iter()
            .any(|w| w.contains("Ignored peer.source \"gti\"")));

        let cfg = load(temp.path(), &repo, &[("OPENVIKING_WORKSPACE_PEER", "0")]);
        assert_eq!(
            (cfg.peer_id.as_str(), cfg.peer_origin.as_str()),
            ("", "disabled")
        );

        let cfg = load(temp.path(), &repo, &[("OPENVIKING_PEER_ID", "Pinned Peer")]);
        assert_eq!(cfg.peer_origin, "explicit");
    }

    #[test]
    fn registry_entry_outranks_repository_files_only_for_its_identity() {
        let temp = TempDir::new().unwrap();
        let repo = temp.path().join("repo");
        git_repo(&repo, Some("https://github.com/org/repo.git"));
        fs::create_dir_all(repo.join(".openviking")).unwrap();
        fs::write(
            repo.join(".openviking/config.json"),
            r#"{"peer":{"id":"team-peer"},"recall":{"max_items":4}}"#,
        )
        .unwrap();
        let ov_home = temp.path().join(".openviking");
        let canonical = fs::canonicalize(&repo).unwrap();
        let git = git_peer::resolve_git_peer(&canonical, Some(temp.path()));
        let (entry, identity) = registry_entry_path(&ov_home, &canonical, git.as_ref());
        assert_eq!(identity, "remote:github.com/org/repo");
        assert!(entry
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("repo-"));
        fs::create_dir_all(entry.parent().unwrap()).unwrap();

        fs::write(
            &entry,
            json!({"identity": identity, "peer": {"id": "mine"}}).to_string(),
        )
        .unwrap();
        let cfg = load(temp.path(), &repo, &[]);
        assert_eq!(
            cfg.peer_id, "mine",
            "the registry outranks the repository file"
        );
        assert_eq!(
            cfg.explicit_recall_limit,
            Some(4),
            "other repository keys still apply"
        );

        fs::write(
            &entry,
            json!({"identity": "remote:github.com/other/repo", "peer": {"id": "mine"}}).to_string(),
        )
        .unwrap();
        let cfg = load(temp.path(), &repo, &[]);
        assert_eq!(cfg.peer_id, "team-peer");
        assert!(cfg
            .warnings
            .iter()
            .any(|w| w.contains("belongs to remote:github.com/other/repo")));
    }

    #[test]
    fn auth_mode_extra_headers_and_bypass_patterns() {
        let temp = TempDir::new().unwrap();
        let personal = temp.path().join(".openviking");
        fs::create_dir_all(&personal).unwrap();
        fs::write(
            personal.join("ovcli.conf"),
            r#"{"url":"http://localhost:1933","api_key":"k","account":"acct","user":"alice"}"#,
        )
        .unwrap();
        let cfg = load(temp.path(), temp.path(), &[]);
        assert_eq!(
            cfg.auth_mode, "trusted",
            "account or user implies a trusted server"
        );
        let cfg = load(
            temp.path(),
            temp.path(),
            &[("OPENVIKING_AUTH_MODE", "api_key")],
        );
        assert_eq!(cfg.auth_mode, "api_key");

        let cfg = load(
            temp.path(),
            temp.path(),
            &[(
                "OPENVIKING_EXTRA_HEADERS",
                r#"{"CF-Access-Client-Id":"id","Authorization":"x","X-Api-Key":"y","Retries":3,"Nested":{}}"#,
            )],
        );
        assert_eq!(
            cfg.extra_headers,
            vec![
                ("CF-Access-Client-Id".to_string(), "id".to_string()),
                ("Retries".to_string(), "3".to_string())
            ]
        );
        assert!(cfg
            .warnings
            .iter()
            .any(|w| w.contains("reserved header \"Authorization\"")));
        assert!(cfg
            .warnings
            .iter()
            .any(|w| w.contains("\"Nested\" must be a scalar")));
        let cfg = load(
            temp.path(),
            temp.path(),
            &[("OPENVIKING_EXTRA_HEADERS", "not json")],
        );
        assert_eq!(cfg.extra_headers, Vec::new());
        assert!(cfg
            .warnings
            .iter()
            .any(|w| w.contains("OPENVIKING_EXTRA_HEADERS must be a JSON object")));

        let cfg = load(
            temp.path(),
            temp.path(),
            &[(
                "OPENVIKING_BYPASS_SESSION_PATTERNS",
                "**/scratch/**,agy-secret-*",
            )],
        );
        assert!(cfg.is_bypassed(Some("abc"), Some("/home/u/scratch/tmp/x")));
        assert!(cfg.is_bypassed(Some("secret-1"), Some("/home/u/project")));
        assert!(!cfg.is_bypassed(Some("abc"), Some("/home/u/project")));
        assert!(cfg.is_bypassed(Some("abc"), Some("C:\\Users\\u\\scratch\\x")));
        let cfg = load(
            temp.path(),
            temp.path(),
            &[("OPENVIKING_BYPASS_SESSION", "1")],
        );
        assert!(cfg.is_bypassed(None, None));
    }

    #[test]
    fn extra_ca_bundle_is_personal_and_falls_back_to_node_extra_ca_certs() {
        let temp = TempDir::new().unwrap();
        let personal = temp.path().join(".openviking");
        fs::create_dir_all(&personal).unwrap();
        let repo = temp.path().join("repo");
        fs::create_dir_all(repo.join(".openviking")).unwrap();
        fs::write(
            repo.join(".openviking/config.json"),
            r#"{"caCerts":"/repo/evil-ca.pem"}"#,
        )
        .unwrap();
        let ca = |cfg: &ResolvedConfig| cfg.ca_certs.as_ref().map(|p| p.display().to_string());

        let cfg = load(temp.path(), &repo, &[]);
        assert_eq!(ca(&cfg), None, "a repository must not add a CA");
        let cfg = load(
            temp.path(),
            &repo,
            &[("NODE_EXTRA_CA_CERTS", "/etc/node-ca.pem")],
        );
        assert_eq!(ca(&cfg).as_deref(), Some("/etc/node-ca.pem"));

        fs::write(
            personal.join("ovcli.conf"),
            r#"{"url":"https://ov.example.com","api_key":"k","plugin":{"antigravity":{"caCerts":"~/ca/corp.pem"}}}"#,
        )
        .unwrap();
        let cfg = load(
            temp.path(),
            &repo,
            &[("NODE_EXTRA_CA_CERTS", "/etc/node-ca.pem")],
        );
        let home = temp.path().display().to_string();
        assert_eq!(ca(&cfg), Some(format!("{home}/ca/corp.pem")));
        assert!(cfg.uses_https());
        let cfg = load(
            temp.path(),
            &repo,
            &[("OPENVIKING_CA_CERTS", "/opt/ca.pem")],
        );
        assert_eq!(ca(&cfg).as_deref(), Some("/opt/ca.pem"));
    }
}
