//! Wire protocol types for Antigravity CLI hooks, `OpenViking` REST APIs, and local state.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Common metadata fields sent by `agy` to lifecycle hooks on `stdin`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CommonHookInput {
    #[serde(rename = "conversationId", alias = "session_id", default)]
    pub conversation_id: Option<String>,

    #[serde(rename = "workspacePaths", default)]
    pub workspace_paths: Vec<String>,

    #[serde(rename = "transcriptPath", alias = "transcript_path", default)]
    pub transcript_path: Option<String>,

    #[serde(rename = "lastUserInput", default)]
    pub last_user_input: Option<String>,

    #[serde(default)]
    pub cwd: Option<String>,

    /// The top-level conversation; agy 1.5.22+ runs hooks inside subagents too, where it
    /// differs from `conversationId`.
    #[serde(rename = "rootConversationId", default)]
    pub root_conversation_id: Option<String>,
}

impl CommonHookInput {
    /// Whether this hook runs inside an agy subagent rather than the conversation the user
    /// is typing in.
    #[must_use]
    pub fn is_subagent(&self) -> bool {
        let id = |v: &Option<String>| {
            v.as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        matches!((id(&self.root_conversation_id), id(&self.conversation_id)), (Some(root), Some(own)) if root != own)
    }

    /// Returns the primary workspace path from `workspacePaths[0]`, falling back to `cwd`.
    #[must_use]
    pub fn effective_workspace(&self) -> Option<&str> {
        self.workspace_paths
            .first()
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| self.cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()))
    }
}

/// `stdin` payload for the `PreInvocation` hook.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct PreInvocationInput {
    #[serde(flatten)]
    pub common: CommonHookInput,

    #[serde(rename = "invocationNum", default)]
    pub invocation_num: Option<u64>,
    #[serde(rename = "initialNumSteps", default)]
    pub initial_num_steps: Option<u64>,
}

/// Nested tool invocation descriptor inside `PreToolUse` payloads.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ToolCallPayload {
    #[serde(default)]
    pub name: Option<String>,

    #[serde(default)]
    pub args: Value,
}

/// `stdin` payload for the `PreToolUse` hook.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct PreToolInput {
    #[serde(rename = "toolCall", default)]
    pub tool_call: Option<ToolCallPayload>,

    #[serde(rename = "toolName", alias = "tool_name", default)]
    pub tool_name: Option<String>,

    #[serde(rename = "toolInput", alias = "tool_input", alias = "args", default)]
    pub tool_input: Value,
}

impl PreToolInput {
    /// Returns the resolved tool name from either `toolCall.name` or flat `toolName`.
    #[must_use]
    pub fn effective_tool_name(&self) -> &str {
        if let Some(ref tool_call) = self.tool_call {
            if let Some(ref name) = tool_call.name {
                let trimmed = name.trim();
                if !trimmed.is_empty() {
                    return trimmed;
                }
            }
        }
        self.tool_name.as_deref().map_or("", str::trim)
    }
}

/// `stdin` payload for the `Stop` hook.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct StopInput {
    #[serde(flatten)]
    pub common: CommonHookInput,

    #[serde(rename = "terminationReason", default)]
    pub termination_reason: Option<String>,

    #[serde(rename = "fullyIdle", default)]
    pub fully_idle: Option<bool>,
}

/// Safe Antigravity injection step using `systemMessage`.
///
/// Intentionally omits `systemMessage.metadata`: agy 1.5.16 hides a step that carries
/// `metadata.user_markdown` from the model entirely, even when `systemMessage` is non-empty,
/// and older builds panicked in `proto_utils.go`. `decision` is never emitted on
/// `SessionStart`/`PreInvocation`/`Stop`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemStep {
    #[serde(rename = "systemMessage")]
    pub system_message: SystemMessage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SystemMessage {
    #[serde(rename = "systemMessage")]
    pub text: String,
    /// Only for user-facing notices: `{"user_markdown": ...}` renders inline for the user and
    /// hides the whole step from the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<UserMarkdown>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserMarkdown {
    pub user_markdown: String,
}

