//! Idle sweep started by `SessionStart`. agy has no `SessionEnd` hook, so a conversation
//! is committed once it has been idle for `idle_commit_ms`, the way the Codex plugin's
//! startup sweep covers sessions whose `SessionEnd` never ran.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde_json::json;

use crate::cli::{SweepArgs, WorkerArgs};
use crate::client::OvClient;
use crate::config::{self, ResolvedConfig};
use crate::hooks::transcript;
use crate::wal::WalStore;
use crate::wire::ConversationState;
use crate::worker;

/// `SessionStart` starts at most one sweep per interval.
pub const SWEEP_INTERVAL: Duration = Duration::from_mins(10);

/// State nothing depends on any more, and lock files nothing refers to, are removed after this
/// long.
const RETIRE_AFTER_MS: u64 = 30 * 24 * 60 * 60 * 1000;

/// Bounds the work of one sweep; the rest waits for the next one.
const MAX_FINALIZED_PER_SWEEP: usize = 20;

/// Lock names shared across conversations, which must never be deleted.
const SHARED_LOCK_PREFIXES: &[&str] = &["wal-", "sweep", "fetch-", "update"];

/// Returns `true` when enough time passed since the previous sweep, and records this one.
#[must_use]
pub fn claim_sweep_slot(cfg: &ResolvedConfig) -> bool {
    let marker = cfg.state_dir.join("last-sweep");
    let recent = fs::metadata(&marker)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age < SWEEP_INTERVAL);
    if recent {
        return false;
    }
    config::ensure_private_dir(&cfg.state_dir).is_ok()
        && config::open_private_file(&marker, config::PrivateOpenMode::TruncateWrite)
            .and_then(|mut file| {
                std::io::Write::write_all(&mut file, config::now_epoch_ms().to_string().as_bytes())
            })
            .is_ok()
}

/// Commits idle conversations and retires stale state for this plugin data directory.
pub async fn run(args: SweepArgs) -> Result<()> {
    let cfg = ResolvedConfig::load(args.cwd.as_deref());
    if !cfg.enabled {
        return Ok(());
    }
    let Some(_guard) = config::try_acquire_exclusive_lock(&cfg.lock_file_path("sweep"))? else {
        return Ok(());
    };

    // The starting workspace's own queue would otherwise wait for its first idle Stop.
    if let Ok(client) = OvClient::try_new(cfg.clone()) {
        let _ = WalStore::new(&cfg).replay(&client).await;
    }

    let now = config::now_epoch_ms();
    let mut finalized = 0usize;
    let mut retired = Vec::new();
    for (path, state) in list_states(&cfg.state_dir) {
        if args.exclude.as_deref() == Some(state.conversation_id.as_str()) {
            continue;
        }
        let updated = state
            .updated_at_ms
            .or_else(|| modified_ms(&path))
            .unwrap_or(now);
        let idle_ms = now.saturating_sub(updated);
        let pending =
            state.capture_off.is_none() && (state.uncommitted_turns > 0 || has_unread_tail(&state));
        if pending && idle_ms >= cfg.idle_commit_ms {
            if finalized >= MAX_FINALIZED_PER_SWEEP {
                continue;
            }
            finalized += 1;
            let outcome = worker::run(WorkerArgs {
                conversation_id: state.conversation_id.clone(),
                transcript_path: state.transcript_path.as_ref().map(PathBuf::from),
                cwd: state.workspace.as_ref().map(PathBuf::from),
                finalize: true,
                from_sweep: true,
                root_conversation_id: state.root_conversation_id.clone(),
                with_summary: false,
            })
            .await;
            cfg.log_debug(
                "sweep",
                "finalized",
                json!({
                    "conversation_id": state.conversation_id,
                    "idle_ms": idle_ms,
                    "error": outcome.err().map(|e| e.to_string()),
                }),
            );
        } else if !pending
            && idle_ms >= RETIRE_AFTER_MS
            && !still_needed(&state)
            && retire(&cfg, &path, &state)
        {
            retired.push(state.conversation_id);
        }
    }
    let orphan_locks = remove_stale_locks(&cfg.state_dir.join("locks"), now);

    cfg.log_debug(
        "sweep",
        "completed",
        json!({
            "finalized": finalized,
            "retired": retired.len(),
            "orphan_locks_removed": orphan_locks,
        }),
    );
    Ok(())
}

