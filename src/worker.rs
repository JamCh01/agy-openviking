//! Detached background worker for turn capture, anti-poisoning sanitization, and WAL replay.

use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::Result;
use serde_json::json;

use crate::cli::WorkerArgs;
use crate::client::OvClient;
use crate::config::{self, ResolvedConfig};
use crate::hooks::transcript::{self, TranscriptDelta};
use crate::redact::{self, Redactor};
use crate::wal::{WalEntry, WalOp, WalStore};
use crate::wire::{
    ConversationState, LastCaptureSnapshot, OvAddMessageRequest, OvAutoCommitPolicy,
    OvEventExtractionConfig, OvMemoryExtractionConfig, OvMessagePart, OvSessionConfigRequest,
    PendingSummary,
};

/// A worker runs detached from the hook, so it can wait for an earlier worker of the same
/// conversation instead of skipping the final turn.
const CONVERSATION_LOCK_WAIT: Duration = Duration::from_secs(60);

/// Server limit for `POST /api/v1/sessions/{id}/messages/batch`.
const BATCH_LIMIT: usize = 100;

/// The commit policy and the event tags of a session go out again with the first messages that are
/// delivered this long after the server accepted them. `OpenViking` 0.6.0 has a task that deletes
/// sessions without activity for some days (`directory_expire`), and the next message creates such
/// a session without them. One day is the least it takes, and accepting them counts as activity,
/// so the task cannot delete the session any sooner.
const RESEND_CONFIG_AFTER_MS: u64 = 24 * 60 * 60 * 1000;

/// Executes a single locked capture + WAL replay pass for `args.conversation_id`.
pub async fn run(args: WorkerArgs) -> Result<()> {
    let cfg = ResolvedConfig::load(args.cwd.as_deref());
    capture(cfg, args).await.map(drop)
}