/// `stdout` response envelope for `SessionStart` and `PreInvocation` hooks.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InjectOutput {
    #[serde(rename = "injectSteps", skip_serializing_if = "Vec::is_empty")]
    pub inject_steps: Vec<SystemStep>,
}

impl InjectOutput {
    /// Constructs a no-op `{}` hook response.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            inject_steps: Vec::new(),
        }
    }

    /// Constructs an injection response containing a single `systemMessage` step.
    #[must_use]
    pub fn new_system(content: String) -> Self {
        if content.trim().is_empty() {
            Self::empty()
        } else {
            Self {
                inject_steps: vec![SystemStep {
                    system_message: SystemMessage {
                        text: content,
                        metadata: None,
                    },
                }],
            }
        }
    }

    /// A step only the user sees: agy renders `user_markdown` inline and the model gets nothing.
    #[must_use]
    pub fn user_notice(markdown: String) -> Self {
        Self {
            inject_steps: vec![SystemStep {
                system_message: SystemMessage {
                    text: String::new(),
                    metadata: Some(UserMarkdown {
                        user_markdown: markdown,
                    }),
                },
            }],
        }
    }

    /// These steps, then those of `next`.
    #[must_use]
    pub fn followed_by(mut self, next: Self) -> Self {
        self.inject_steps.extend(next.inject_steps);
        self
    }
}

/// Policy decision returned by `PreToolUse`.
///
/// `allow` is deliberately absent: it auto-approves the call and would bypass the user's own
/// permission rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PreToolDecision {
    Deny,
    Ask,
}

/// `stdout` response payload for `PreToolUse`. The agy CLI before 1.5.30 and the desktop app
/// before 2.41.1 deny a call whose reply has no `decision`, so `{}` must never be emitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreToolOutput {
    pub decision: PreToolDecision,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl PreToolOutput {
    /// Hands the call to the user's normal permission flow; no prompt appears unless the
    /// user's mode or rules would have asked anyway. That holds for tools with a file
    /// permission resource. Since agy 1.5.27 a tool without one, such as `search_web`, gets a
    /// prompt, so `hooks.json` sends file tools only.
    #[must_use]
    pub fn ask() -> Self {
        Self {
            decision: PreToolDecision::Ask,
            reason: None,
        }
    }

    /// Blocks tool execution with an explanatory message.
    #[must_use]
    pub fn deny(reason: &str) -> Self {
        Self {
            decision: PreToolDecision::Deny,
            reason: Some(reason.to_string()),
        }
    }
}

// ── OpenViking HTTP REST Wire Types ────────────────────────────────────────

/// Error payload inside an `OpenViking` JSON response envelope.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct OvApiError {
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub message: Option<String>,
    /// `details.retryable: true` marks a conflict (HTTP 409) worth sending again later.
    #[serde(default)]
    pub details: Option<Value>,
}

impl OvApiError {
    /// Whether the server marked this error `details.retryable`.
    #[must_use]
    pub fn retryable(&self) -> bool {
        self.details
            .as_ref()
            .and_then(|d| d.get("retryable"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }
}

/// Standard `OpenViking` HTTP JSON response wrapper.
#[derive(Debug, Clone, Deserialize)]
pub struct OvEnvelope<T> {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub result: Option<T>,
    #[serde(default)]
    pub error: Option<OvApiError>,
}

/// Response body from `GET /health`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct OvHealthResponse {
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub healthy: Option<bool>,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub auth_mode: Option<String>,
    #[serde(default)]
    pub account_id: Option<String>,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
}

/// Result payload from `GET /api/v1/system/status`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct OvSystemStatusResult {
    #[serde(default)]
    pub user: Option<String>,
}