/// Removes a conversation's state and locks, unless the state has changed since it was `listed`:
/// the conversation can have come back, or `ov-agy forget` can have marked it.
fn retire(cfg: &ResolvedConfig, path: &Path, listed: &ConversationState) -> bool {
    let id = &listed.conversation_id;
    // Whoever writes the state holds this lock.
    let state_lock = cfg.lock_file_path(&format!("state-{id}"));
    let Ok(Some(_state)) = config::try_acquire_exclusive_lock(&state_lock) else {
        return false;
    };
    if config::read_json_optional(path).as_ref() != Some(listed) {
        return false;
    }
    let _ = fs::remove_file(path);
    for name in [id.clone(), format!("recall-{id}")] {
        let _ = fs::remove_file(cfg.lock_file_path(&name));
    }
    true
}

fn list_states(state_dir: &Path) -> Vec<(PathBuf, ConversationState)> {
    fs::read_dir(state_dir.join("state"))
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .filter_map(|path| {
            let state = config::read_json_optional::<ConversationState>(&path)?;
            (!state.conversation_id.is_empty()).then_some((path, state))
        })
        .collect()
}

/// Whether something is lost with this state. It holds how far the capture has come and what must
/// not be captured, and agy can resume a conversation as long as the transcript exists: the next
/// turn would then send all of it again. `ov-agy forget` also finds a subagent by its state.
fn still_needed(state: &ConversationState) -> bool {
    match state.transcript_path.as_deref() {
        Some(path) => transcript::preferred_transcript(Path::new(path)).exists(),
        // Nothing was captured yet, or a version before 0.2.0 wrote it, which recorded no path.
        None => {
            state.last_byte_offset > 0
                || state.capture_off.is_some()
                || !state.private_step.is_empty()
        }
    }
}

/// Only states written by this version record their transcript; older cursors may refer to
/// the other serialization, so they are never caught up.
fn has_unread_tail(state: &ConversationState) -> bool {
    let Some(path) = state.transcript_path.as_deref().map(Path::new) else {
        return false;
    };
    let selected = transcript::preferred_transcript(path);
    let matches_cursor = state.transcript_full.is_none_or(|full| {
        full == selected
            .file_name()
            .is_some_and(|name| name == "transcript_full.jsonl")
    });
    matches_cursor && fs::metadata(&selected).is_ok_and(|meta| meta.len() > state.last_byte_offset)
}

fn modified_ms(path: &Path) -> Option<u64> {
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let since = modified.duration_since(UNIX_EPOCH).ok()?;
    u64::try_from(since.as_millis()).ok()
}

/// Removes per-conversation lock files untouched for `RETIRE_AFTER_MS`. Shared locks stay.
fn remove_stale_locks(locks_dir: &Path, now: u64) -> usize {
    let mut removed = 0;
    for entry in fs::read_dir(locks_dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        if SHARED_LOCK_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
        {
            continue;
        }
        let stale =
            modified_ms(&entry.path()).is_some_and(|ms| now.saturating_sub(ms) >= RETIRE_AFTER_MS);
        if stale && fs::remove_file(entry.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_lock_of_an_old_conversation_is_removed() {
        let temp = tempfile::TempDir::new().unwrap();
        let shared = [
            "fetch-v1.0.0.lock",
            "sweep.lock",
            "update-state.lock",
            "update.lock",
            "wal-0123.lock",
        ];
        for name in shared.iter().chain(&["agy-c.lock"]) {
            fs::write(temp.path().join(name), "").unwrap();
        }
        let now = config::now_epoch_ms();
        assert_eq!(remove_stale_locks(temp.path(), now), 0, "it is in use");
        assert_eq!(remove_stale_locks(temp.path(), now + RETIRE_AFTER_MS), 1);
        let mut left: Vec<String> = fs::read_dir(temp.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, shared);
    }
}