/// The same with a configuration that is already loaded. Returns what was sent, `None` when there
/// was nothing to do.
pub async fn capture(
    mut cfg: ResolvedConfig,
    args: WorkerArgs,
) -> Result<Option<LastCaptureSnapshot>> {
    if !cfg.enabled || !cfg.auto_capture {
        cfg.log_debug(
            "worker",
            "disabled",
            json!({ "enabled": cfg.enabled, "autoCapture": cfg.auto_capture }),
        );
        return Ok(None);
    }

    let lock_path = cfg.lock_file_path(&args.conversation_id);
    // The sweep never waits: a held lock means a Stop worker owns the conversation right now,
    // and the next sweep comes back to it. A compaction commit waits for that worker instead;
    // skipping would leave the compacted turns uncommitted until the conversation goes idle.
    let lock = if args.from_sweep {
        config::try_acquire_exclusive_lock(&lock_path)
            .ok()
            .flatten()
    } else {
        config::acquire_exclusive_lock(&lock_path, CONVERSATION_LOCK_WAIT).ok()
    };
    let Some(conversation_lock) = lock else {
        cfg.log_debug(
            "worker",
            "lock_busy",
            json!({ "conversation_id": args.conversation_id, "finalize": args.finalize }),
        );
        return Ok(None);
    };

    let initial_state = config::load_conversation_state(&cfg, &args.conversation_id);
    // A conversation keeps the peer it started with, so its messages, request headers and
    // offline queue stay together even if the workspace configuration changes later.
    if let Some(pinned) = initial_state.peer_id.as_ref().filter(|p| !p.is_empty()) {
        cfg.peer_id.clone_from(pinned);
    }

    let client = OvClient::try_new(cfg.clone())?;
    let wal = WalStore::new(&cfg);

    // 1. Replay pending offline WAL entries before appending new deltas.
    let mut offline = match wal.replay(&client).await {
        Ok(report) => {
            if report.replayed > 0 || report.remaining > 0 {
                cfg.log_debug(
                    "worker",
                    "wal_replay",
                    json!({
                        "replayed": report.replayed,
                        "remaining": report.remaining,
                        "dropped": report.dropped,
                    }),
                );
            }
            report.remaining > 0
        }
        Err(err) => {
            cfg.log_debug(
                "worker",
                "wal_replay_error",
                json!({ "error": err.to_string() }),
            );
            true
        }
    };

    let mut capture_off = initial_state.capture_off.clone();
    if capture_off.is_none() {
        capture_off = root_capture_off(&cfg, &args, &initial_state)?;
        if let Some(reason) = &capture_off {
            drop(conversation_lock);
            let id = &args.conversation_id;
            config::mark_capture_off(&cfg, id, reason, CONVERSATION_LOCK_WAIT)?;
        }
    }
    if let Some(reason) = capture_off {
        cfg.log_debug(
            "worker",
            "capture_off",
            json!({ "conversation_id": args.conversation_id, "reason": reason }),
        );
        return Ok(None);
    }

    // 2. Read the finished turns past the cursor.
    let transcript_path = args
        .transcript_path
        .clone()
        .or_else(|| initial_state.transcript_path.as_ref().map(PathBuf::from));
    let mut cursor = Cursor::of(&initial_state);
    let mut earlier = Vec::new();
    let mut turns = Vec::new();
    if let Some(path) = transcript_path.as_deref() {
        let flush_after_ms = args.finalize.then_some(cfg.idle_commit_ms);
        if let Some((mut delta, full)) = read_delta(path, &initial_state, flush_after_ms)? {
            // Read again, because the hook may have seen a message while the queue was replayed.
            let steps = config::load_conversation_state(&cfg, &args.conversation_id).private_step;
            let marker = cfg.private_marker.as_deref();
            cursor = Cursor {
                offset: delta.new_byte_offset,
                full: Some(full),
                in_private_turn: mark_private(&mut delta, cursor.in_private_turn, marker, &steps),
            };
            if cfg.redact_secrets {
                let root = args.root_conversation_id.as_deref();
                let root = root.or(initial_state.root_conversation_id.as_deref());
                earlier = said_before(path, delta.start_offset, &args.conversation_id, root);
            }
            turns = delta.turns;
        }
    }

    // 3. Private turns, anti-poisoning sanitization, `captureFilters`, tool parts and the
    //    capture mode.
    let peer_opt = (!cfg.peer_id.trim().is_empty()).then(|| cfg.peer_id.clone());
    let payloads = build_payloads(&cfg, &earlier, &turns, peer_opt.as_ref());

    let ov_session_id = format!("agy-{}", args.conversation_id);
    let mut uncommitted = initial_state.uncommitted_turns;
    let mut uncommitted_bytes = initial_state.uncommitted_bytes;

    if payloads.is_empty() && !(args.finalize && uncommitted > 0) {
        if cursor != Cursor::of(&initial_state) || !args.finalize {
            save_state(
                &cfg,
                &args,
                transcript_path.as_deref(),
                peer_opt.as_ref(),
                |state| cursor.store(state),
            )?;
        }
        return Ok(None);
    }

    // 4. Send, queueing whatever cannot be delivered now.
    let mut wal_batch: Vec<WalEntry> = Vec::new();
    let sent = if offline {
        SendReport::default()
    } else {
        send_messages(&client, &cfg, &ov_session_id, &payloads, &mut offline).await
    };
    if offline {
        let unsent = &payloads[sent.processed..];
        wal_batch.extend(
            unsent
                .iter()
                .map(|payload| WalEntry::add_message(&ov_session_id, payload)),
        );
        uncommitted_bytes += unsent.iter().map(payload_bytes).sum::<usize>();
    }
    uncommitted += sent.delivered + wal_batch.len();
    uncommitted_bytes += sent.delivered_bytes;

    // 5. Between boundaries the server commits by the session's auto-commit policy, set once
    //    the session exists. A compaction or the sweep (`finalize`) commits here. The event
    //    tags go out with the policy.
    let policy = commit_policy(&cfg);
    let policy_key = serde_json::to_string(&policy).unwrap_or_default();
    let mut policy_outcome = None;
    let mut policy_unsupported = initial_state.commit_policy_unsupported;
    let mut policy_stored = initial_state.commit_policy.clone();
    let mut tags_stored = initial_state.event_tags.clone();
    let mut accepted_ms = initial_state.session_config_ms;
    let mut accepted_by = initial_state.session_config_scope.clone();
    // This server has had the session, with this user, and accepted its settings.
    let known_here = accepted_by.as_deref() == Some(wal.scope());
    let session_exists = sent.delivered > 0 || initial_state.total_captured_turns > 0;
    if !offline && session_exists && !policy_unsupported {
        let now = config::now_epoch_ms();
        let unchanged =
            policy_stored.as_deref() == Some(policy_key.as_str()) && tags_stored == cfg.event_tags;
        // Without a delivery nothing proves that the session is there to take them.
        let outdated = sent.delivered > 0
            && (!known_here
                || accepted_ms.is_none_or(|at| now.saturating_sub(at) > RESEND_CONFIG_AFTER_MS));
        if unchanged && !outdated {
            policy_outcome = Some("kept");
        } else {
            let session_config = OvSessionConfigRequest {
                auto_commit_policy: policy,
                memory_extraction_config: event_tag_config(&tags_stored, &cfg.event_tags),
            };
            match client
                .set_session_config(&ov_session_id, &session_config)
                .await
            {
                Ok(true) => {
                    policy_stored = Some(policy_key.clone());
                    tags_stored.clone_from(&cfg.event_tags);
                    accepted_ms = Some(now);
                    accepted_by = Some(wal.scope().to_string());
                    policy_outcome = Some("set");
                }
                Ok(false) => {
                    policy_unsupported = true;
                    policy_outcome = Some("unsupported");
                }
                Err(err) => {
                    cfg.log_debug(
                        "worker",
                        "commit_policy_error",
                        json!({ "error": err.to_string() }),
                    );
                    policy_outcome = Some("failed");
                }
            }
        }
    } else if policy_unsupported {
        policy_outcome = Some("unsupported");
    }

    let mut commit = "pending";
    let mut archive = None;
    let mut pending_tokens = None;
    if uncommitted > 0 {
        let due = if args.finalize {
            true
        } else if policy_unsupported || policy_outcome == Some("failed") {
            // An older server holds no policy, so the worker applies the thresholds itself.
            if cfg.commit_every_turns.is_some_and(|n| uncommitted >= n) {
                true
            } else {
                let pending = pending_tokens_estimate(
                    &client,
                    &cfg,
                    &ov_session_id,
                    offline,
                    uncommitted_bytes,
                )
                .await;
                pending_tokens = Some(pending);
                pending >= cfg.commit_token_threshold
            }
        } else {
            false
        };
        if due && args.finalize && sent.delivered == 0 && wal_batch.is_empty() && !offline {
            // Nothing new went out: the server's threshold or idle commit may have taken it, or
            // the server has deleted the session. One that never had it says nothing with a 404.
            let nothing_left = match client.session_meta(&ov_session_id).await {
                Ok(meta) => meta.pending_tokens == Some(0),
                Err(err) => known_here && err.is_not_found(),
            };
            if nothing_left {
                commit = "skipped";
                uncommitted = 0;
                uncommitted_bytes = 0;
            }
        }
        if due && commit == "pending" {
            (commit, archive) = commit_or_queue(
                &client,
                &cfg,
                &ov_session_id,
                args.with_summary,
                &mut offline,
                &mut wal_batch,
            )
            .await;
            if commit != "failed" {
                uncommitted = 0;
                uncommitted_bytes = 0;
            }
        }
    }

    // 6. Sync unsent operations to the WAL BEFORE advancing `last_byte_offset`.
    if !wal_batch.is_empty() {
        wal.append(&wal_batch)?;
    }
    let queued_msgs = wal_batch
        .iter()
        .filter(|entry| entry.op == WalOp::AddMessage)
        .count();

    save_state(
        &cfg,
        &args,
        transcript_path.as_deref(),
        peer_opt.as_ref(),
        |state| {
            cursor.store(state);
            state.uncommitted_turns = uncommitted;
            state.uncommitted_bytes = uncommitted_bytes;
            state.total_captured_turns += sent.delivered + queued_msgs;
            state.commit_policy.clone_from(&policy_stored);
            state.commit_policy_unsupported = policy_unsupported;
            state.event_tags.clone_from(&tags_stored);
            state.session_config_ms = accepted_ms;
            state.session_config_scope.clone_from(&accepted_by);
            if args.with_summary {
                state.pending_summary = archive.map(|archive_uri| PendingSummary {
                    archive_uri,
                    requested_at_ms: config::now_epoch_ms(),
                    last_look_ms: None,
                });
            }
        },
    )?;

    let snapshot = LastCaptureSnapshot {
        timestamp_ms: config::now_epoch_ms(),
        conversation_id: args.conversation_id.clone(),
        ov_session_id: ov_session_id.clone(),
        finalize: args.finalize,
        turns_captured: sent.delivered,
        turns_queued: queued_msgs,
        turns_failed: sent.rejected,
        batches: sent.batches,
        pending_tokens,
        commit_threshold: cfg.commit_token_threshold,
        commit: commit.to_string(),
        commit_policy: policy_outcome.map(str::to_string),
        error: sent.last_error.clone(),
    };
    if config::ensure_private_dir(&cfg.state_dir).is_ok() {
        let _ = config::write_json_atomic(&cfg.last_capture_path(), &snapshot);
    }

    cfg.log_debug(
        "worker",
        "completed",
        json!({
            "conversation_id": args.conversation_id,
            "sent": sent.delivered,
            "batches": sent.batches,
            "queued_wal": wal_batch.len(),
            "new_offset": cursor.offset,
            "uncommitted_turns": uncommitted,
            "finalize": args.finalize,
            "commit": commit,
            "commit_policy": policy_outcome,
        }),
    );

    Ok(Some(snapshot))
}