/// Directory or file entry returned by `GET /api/v1/fs/ls` and `GET /api/v1/fs/tree`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct OvFsEntry {
    #[serde(default, rename = "isDir")]
    pub is_dir: bool,
    #[serde(default)]
    pub rel_path: Option<String>,
    /// When it was last written, as `2026-12-22T08:55:34Z`.
    #[serde(default, rename = "modTime")]
    pub mod_time: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub uri: Option<String>,
    #[serde(rename = "abstract", default)]
    pub abstract_text: Option<String>,
    #[serde(default)]
    pub access: Option<String>,
}

/// Request body for `POST /api/v1/search/search` (`mode: "context"`).
#[derive(Debug, Clone, Serialize)]
pub struct OvContextSearchRequest {
    pub query: String,
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dedup_turns: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quotas: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub purpose: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rewrite: Option<Value>,
    /// Bullets the server's digest may write; sent only with a rewrite, when configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rewrite_max_bullets: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score_threshold: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_scope: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exclude_uris: Vec<String>,
    /// `off` skips the server's query-expansion step, which a short hook budget cannot wait for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query_expansion: Option<String>,
    /// Event memories keep their full score this long after their last update (`30d`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub events_time_decay_protection: Option<String>,
}

/// Fallback request body for `POST /api/v1/search/find` on legacy servers.
#[derive(Debug, Clone, Serialize)]
pub struct OvFindRequest {
    pub query: String,
    pub target_uri: String,
    pub limit: usize,
    pub score_threshold: f64,
}

/// Request body for `POST /api/v1/rules/search`. The server's model forbids other fields, takes
/// 1 to 64,000 characters of context and a threshold from 0 to 1 (`0.65` when left out).
#[derive(Debug, Clone, Serialize)]
pub struct OvRuleSearchRequest {
    pub task_context: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_probability_threshold: Option<f64>,
}

/// Context entry returned in `mode: "context"` search responses.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct OvContextEntry {
    #[serde(default)]
    pub uri: String,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(rename = "abstract", default)]
    pub abstract_text: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    /// The deprecated `/recall` preset names the category `type`.
    #[serde(default, rename = "type")]
    pub kind: Option<String>,
    /// The deprecated `/recall` preset may carry a `summary` in place of `text`.
    #[serde(default)]
    pub summary: Option<String>,
    /// This and the two below only describe the hit, so another type than expected in one of
    /// them must not cost the reply.
    #[serde(default)]
    pub score: Option<Value>,
    #[serde(default)]
    pub origin: Option<Value>,
    #[serde(default)]
    pub detail: Option<Value>,
}

/// Body of the `POST /api/v1/search/recall` preset, sent only to a server that does not know the
/// context search or a field of it. Its request model forbids extra fields. Gone since 0.6.0.
#[derive(Debug, Clone, Serialize)]
pub struct OvLegacyRecallRequest {
    pub query: String,
    pub quotas: Value,
    pub max_chars: usize,
    pub min_score: f64,
    pub render: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_scope: Option<String>,
}

/// Ranked hit item returned in `mode: "list"` or `find` responses.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct OvMatchedItem {
    #[serde(default)]
    pub uri: String,
    #[serde(default)]
    pub context_type: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(rename = "abstract", default)]
    pub abstract_text: Option<String>,
    #[serde(default)]
    pub overview: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    /// Relevance as the server ranked it; hits from several buckets are merged by it.
    #[serde(default)]
    pub score: Option<f64>,
}

/// Unified search result supporting both `mode: "context"` and `mode: "list"` payloads.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct OvSearchResult {
    #[serde(default)]
    pub rendered: Option<String>,
    #[serde(default)]
    pub digest: Option<String>,
    #[serde(default)]
    pub entries: Vec<OvContextEntry>,
    /// How the context was put together; the keys depend on the server's version.
    #[serde(default)]
    pub stats: Option<Value>,
    #[serde(default)]
    pub memories: Vec<OvMatchedItem>,
    #[serde(default)]
    pub resources: Vec<OvMatchedItem>,
    #[serde(default)]
    pub skills: Vec<OvMatchedItem>,
}

/// Single message part in `OpenViking` session message payloads.
///
/// Tool parts carry one finished call: `tool_input` from the agy step's `tool_calls`
/// entry and `tool_output` from the `GENERIC` step that answered it, matching the
/// combined `{"type": "tool", ..., "tool_status": "completed", "tool_output": ...}`
/// form in the sessions API.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum OvMessagePart {
    Text {
        text: String,
    },
    Tool {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_id: Option<String>,
        tool_name: String,
        /// `completed` or `error`.
        tool_status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_input: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_output: Option<String>,
    },
}

impl OvMessagePart {
    /// Creates a `{"type": "text", "text": ...}` message part.
    #[must_use]
    pub fn new_text(content: String) -> Self {
        Self::Text { text: content }
    }

    /// Serialized size used to estimate uncommitted tokens when the server has no meta.
    #[must_use]
    pub fn approx_bytes(&self) -> usize {
        match self {
            Self::Text { text } => text.len(),
            Self::Tool {
                tool_name,
                tool_input,
                tool_output,
                ..
            } => {
                tool_name.len()
                    + tool_input.as_ref().map_or(0, |v| v.to_string().len())
                    + tool_output.as_ref().map_or(0, String::len)
            }
        }
    }
}

/// Request body for `POST /api/v1/sessions/{session_id}/messages`, and one element of
/// `messages` in `POST /api/v1/sessions/{session_id}/messages/batch`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OvAddMessageRequest {
    pub role: String,
    pub parts: Vec<OvMessagePart>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub peer_id: Option<String>,
    /// The agy step the message came from, so the server can tell one turn's messages apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    /// When agy wrote that step; a turn captured late keeps its own time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
}

/// Request body for `POST /api/v1/sessions/{session_id}/messages/batch` (at most 100).
#[derive(Debug, Clone, Serialize)]
pub struct OvBatchAddMessagesRequest<'a> {
    pub messages: &'a [OvAddMessageRequest],
}

/// `result` of `GET /api/v1/skills`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct OvSkillList {
    #[serde(default)]
    pub skills: Vec<OvSkillItem>,
}

/// One skill package from `GET /api/v1/skills`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct OvSkillItem {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub uri: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

/// Session metadata from `GET /api/v1/sessions/{session_id}`; only what the commit policy and the
/// commands about a conversation read.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct OvSessionMeta {
    #[serde(default)]
    pub pending_tokens: Option<u64>,
    /// Every message the session got; absent for a session older than the counter.
    #[serde(default)]
    pub total_message_count: Option<usize>,
    #[serde(default)]
    pub commit_count: Option<usize>,
}

/// The `memory_diff.json` a commit leaves in its archive: what the extraction did to memories.
#[derive(Debug, Clone, Deserialize)]
pub struct OvMemoryDiff {
    pub operations: OvMemoryOperations,
}

/// The changes of one commit. A commit in several batches lists each batch's in turn.
#[derive(Debug, Clone, Deserialize)]
pub struct OvMemoryOperations {
    pub adds: Vec<OvMemoryChange>,
    pub updates: Vec<OvMemoryChange>,
    pub deletes: Vec<OvMemoryChange>,
}

/// One memory in a commit's record. A text the server could not tell is empty.
#[derive(Debug, Clone, Deserialize)]
pub struct OvMemoryChange {
    pub uri: String,
    /// What an update replaced.
    #[serde(default)]
    pub before: String,
    /// What an add or an update left.
    #[serde(default)]
    pub after: String,
    /// What a delete removed.
    #[serde(default)]
    pub deleted_content: Option<String>,
}

/// The `.failed.json` a commit leaves in its archive when its extraction failed.
#[derive(Debug, Clone, Deserialize)]
pub struct OvExtractionFailure {
    #[serde(default)]
    pub error: Option<String>,
}

/// The `.meta.json` of an archive; only what a retry needs.
#[derive(Debug, Clone, Deserialize)]
pub struct OvArchiveMeta {
    #[serde(default)]
    pub phase1: Option<OvArchivePhase1>,
}