/// The messages a first capture of a finished conversation would send.
pub fn first_capture(cfg: &ResolvedConfig, transcript: &Path) -> Result<Vec<OvAddMessageRequest>> {
    let state = ConversationState::default();
    let Some((mut delta, _)) = read_delta(transcript, &state, Some(0))? else {
        return Ok(Vec::new());
    };
    mark_private(&mut delta, false, cfg.private_marker.as_deref(), &[]);
    Ok(build_payloads(cfg, &[], &delta.turns, None))
}

/// What the redactor of a batch learns from besides the batch: the turns before `offset`, and for
/// a subagent those of the conversation `root` that it got its task from. agy keeps the two
/// transcripts in directories that differ in the conversation id.
fn said_before(
    path: &Path,
    offset: u64,
    conversation_id: &str,
    root: Option<&str>,
) -> Vec<transcript::RawTranscriptTurn> {
    let mut turns = Vec::new();
    if let Some(root) = root {
        let of_root: PathBuf = path
            .iter()
            .map(|part| {
                if part == conversation_id {
                    root.as_ref()
                } else {
                    part
                }
            })
            .collect();
        if of_root != path {
            let of_root = transcript::preferred_transcript(&of_root);
            turns = transcript::turns_before(&of_root, u64::MAX);
        }
    }
    let own = transcript::preferred_transcript(path);
    turns.extend(transcript::turns_before(&own, offset));
    turns
}