/// What the server noted when it archived the messages of a commit.
#[derive(Debug, Clone, Deserialize)]
pub struct OvArchivePhase1 {
    /// The SHA-256 of `messages.jsonl`; absent in archives of older servers.
    #[serde(default)]
    pub messages_sha256: Option<String>,
}

/// Body of `POST /api/v1/sessions/{session_id}/archives/{archive_id}/retry`. The two `allow_…`
/// flags of the request model are for archives somebody has looked at, and are never sent.
#[derive(Debug, Clone, Serialize)]
pub struct OvArchiveRetryRequest<'a> {
    /// The server refuses the retry when the archive has other messages by now.
    pub expected_messages_sha256: &'a str,
}

/// Its reply.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct OvArchiveRetry {
    /// `accepted` or `skipped`.
    #[serde(default)]
    pub status: String,
    /// Why it was skipped: `already_covered`, `archive_owned` or `session_busy`.
    #[serde(default)]
    pub reason: Option<String>,
    #[serde(default)]
    pub task_id: Option<String>,
}

/// A background task of the server from `GET /api/v1/tasks/{task_id}`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct OvTask {
    /// `pending`, `running`, `cancelling`, `completed`, `failed` or `cancelled`.
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub error: Option<String>,
}

/// The JSON in the comment `MEMORY_FIELDS` that ends a stored memory; only what tells who wrote
/// it.
#[derive(Debug, Clone, Deserialize)]
pub struct OvMemoryFields {
    /// 1 for a new memory, and one more with every write since.
    pub version: usize,
    /// The commits one write was for when there were several. They can be those of different
    /// conversations.
    #[serde(default)]
    pub source_extraction_ids: Vec<String>,
}

/// The server-side commit rule a session carries (`auto_commit_policy`): the server checks the
/// thresholds after every message write, and the idle timeout where its idle scheduler runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OvAutoCommitPolicy {
    pub pending_token_threshold: u64,
    pub message_count_threshold: u64,
    pub idle_timeout_seconds: u64,
    pub keep_recent_count: u64,
    pub min_commit_interval_seconds: u64,
}

/// Request body for `PATCH /api/v1/sessions/{session_id}/config`.
#[derive(Debug, Clone, Serialize)]
pub struct OvSessionConfigRequest {
    pub auto_commit_policy: OvAutoCommitPolicy,
    /// Left out for a session that has no event tags and had none before.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_extraction_config: Option<OvMemoryExtractionConfig>,
}

/// How the server extracts memories from a session.
#[derive(Debug, Clone, Serialize)]
pub struct OvMemoryExtractionConfig {
    pub events: OvEventExtractionConfig,
}

/// Tags for the event memories of a session; an empty list clears the ones it has.
#[derive(Debug, Clone, Serialize)]
pub struct OvEventExtractionConfig {
    pub tags: Vec<String>,
}

/// Request body for `POST /api/v1/sessions`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OvCreateSessionRequest {
    pub session_id: String,
}

/// Request body for `POST /api/v1/sessions/{session_id}/commit`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OvCommitRequest {
    pub keep_recent_count: usize,
    /// Also write a summary into the archive, which costs the server one more model call.
    /// Servers before 0.5.0 write it in any case and ignore the field.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub enable_working_memory: bool,
}

// ── Persistent State & Diagnostic Snapshots ────────────────────────────────

/// Per-conversation cursor and deduplication state stored under `${STATE_DIR}/state/`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationState {
    pub conversation_id: String,
    pub ov_session_id: String,
    #[serde(default)]
    pub last_recall_hash: Option<String>,
    #[serde(default)]
    pub last_recall_at_ms: Option<u64>,
    #[serde(default)]
    pub last_byte_offset: u64,
    #[serde(default)]
    pub transcript_full: Option<bool>,
    #[serde(default)]
    pub uncommitted_turns: usize,
    #[serde(default)]
    pub total_captured_turns: usize,
    #[serde(default)]
    pub peer_id: Option<String>,
    /// Serialized bytes sent since the last commit; the token estimate when the server
    /// reports no `pending_tokens`.
    #[serde(default)]
    pub uncommitted_bytes: usize,
    /// Transcript and workspace the conversation was captured from, so a later sweep can
    /// catch up its tail and commit it with the identity it started with.
    #[serde(default)]
    pub transcript_path: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub updated_at_ms: Option<u64>,
    /// Step index of the newest compaction `CHECKPOINT` already answered with a re-injection.
    #[serde(default)]
    pub last_checkpoint_step: Option<u64>,
    /// Turn whose recall injected `recalled_uris`, for the per-answer source summary.
    #[serde(default)]
    pub recall_turn: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recalled_uris: Vec<String>,
    /// How this conversation's last recall ended, for the status line. `last-recall.json` holds
    /// the last one of any conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_recall: Option<RecallEnd>,
    /// Turn whose source summary was already shown.
    #[serde(default)]
    pub usage_reported_turn: Option<u64>,
    /// The auto-commit policy the server accepted for this session, as JSON. The worker decides
    /// when it goes out again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_policy: Option<String>,
    /// The server has no session config endpoint (older than 0.4.14): the worker commits at
    /// the token threshold itself.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub commit_policy_unsupported: bool,
    /// Set for an agy subagent conversation: the conversation it belongs to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_conversation_id: Option<String>,
    /// Why this conversation must not be captured; `None` for one that is. The worker and the
    /// sweep send and commit nothing of it, a queue replay drops what it had queued, and its
    /// recall names no session.
    /// Whoever sets this holds the conversation's lock and its recall lock, so that no worker is
    /// halfway through sending its turns and no search is about to name its session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_off: Option<String>,
    /// The user marked the latest message as private (`privateMarker`): nothing is recalled in
    /// its turn, and a subagent that works in it is not captured.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub private_turn: bool,
    /// Where the messages stand that the `PreInvocation` hook saw as private, in step order: the
    /// step of the message, or the last step before the model call when the transcript did not
    /// have the message yet. The hook reads the whole message, while the transcript may have
    /// lost the marker with the end of a long one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub private_step: Vec<u64>,
    /// `last_byte_offset` stands inside a private turn, so what follows up to the next user
    /// message is not captured either.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cursor_in_private_turn: bool,
    /// The event tags the server accepted for this session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub event_tags: Vec<String>,
    /// Signatures of the command failures searched for with `recallOnError`, at most five.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub error_searches: Vec<String>,
    /// The summary that the commit of the last compaction asked for (`resumeArchiveInject`),
    /// until a model call gets it or it is given up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_summary: Option<PendingSummary>,
    /// Hashes of the names of the skills searched for with `skillExperience`, at most five.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skill_searches: Vec<String>,
    /// When the server last accepted the commit policy and the event tags of this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_config_ms: Option<u64>,
    /// Which server that was, and for whom: the scope of its offline queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_config_scope: Option<String>,
}

impl ConversationState {
    /// Creates an initial state record for `conversation_id`.
    #[must_use]
    pub fn new(conversation_id: &str) -> Self {
        Self {
            conversation_id: conversation_id.to_string(),
            ov_session_id: format!("agy-{conversation_id}"),
            ..Self::default()
        }
    }
}

/// A summary that the server writes in the background.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PendingSummary {
    /// The archive that will have it.
    pub archive_uri: String,
    /// When the server accepted the commit that asked for it.
    pub requested_at_ms: u64,
    /// When a hook last looked for it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_look_ms: Option<u64>,
}

/// How the recall for a message ended and how long it took.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RecallEnd {
    /// `injected`, `no_relevant` or `failed`.
    pub outcome: String,
    pub latency_ms: u64,
    /// The sources it named. `recalled_uris` also gets those found after a failed command.
    pub memories: usize,
}