/// Why the conversation this subagent belongs to must not be captured, which goes for the subagent
/// as well. `ov-agy forget` marks that conversation and then looks for its subagents, so a subagent
/// writes down where it belongs before it looks for the mark: one of the two sees the other.
fn root_capture_off(
    cfg: &ResolvedConfig,
    args: &WorkerArgs,
    state: &ConversationState,
) -> Result<Option<String>> {
    let Some(root) = args.root_conversation_id.as_deref() else {
        return Ok(None);
    };
    if state.root_conversation_id.as_deref() != Some(root) {
        config::update_conversation_state(cfg, &args.conversation_id, |state| {
            state.root_conversation_id = Some(root.to_string());
        })?;
    }
    Ok(config::load_conversation_state(cfg, root).capture_off)
}

/// The messages a batch of turns becomes: sanitized, filtered, redacted and shaped, with the
/// step index as `turn_id` and the step's time as `created_at`. Private turns and those `earlier`
/// than the batch only teach the redactor. Keyword mode keeps a batch only when the user said
/// something worth remembering in the others. What is dropped is settled, so the cursor still
/// moves past it.
fn build_payloads(
    cfg: &ResolvedConfig,
    earlier: &[transcript::RawTranscriptTurn],
    turns: &[transcript::RawTranscriptTurn],
    peer: Option<&String>,
) -> Vec<OvAddMessageRequest> {
    let capture_filters = config::compile_input_filters(&cfg.capture_filters);
    let (redactor, turns) = redact_batch(cfg, earlier, turns);
    let payloads: Vec<OvAddMessageRequest> = turns
        .iter()
        .filter(|turn| !turn.private)
        .filter(|turn| cfg.capture_assistant_turns || turn.role == "user")
        .filter_map(|turn| {
            transcript::shape_turn_parts(
                turn,
                &capture_filters,
                cfg.capture_tool_max_chars,
                cfg.capture_tool_calls && cfg.capture_assistant_turns,
                &redactor,
            )
            .map(|parts| OvAddMessageRequest {
                role: turn.role.clone(),
                parts,
                peer_id: peer.cloned(),
                turn_id: turn.step_index.map(|i| i.to_string()),
                created_at: turn.created_at.clone(),
            })
        })
        .collect();
    let worth_keeping = |payload: &OvAddMessageRequest| {
        payload.role == "user"
            && payload.parts.iter().any(|part| {
                matches!(part, OvMessagePart::Text { text } if transcript::has_capture_trigger(text))
            })
    };
    if cfg.capture_mode == "keyword" && !payloads.iter().any(worth_keeping) {
        return Vec::new();
    }
    payloads
}

/// Teaches a redactor every secret that the batch and the turns before it reveal, before any of it
/// is shaped, so a password the user states in one turn also goes from the commands and terminal
/// input of later turns. What a terminal-input call types right after a password prompt is a
/// password, whatever it looks like, so that input is replaced in the returned turns.
fn redact_batch<'a>(
    cfg: &ResolvedConfig,
    earlier: &[transcript::RawTranscriptTurn],
    turns: &'a [transcript::RawTranscriptTurn],
) -> (Redactor, Cow<'a, [transcript::RawTranscriptTurn]>) {
    let mut redactor = Redactor::new(cfg);
    if !redactor.enabled() {
        return (redactor, Cow::Borrowed(turns));
    }
    let mut prompt_open = false;
    transcript::learn_credentials(&mut redactor, earlier, &mut prompt_open);
    let typed_at_prompt = transcript::learn_credentials(&mut redactor, turns, &mut prompt_open);
    if typed_at_prompt.is_empty() {
        return (redactor, Cow::Borrowed(turns));
    }
    let mut owned = turns.to_vec();
    for (turn_idx, tool_idx) in typed_at_prompt {
        if let Some(tool) = owned
            .get_mut(turn_idx)
            .and_then(|turn| turn.tools.get_mut(tool_idx))
        {
            tool.input = redact::redact_typed_input(&tool.input);
        }
    }
    (redactor, Cow::Owned(owned))
}