/// Outcome of the latest recall attempt, written to `<plugin data>/last-recall.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LastRecallSnapshot {
    pub timestamp_ms: u64,
    pub conversation_id: String,
    pub ov_session_id: String,
    pub peer_id: String,
    /// `injected`, `no_relevant` or `failed`.
    #[serde(default)]
    pub outcome: String,
    #[serde(default)]
    pub latency_ms: u64,
    #[serde(default)]
    pub query_chars: usize,
    pub injected_chars: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The server path that answered: `context`, `recall` (the deprecated preset) or `find`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
    /// The deadline recall had for this query, after the hook budget capped it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
    /// When recall last ran out of the most time it can have for its query. Kept until the
    /// server answers one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timed_out_at_ms: Option<u64>,
}

impl LastRecallSnapshot {
    /// What the conversation's own state keeps of it.
    #[must_use]
    pub fn end(&self) -> RecallEnd {
        RecallEnd {
            outcome: self.outcome.clone(),
            latency_ms: self.latency_ms,
            memories: 0,
        }
    }
}

/// Outcome of the latest capture pass, written to `<plugin data>/last-capture.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LastCaptureSnapshot {
    pub timestamp_ms: u64,
    pub conversation_id: String,
    pub ov_session_id: String,
    #[serde(default)]
    pub finalize: bool,
    pub turns_captured: usize,
    /// Waiting in the offline queue after a retryable failure.
    pub turns_queued: usize,
    /// Refused for good (such as 400, 404 or 422); these turns are not sent again.
    pub turns_failed: usize,
    #[serde(default)]
    pub batches: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_tokens: Option<u64>,
    pub commit_threshold: u64,
    /// `committed`, `queued`, `failed`, `skipped` (the server had already committed, or has
    /// deleted the session), or `pending`: the server commits by the session's policy.
    pub commit: String,
    /// The session's auto-commit policy: `set`, `kept`, `unsupported` (an older server; the
    /// worker commits at the threshold itself) or `failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_policy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Offline queue of one identity scope inside a data directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WalScopeReport {
    pub scope: String,
    pub current_identity: bool,
    pub entries: usize,
    pub bytes: u64,
    pub oldest_created_at_ms: Option<u64>,
}

/// A plugin data directory found by `doctor`. agy keeps one per product
/// (`~/.gemini/<product>/plugin_data/<plugin>`); runs outside agy use `~/.openviking/agy-plugin`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DataDirReport {
    pub path: String,
    pub active: bool,
    /// The agy product it belongs to: `cli`, `desktop` or `ide`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    pub conversations: usize,
    pub last_activity_ms: Option<u64>,
    pub wal_scopes: Vec<WalScopeReport>,
    pub legacy_wal_entries: usize,
    pub last_recall: Option<LastRecallSnapshot>,
    #[serde(default)]
    pub last_capture: Option<LastCaptureSnapshot>,
}

/// What the server made of the commits of the last days, in the report of `doctor`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractionReport {
    /// How many days it looks back.
    pub days: u64,
    /// The conversations that were active in these days.
    pub conversations: usize,
    /// How many of them could be looked at, at most the 50 most recent. The numbers below are
    /// about these.
    pub conversations_checked: usize,
    pub extracted: usize,
    pub failed: usize,
    pub running: usize,
    /// Why the newest of the failed commits failed, the most frequent reason first.
    pub reasons: Vec<ExtractionReason>,
    pub last_extracted_ms: Option<u64>,
    /// When the first commit failed since the last one that worked; `None` when the newest worked.
    pub failing_since_ms: Option<u64>,
}

/// One kind of failure.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractionReason {
    pub reason: String,
    pub commits: usize,
    /// For the reason `other`, the start of the newest error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub example: Option<String>,
}

/// Severity of one `doctor` finding; any `fail` makes the human report exit 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DoctorLevel {
    Ok,
    Info,
    Warn,
    Fail,
}

/// One `doctor` finding, with what to do about it when it is a problem.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorFinding {
    pub level: DoctorLevel,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

/// A titled group of findings (install, configuration, server, activity).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorSection {
    pub title: String,
    pub findings: Vec<DoctorFinding>,
}