/// The auto-commit policy this configuration asks the server to hold. Every field is named,
/// because the server fills a missing one from its own defaults.
pub fn commit_policy(cfg: &ResolvedConfig) -> OvAutoCommitPolicy {
    OvAutoCommitPolicy {
        pending_token_threshold: cfg.commit_token_threshold,
        message_count_threshold: cfg.commit_every_turns.map_or(0, |n| n as u64),
        idle_timeout_seconds: cfg.commit_idle_seconds,
        keep_recent_count: 0,
        min_commit_interval_seconds: 0,
    }
}

/// The event tags to send for a session that has `stored`. An empty list clears those; a
/// session that never had any gets no such field.
fn event_tag_config(stored: &[String], tags: &[String]) -> Option<OvMemoryExtractionConfig> {
    (!stored.is_empty() || !tags.is_empty()).then(|| OvMemoryExtractionConfig {
        events: OvEventExtractionConfig {
            tags: tags.to_vec(),
        },
    })
}

/// Where the next run goes on reading.
#[derive(PartialEq)]
struct Cursor {
    offset: u64,
    full: Option<bool>,
    in_private_turn: bool,
}

impl Cursor {
    fn of(state: &ConversationState) -> Self {
        Self {
            offset: state.last_byte_offset,
            full: state.transcript_full,
            in_private_turn: state.cursor_in_private_turn,
        }
    }

    fn store(&self, state: &mut ConversationState) {
        state.last_byte_offset = self.offset;
        state.transcript_full = self.full;
        state.cursor_in_private_turn = self.in_private_turn;
    }
}

/// Marks the turns that belong to a private message: one that contains the marker, or one that
/// the hook saw as private at one of `steps` (`ConversationState::private_step`), with all that
/// follows up to the next user message. `inside` says whether the cursor stood in a private
/// turn; the result says whether it does after these turns.
fn mark_private(
    delta: &mut TranscriptDelta,
    inside: bool,
    marker: Option<&str>,
    steps: &[u64],
) -> bool {
    // What the hook saw between this message and the `next` turn was about this message.
    let is_private =
        |text: &str, step: Option<u64>, next: Option<&transcript::RawTranscriptTurn>| {
            let next = next.and_then(|turn| turn.step_index).unwrap_or(u64::MAX);
            marker.is_some_and(|marker| transcript::has_private_marker(text, marker))
                || step.is_some_and(|step| steps.iter().any(|seen| (step..next).contains(seen)))
        };
    let turns = &mut delta.turns;
    let before = delta.message_before.as_ref();
    let mut private =
        inside || before.is_some_and(|user| is_private(&user.text, user.step_index, turns.first()));
    for i in 0..turns.len() {
        if turns[i].role == "user" {
            private = is_private(&turns[i].text, turns[i].step_index, turns.get(i + 1));
        }
        turns[i].private = private;
    }
    private
}

/// Reads the turns past the saved cursor, translating it when agy switched from
/// `transcript.jsonl` to `transcript_full.jsonl`. `None` means there is nothing to read.
///
/// A finalizing run passes `flush_after_ms`, the idle-commit period. A step still waiting
/// for tool results at the end of the file is then emitted with the results it has, but
/// only once the file has not changed for that long. A compaction finalizes a conversation
/// that is still running, and the sweep can reach one whose state went idle during a long
/// turn. Emitting the step then would move the cursor past it, and the results agy wrote
/// afterwards would be lost. With idle commits off, only a compaction finalizes, so the
/// step is never emitted early.
fn read_delta(
    transcript_path: &Path,
    state: &ConversationState,
    flush_after_ms: Option<u64>,
) -> Result<Option<(TranscriptDelta, bool)>> {
    let selected = transcript::preferred_transcript(transcript_path);
    let full = selected
        .file_name()
        .is_some_and(|name| name == "transcript_full.jsonl");
    let previous_full = state.transcript_full.unwrap_or_else(|| {
        transcript_path
            .file_name()
            .is_some_and(|name| name == "transcript_full.jsonl")
    });
    if !selected.is_file() || (previous_full && !full) {
        return Ok(None);
    }
    let mut offset = state.last_byte_offset;
    if full && !previous_full && offset > 0 {
        let short = selected.with_file_name("transcript.jsonl");
        offset = transcript::translate_cursor(&short, &selected, offset)?;
    }
    let flush_pending = flush_after_ms.is_some_and(|ms| unchanged_for(&selected, ms));
    Ok(Some((
        transcript::read_new_turns_from_offset(&selected, offset, flush_pending)?,
        full,
    )))
}

/// Whether `path` was last modified at least `ms` ago. An unreadable or future modification
/// time counts as recent.
fn unchanged_for(path: &Path, ms: u64) -> bool {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age.as_millis() >= u128::from(ms))
}

#[derive(Default)]
struct SendReport {
    /// Leading payloads handled, whether accepted or rejected for good; when `offline` is
    /// set, the payloads from here on must be queued.
    processed: usize,
    delivered: usize,
    delivered_bytes: usize,
    batches: usize,
    /// Messages the server rejected for good; they are not queued.
    rejected: usize,
    last_error: Option<String>,
}

/// Sends `payloads` in batches of 100, falling back to one request per message when the
/// server has no batch endpoint or rejects a batch outright. Sets `offline` on a retryable
/// failure; payloads from `delivered` on must then be queued.
async fn send_messages(
    client: &OvClient,
    cfg: &ResolvedConfig,
    session: &str,
    payloads: &[OvAddMessageRequest],
    offline: &mut bool,
) -> SendReport {
    let mut report = SendReport::default();
    let mut serial = false;
    for chunk in payloads.chunks(BATCH_LIMIT) {
        if !serial {
            match client.add_session_messages_batch(session, chunk).await {
                Ok(true) => {
                    report.processed += chunk.len();
                    report.delivered += chunk.len();
                    report.delivered_bytes += chunk.iter().map(payload_bytes).sum::<usize>();
                    report.batches += 1;
                    continue;
                }
                Ok(false) => serial = true,
                Err(err) if err.should_queue_to_wal() => {
                    *offline = true;
                    cfg.log_debug(
                        "worker",
                        "queueing_to_wal",
                        json!({ "error": err.to_string() }),
                    );
                    report.last_error = Some(err.to_string());
                    return report;
                }
                // One bad message must not cost the whole batch: retry this chunk one by one.
                Err(err) => cfg.log_debug(
                    "worker",
                    "batch_rejected",
                    json!({ "error": err.to_string(), "size": chunk.len() }),
                ),
            }
        }
        for payload in chunk {
            match client.add_session_message(session, payload).await {
                Ok(()) => {
                    report.delivered += 1;
                    report.delivered_bytes += payload_bytes(payload);
                }
                Err(err) if err.should_queue_to_wal() => {
                    *offline = true;
                    cfg.log_debug(
                        "worker",
                        "queueing_to_wal",
                        json!({ "error": err.to_string() }),
                    );
                    report.last_error = Some(err.to_string());
                    return report;
                }
                Err(err) => {
                    cfg.log_debug(
                        "worker",
                        "message_non_retryable_error",
                        json!({ "error": err.to_string() }),
                    );
                    report.rejected += 1;
                    report.last_error = Some(err.to_string());
                }
            }
            report.processed += 1;
        }
    }
    report
}

/// Codex and Claude Code commit when the server reports `commitTokenThreshold` pending
/// tokens, so extraction sees whole stretches of work instead of one turn at a time.
async fn pending_tokens_estimate(
    client: &OvClient,
    cfg: &ResolvedConfig,
    session: &str,
    offline: bool,
    uncommitted_bytes: usize,
) -> u64 {
    // About four bytes per token for both English and UTF-8 CJK text.
    let estimate = (uncommitted_bytes / 4) as u64;
    let pending = if offline {
        estimate
    } else {
        match client.session_meta(session).await {
            Ok(meta) => meta.pending_tokens.unwrap_or(estimate),
            Err(err) => {
                cfg.log_debug(
                    "worker",
                    "session_meta_error",
                    json!({ "error": err.to_string() }),
                );
                estimate
            }
        }
    };
    cfg.log_debug(
        "worker",
        "pending_tokens",
        json!({ "pending": pending, "threshold": cfg.commit_token_threshold }),
    );
    pending
}

pub fn payload_bytes(payload: &OvAddMessageRequest) -> usize {
    payload
        .parts
        .iter()
        .map(crate::wire::OvMessagePart::approx_bytes)
        .sum()
}

fn save_state<F>(
    cfg: &ResolvedConfig,
    args: &WorkerArgs,
    transcript_path: Option<&Path>,
    peer: Option<&String>,
    mutator: F,
) -> Result<()>
where
    F: FnOnce(&mut ConversationState),
{
    config::update_conversation_state(cfg, &args.conversation_id, |state| {
        mutator(state);
        if state.peer_id.is_none() {
            state.peer_id = peer.cloned();
        }
        if let Some(path) = transcript_path {
            state.transcript_path = Some(path.display().to_string());
        }
        if let Some(ref cwd) = args.cwd {
            state.workspace = Some(cwd.display().to_string());
        }
        state.updated_at_ms = Some(config::now_epoch_ms());
    })
    .map(drop)
}