/// Where this installation stands with updates, in `status` and `doctor`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateReport {
    /// `off`, `notify` or `auto`.
    pub mode: String,
    /// `newest`, `available`, `failed` (installing the newer version did), `unusable` (it has
    /// nothing for this installation), `check_failed`, `unknown` before the first check,
    /// `not_checked` for an installation that is never checked, or `off`.
    pub standing: String,
    /// The newest release, as of `checked_at_ms`.
    pub latest: Option<String>,
    pub checked_at_ms: Option<u64>,
    /// The same in words.
    pub summary: String,
}

/// Diagnostic report emitted by `ov-agy doctor [--json]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub plugin_version: String,
    pub enabled: bool,
    pub enabled_reason: String,
    pub credential_source: String,
    pub base_url: String,
    pub mcp_url: String,
    pub api_key_masked: String,
    pub has_api_key: bool,
    pub root_key_warning: Option<String>,
    pub account: Option<String>,
    pub user: Option<String>,
    pub peer_id: Option<String>,
    pub peer_source: Option<String>,
    pub git_is_worktree: bool,
    pub cli_config_path: Option<String>,
    pub ov_config_path: Option<String>,
    pub workspace_config_paths: Vec<String>,
    pub state_dir: String,
    pub pending_wal_entries: usize,
    pub pending_wal_bytes: u64,
    pub data_dirs: Vec<DataDirReport>,
    /// The deadline that a short prompt has now.
    pub recall_timeout_ms: u64,
    /// The deadline a long prompt gets (`recallLongTimeoutMs`).
    #[serde(default)]
    pub recall_long_timeout_ms: u64,
    /// `recallContextTimeoutMs`: one deadline for every prompt, when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recall_context_timeout_ms: Option<u64>,
    /// The deadline that applies now, in words, e.g. `3800–15000 ms by prompt length`.
    #[serde(default)]
    pub recall_deadline: String,
    pub recall_query_expansion: Option<String>,
    /// Whether captured text loses credentials before it is queued or sent.
    #[serde(default)]
    pub redact_secrets: bool,
    /// What keeps a user message and its turn out of `OpenViking`; `None` when switched off.
    #[serde(default)]
    pub private_marker: Option<String>,
    /// The tags captured sessions get, with `{branch}` resolved for this directory.
    #[serde(default)]
    pub event_tags: Vec<String>,
    /// Whether a failed command starts a search of its own.
    #[serde(default)]
    pub recall_on_error: bool,
    /// Whether the startup block lists documents and repositories.
    #[serde(default)]
    pub resource_index: bool,
    /// Whether a skill that the model opens starts a search of its own.
    #[serde(default)]
    pub skill_experience: bool,
    pub commit_token_threshold: u64,
    pub capture_tool_calls: bool,
    pub idle_sweep: bool,
    pub health_ok: Option<bool>,
    pub health_latency_ms: Option<u128>,
    pub server_version: Option<String>,
    pub server_auth_mode: Option<String>,
    pub mcp_handshake_ok: Option<bool>,
    pub mcp_status_code: Option<u16>,
    pub mcp_session_id_present: Option<bool>,
    pub mcp_tool_count: Option<usize>,
    /// The identity the server resolved for the key (`/health`): account, user and role.
    pub server_account: Option<String>,
    pub server_user: Option<String>,
    pub server_role: Option<String>,
    /// `/ready`: `None` when the server has no readiness endpoint or was not probed.
    pub server_ready: Option<bool>,
    /// What came of the recent commits; `None` when that was not checked.
    #[serde(default)]
    pub extraction: Option<ExtractionReport>,
    /// Version in the installed plugin manifest, when an installation was found.
    pub installed_plugin_version: Option<String>,
    pub installed_plugin_path: Option<String>,
    #[serde(default)]
    pub updates: UpdateReport,
    /// No finding is a failure.
    pub ok: bool,
    pub sections: Vec<DoctorSection>,
    pub warnings: Vec<String>,
}