/// `committed`, `queued` (to replay with the offline queue) or `failed` (rejected for good),
/// and the archive that the server names for a commit.
async fn commit_or_queue(
    client: &OvClient,
    cfg: &ResolvedConfig,
    session: &str,
    with_summary: bool,
    offline: &mut bool,
    batch: &mut Vec<WalEntry>,
) -> (&'static str, Option<String>) {
    if !*offline {
        match client.commit_session(session, with_summary).await {
            Ok(archive) => return ("committed", archive),
            Err(err) if err.should_queue_to_wal() => *offline = true,
            Err(err) => {
                cfg.log_debug(
                    "worker",
                    "commit_non_retryable_error",
                    json!({ "error": err.to_string() }),
                );
                return ("failed", None);
            }
        }
    }
    batch.push(WalEntry::commit(session));
    ("queued", None)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::hooks::transcript::{LatestUserTurn, RawToolUse, RawTranscriptTurn};

    fn cfg(extra: &[(&str, &str)]) -> ResolvedConfig {
        let home = tempfile::TempDir::new().unwrap();
        let mut env: HashMap<String, String> = extra
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        env.insert("HOME".into(), home.path().display().to_string());
        ResolvedConfig::load_with_env(None, &env)
    }

    fn turns() -> Vec<RawTranscriptTurn> {
        vec![
            RawTranscriptTurn {
                role: "user".into(),
                text: "Fix the build".into(),
                step_index: Some(0),
                created_at: Some("2026-12-09T10:00:00Z".into()),
                ..RawTranscriptTurn::default()
            },
            RawTranscriptTurn {
                role: "assistant".into(),
                text: "Fixed.".into(),
                tools: vec![RawToolUse {
                    id: "agy-1-0".into(),
                    name: "run_command".into(),
                    input: serde_json::json!({"CommandLine": "cargo build"}),
                    output: "ok".into(),
                    failed: false,
                    running: false,
                }],
                step_index: Some(1),
                created_at: Some("2026-12-09T10:00:05Z".into()),
                ..RawTranscriptTurn::default()
            },
        ]
    }

    /// A step the hook saw belongs to the user message before it, whatever agy wrote between
    /// that message and the model's first step.
    #[test]
    fn a_private_turn_ends_at_the_next_user_message() {
        let batch = |turns: &[(&str, u64, &str)]| -> Vec<RawTranscriptTurn> {
            turns
                .iter()
                .map(|(role, step, text)| RawTranscriptTurn {
                    role: (*role).into(),
                    text: (*text).into(),
                    step_index: Some(*step),
                    ..RawTranscriptTurn::default()
                })
                .collect()
        };
        let delta = |turns: &[(&str, u64, &str)], before: Option<&str>| TranscriptDelta {
            message_before: before.map(|text| LatestUserTurn {
                byte_offset: 0,
                step_index: Some(0),
                answered: false,
                truncated: false,
                last_step: Some(0),
                text: text.to_string(),
            }),
            turns: batch(turns),
            start_offset: 0,
            new_byte_offset: 0,
        };
        let marked = |delta: &TranscriptDelta| -> Vec<bool> {
            delta.turns.iter().map(|turn| turn.private).collect()
        };
        let private = |turns: &[(&str, u64, &str)], inside: bool, marker: &str, steps: &[u64]| {
            let mut delta = delta(turns, Some("zero"));
            let ends = mark_private(&mut delta, inside, Some(marker), steps);
            (marked(&delta), ends)
        };
        let turns = [
            ("assistant", 1, "of the turn before"),
            ("user", 4, "one #nomem"),
            ("assistant", 7, "answer"),
            ("user", 8, "two"),
            ("assistant", 11, "I skipped #nomem"),
        ];
        let (yes, no) = (true, false);
        for (inside, marker, steps, expected, ends) in [
            (no, "#nomem", &[][..], [no, yes, yes, no, no], no),
            (yes, "#nomem", &[], [yes, yes, yes, no, no], no),
            (no, "#geheim", &[], [no, no, no, no, no], no),
            (yes, "#geheim", &[], [yes, no, no, no, no], no),
            (no, "#geheim", &[4], [no, yes, yes, no, no], no),
            (no, "#geheim", &[6], [no, yes, yes, no, no], no),
            (no, "#geheim", &[2, 7], [no, no, no, no, no], no),
            (no, "#geheim", &[8], [no, no, no, yes, yes], yes),
            (no, "#geheim", &[4, 10], [no, yes, yes, yes, yes], yes),
            (no, "#geheim", &[30], [no, no, no, no, no], no),
            (no, "#geheim", &[0], [yes, no, no, no, no], no),
        ] {
            assert_eq!(
                private(&turns, inside, marker, steps),
                (expected.to_vec(), ends),
                "inside={inside} marker={marker} steps={steps:?}"
            );
        }
        let last = [("user", 4, "one")];
        assert_eq!(private(&last, no, "#nomem", &[6]), (vec![yes], yes));
        assert_eq!(private(&[], yes, "#nomem", &[]), (vec![], yes));

        // A message sent again with the marker: agy wrote it before the cursor.
        let mut again = delta(&turns, Some("zero #nomem"));
        assert!(!mark_private(&mut again, no, Some("#nomem"), &[]));
        assert_eq!(marked(&again), [yes, yes, yes, no, no]);
        let mut off = delta(&turns, Some("zero #nomem"));
        assert!(!mark_private(&mut off, no, None, &[]));
        assert_eq!(marked(&off), [no; 5]);
    }

    #[test]
    fn a_private_turn_teaches_the_redactor_and_is_not_sent() {
        let mut turns = turns();
        turns[0].text = "Remember, the root password is Zx81-Qwerty".into();
        turns[0].private = true;
        turns[1].text = "Zx81-Qwerty works".into();
        let sent = |mode: &str| {
            let env = [
                ("OPENVIKING_REDACT_SECRETS", "1"),
                ("OPENVIKING_CAPTURE_MODE", mode),
            ];
            serde_json::to_string(&build_payloads(&cfg(&env), &[], &turns, None)).unwrap()
        };
        let all = sent("semantic");
        assert!(all.contains("[REDACTED:password] works"), "{all}");
        assert!(!all.contains("Remember"), "{all}");
        assert_eq!(sent("keyword"), "[]", "nothing public is worth keeping");
    }

    #[test]
    fn messages_carry_the_step_index_and_time() {
        let payloads = build_payloads(&cfg(&[]), &[], &turns(), None);
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[0].turn_id.as_deref(), Some("0"));
        assert_eq!(payloads[1].turn_id.as_deref(), Some("1"));
        assert_eq!(
            payloads[1].created_at.as_deref(),
            Some("2026-12-09T10:00:05Z")
        );
        assert!(payloads[1]
            .parts
            .iter()
            .any(|part| matches!(part, OvMessagePart::Tool { .. })));
    }

    #[test]
    fn user_only_capture_drops_assistant_turns_and_their_tools() {
        let payloads = build_payloads(
            &cfg(&[("OPENVIKING_CAPTURE_ASSISTANT_TURNS", "false")]),
            &[],
            &turns(),
            None,
        );
        assert_eq!(payloads.len(), 1);
        assert_eq!(payloads[0].role, "user");
    }

    #[test]
    fn keyword_mode_keeps_a_batch_only_when_the_user_says_something_worth_keeping() {
        let keyword = cfg(&[("OPENVIKING_CAPTURE_MODE", "keyword")]);
        assert_eq!(build_payloads(&keyword, &[], &turns(), None).len(), 0);
        let mut turns = turns();
        turns[0].text = "Remember that I prefer cargo nextest".into();
        let payloads = build_payloads(&keyword, &[], &turns, Some(&"peer-a".to_string()));
        assert_eq!(
            payloads.len(),
            2,
            "the whole batch is kept, answer included"
        );
        assert_eq!(payloads[0].peer_id.as_deref(), Some("peer-a"));
    }

    #[test]
    fn a_finalizing_read_emits_an_unanswered_step_only_once_the_transcript_is_quiet() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path().join("transcript.jsonl");
        let user = json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"go"});
        let step = json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[
            {"name":"run_command","args":{"CommandLine":"cargo test"}},
            {"name":"read_file","args":{"Path":"/repo/a.rs"}}
        ]});
        let first =
            json!({"step_index":2,"type":"GENERIC","status":"DONE","content":"Created At: x\nok"});
        std::fs::write(&path, format!("{user}\n{step}\n{first}\n")).unwrap();
        let user_len = format!("{user}\n").len() as u64;
        let state = ConversationState::default();
        let idle_commit_ms = 60 * 60 * 1000;

        // A compaction, or a sweep reaching a conversation whose state went idle mid-turn.
        let (delta, _) = read_delta(&path, &state, Some(idle_commit_ms))
            .unwrap()
            .unwrap();
        assert_eq!(delta.turns.len(), 1, "only the user turn is final");
        assert_eq!(
            delta.new_byte_offset, user_len,
            "the step waits for its other result while agy may still write it"
        );

        let quiet_since = SystemTime::now() - Duration::from_millis(idle_commit_ms + 60_000);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(quiet_since)
            .unwrap();
        let (delta, _) = read_delta(&path, &state, Some(idle_commit_ms))
            .unwrap()
            .unwrap();
        assert_eq!(
            delta.turns.len(),
            2,
            "a quiet transcript emits the partial step"
        );
        assert_eq!(delta.turns[1].tools.len(), 1);
        assert_eq!(
            delta.new_byte_offset,
            std::fs::metadata(&path).unwrap().len()
        );

        let (delta, _) = read_delta(&path, &state, None).unwrap().unwrap();
        assert_eq!(
            delta.new_byte_offset, user_len,
            "a run that does not finalize always waits"
        );
    }
}
