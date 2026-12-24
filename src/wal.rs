//! Bounded offline Write-Ahead Log (`wal/<scope>/pending.jsonl`) for failed capture requests.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::client::OvClient;
use crate::config::{self, PrivateOpenMode, ResolvedConfig};
use crate::redact::Redactor;
use crate::wire::{OvAddMessageRequest, OvMessagePart};

/// Maximum size (`10 MiB`) of `${STATE_DIR}/wal/<scope>/pending.jsonl`.
pub const MAX_WAL_BYTES: u64 = 10 * 1024 * 1024;

/// Queued session operation stored in the offline WAL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WalOp {
    AddMessage,
    Commit,
}

/// Single JSONL record in `wal/<scope>/pending.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WalEntry {
    pub op: WalOp,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<OvMessagePart>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer_id: Option<String>,
    /// The message's `turn_id` and `created_at`, so a replayed turn keeps its own time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_created_at: Option<String>,
    pub created_at_ms: u64,
    /// Replay passes that failed on this entry while it was at the head of the queue.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub retries: u32,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl WalEntry {
    /// Constructs an `add_message` WAL entry.
    #[must_use]
    pub fn add_message(session_id: &str, req: &OvAddMessageRequest) -> Self {
        Self {
            op: WalOp::AddMessage,
            session_id: session_id.to_string(),
            role: Some(req.role.clone()),
            parts: req.parts.clone(),
            peer_id: req.peer_id.clone(),
            turn_id: req.turn_id.clone(),
            message_created_at: req.created_at.clone(),
            created_at_ms: config::now_epoch_ms(),
            retries: 0,
        }
    }

    /// Constructs a `commit` WAL entry.
    #[must_use]
    pub fn commit(session_id: &str) -> Self {
        Self {
            op: WalOp::Commit,
            session_id: session_id.to_string(),
            role: None,
            parts: Vec::new(),
            peer_id: None,
            turn_id: None,
            message_created_at: None,
            created_at_ms: config::now_epoch_ms(),
            retries: 0,
        }
    }
}

/// Current entry count and byte size of `wal/<scope>/pending.jsonl`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WalStats {
    pub entry_count: usize,
    pub byte_size: u64,
}

/// Summary of a WAL replay pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReplayReport {
    pub replayed: usize,
    pub remaining: usize,
    pub dropped: usize,
}

/// File-locked offline queue manager for `wal/<scope>/pending.jsonl`.
pub struct WalStore {
    scope: String,
    ttl_ms: u64,
    max_retries: u32,
    wal_path: PathBuf,
    lock_path: PathBuf,
    replay_lock_path: PathBuf,
}

/// Queue held under one identity scope of a data directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeQueue {
    pub scope: String,
    pub stats: WalStats,
    pub oldest_created_at_ms: Option<u64>,
}

/// Every offline queue in `<data_dir>/wal`, including the unscoped legacy file.
#[must_use]
pub fn survey_queues(data_dir: &Path) -> (Vec<ScopeQueue>, WalStats) {
    let wal_root = data_dir.join("wal");
    let legacy = count_lines(&wal_root.join("pending.jsonl"));
    let mut scopes: Vec<ScopeQueue> = fs::read_dir(&wal_root)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| {
            let path = entry.path().join("pending.jsonl");
            let stats = count_lines(&path);
            (stats.entry_count > 0).then(|| ScopeQueue {
                scope: entry.file_name().to_string_lossy().into_owned(),
                stats,
                oldest_created_at_ms: oldest_entry_ms(&path),
            })
        })
        .collect();
    scopes.sort_by(|a, b| a.scope.cmp(&b.scope));
    (scopes, legacy)
}

/// Every queue file in `data_dir`: the unscoped legacy one, and one for each identity scope.
fn queue_files(data_dir: &Path) -> Vec<(Option<String>, PathBuf)> {
    let wal_root = data_dir.join("wal");
    let scopes = fs::read_dir(&wal_root)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .map(|entry| {
            let scope = entry.file_name().to_string_lossy().into_owned();
            (Some(scope), entry.path().join("pending.jsonl"))
        });
    std::iter::once((None, wal_root.join("pending.jsonl")))
        .chain(scopes)
        .filter(|(_, path)| path.is_file())
        .collect()
}

/// How many queued entries in `data_dir` belong to one of `sessions`.
#[must_use]
pub fn queued_for(data_dir: &Path, sessions: &[String]) -> usize {
    queue_files(data_dir)
        .iter()
        .filter_map(|(_, path)| fs::read(path).ok())
        .map(|bytes| {
            let lines = bytes.split(|byte| *byte == b'\n');
            lines.filter(|line| belongs_to(line, sessions)).count()
        })
        .sum()
}

/// Removes the entries of `sessions` from every queue in `cfg.state_dir` and returns how many
/// there were. All other lines keep their order and their bytes. Waits up to `wait` for each
/// lock; the replay lock comes first, because a replay that runs writes back at its end what it
/// could not send.
pub fn purge_sessions(cfg: &ResolvedConfig, sessions: &[String], wait: Duration) -> Result<usize> {
    let mut removed = 0;
    for (scope, path) in queue_files(&cfg.state_dir) {
        // Nothing writes the legacy file, so it has no lock.
        let _guards = match scope {
            Some(scope) => {
                let store = WalStore::of_scope(cfg, scope);
                let replay = config::acquire_exclusive_lock(&store.replay_lock_path, wait)?;
                let data = config::acquire_exclusive_lock(&store.lock_path, wait)?;
                Some((data, replay))
            }
            None => None,
        };
        removed += remove_entries(&path, sessions)?;
    }
    Ok(removed)
}

fn remove_entries(path: &Path, sessions: &[String]) -> Result<usize> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        // A replay that has just ended sent everything.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(err) => {
            return Err(err).with_context(|| format!("failed reading WAL {}", path.display()))
        }
    };
    let mut kept = Vec::with_capacity(bytes.len());
    let mut removed = 0;
    for line in bytes.split_inclusive(|byte| *byte == b'\n') {
        if belongs_to(line, sessions) {
            removed += 1;
        } else {
            kept.extend_from_slice(line);
        }
    }
    if removed == 0 {
        return Ok(0);
    }
    if kept.iter().all(u8::is_ascii_whitespace) {
        fs::remove_file(path).with_context(|| format!("failed removing WAL {}", path.display()))?;
    } else {
        replace_file(path, &kept)?;
    }
    Ok(removed)
}

/// Whether a queued line is an entry of one of `sessions`. A line that cannot be read is not.
fn belongs_to(line: &[u8], sessions: &[String]) -> bool {
    #[derive(Deserialize)]
    struct Owner {
        session_id: String,
    }
    serde_json::from_slice::<Owner>(line).is_ok_and(|entry| sessions.contains(&entry.session_id))
}

/// Replaces a queue file through a temporary file, so that a crash leaves the old or the new one.
fn replace_file(path: &Path, content: &[u8]) -> Result<()> {
    let tmp_path = path.with_extension(format!("jsonl.tmp.{}", std::process::id()));
    let write_res = (|| -> Result<()> {
        let mut temp_file = config::open_private_file(&tmp_path, PrivateOpenMode::TruncateWrite)
            .with_context(|| format!("failed opening temp WAL {}", tmp_path.display()))?;
        temp_file.write_all(content)?;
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
                "failed atomically updating WAL {} -> {}",
                tmp_path.display(),
                path.display()
            )
        });
    }
    Ok(())
}

/// Whether the conversation behind an `agy-<id>` session must not be captured.
fn capture_is_off(cfg: &ResolvedConfig, session_id: &str) -> bool {
    session_id.strip_prefix("agy-").is_some_and(|id| {
        config::load_conversation_state(cfg, id)
            .capture_off
            .is_some()
    })
}

fn oldest_entry_ms(path: &Path) -> Option<u64> {
    let file = File::open(path).ok()?;
    BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .find(|line| !line.trim().is_empty())
        .and_then(|line| serde_json::from_str::<WalEntry>(&line).ok())
        .map(|entry| entry.created_at_ms)
}

fn count_lines(path: &Path) -> WalStats {
    let Ok(meta) = fs::metadata(path) else {
        return WalStats::default();
    };
    let byte_size = meta.len();
    let entry_count = File::open(path).map_or(0, |file| {
        BufReader::new(file)
            .lines()
            .map_while(Result::ok)
            .filter(|line| !line.trim().is_empty())
            .count()
    });
    WalStats {
        entry_count,
        byte_size,
    }
}

impl WalStore {
    /// Creates a `WalStore` rooted in `cfg.state_dir`.
    #[must_use]
    pub fn new(cfg: &ResolvedConfig) -> Self {
        // Keys can select a different tenant even when no explicit account/user headers are set.
        // Length prefixes keep tuple boundaries unambiguous; credentials never enter the WAL.
        let mut digest = Sha256::new();
        for part in [
            &cfg.base_url,
            &cfg.account,
            &cfg.user,
            &cfg.api_key,
            &cfg.peer_id,
        ] {
            digest.update((part.len() as u64).to_be_bytes());
            digest.update(part.as_bytes());
        }
        Self::of_scope(cfg, hex::encode(digest.finalize()))
    }

    /// The store of one identity scope in `cfg.state_dir`.
    fn of_scope(cfg: &ResolvedConfig, scope: String) -> Self {
        Self {
            wal_path: cfg.state_dir.join("wal").join(&scope).join("pending.jsonl"),
            lock_path: cfg.lock_file_path(&format!("wal-{scope}")),
            replay_lock_path: cfg.lock_file_path(&format!("wal-replay-{scope}")),
            scope,
            ttl_ms: cfg.pending_ttl_days * 24 * 60 * 60 * 1000,
            max_retries: cfg.pending_max_retries,
        }
    }

    /// Identity scope (hash of URL, account, user, key and peer) this store reads and writes.
    #[must_use]
    pub fn scope(&self) -> &str {
        &self.scope
    }

    /// Returns the number of queued entries and file size in bytes.
    #[must_use]
    pub fn stats(&self) -> WalStats {
        count_lines(&self.wal_path)
    }

    /// Appends `entries` to `wal/<scope>/pending.jsonl` under an exclusive lock, enforcing `MAX_WAL_BYTES`.
    pub fn append(&self, entries: &[WalEntry]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        let _guard = config::acquire_exclusive_lock(&self.lock_path, Duration::from_secs(3))?;
        let mut lines = self.read_raw_lines_unlocked();
        for entry in entries {
            lines.push(serde_json::to_string(entry)?);
        }
        let bounded = enforce_byte_cap(lines, MAX_WAL_BYTES as usize);
        self.write_lines_atomic_unlocked(&bounded)
    }

    /// Replays queued WAL entries in FIFO order against `client` without holding `wal.lock`
    /// across network `.await` points so concurrent `append` calls never block on slow networks.
    pub async fn replay(&self, client: &OvClient) -> Result<ReplayReport> {
        if !self.wal_path.is_file() {
            return Ok(ReplayReport::default());
        }

        // Ensure at most one background worker replays the shared WAL at a time without blocking.
        let Some(_replay_guard) = config::try_acquire_exclusive_lock(&self.replay_lock_path)?
        else {
            return Ok(ReplayReport {
                remaining: self.stats().entry_count.max(1),
                ..ReplayReport::default()
            });
        };

        let snapshot_lines = {
            let _data_guard =
                config::acquire_exclusive_lock(&self.lock_path, Duration::from_secs(3))?;
            let lines = self.read_raw_lines_unlocked();
            if lines.is_empty() {
                let _ = fs::remove_file(&self.wal_path);
                return Ok(ReplayReport::default());
            }
            lines
        };
        let snapshot_len = snapshot_lines.len();

        let mut parsed_entries = Vec::with_capacity(snapshot_len);
        let mut dropped = 0usize;
        for line in &snapshot_lines {
            match serde_json::from_str::<WalEntry>(line) {
                Ok(entry) => parsed_entries.push(entry),
                Err(_) => dropped += 1,
            }
        }
        // A conversation can be marked while its turns wait here; they must not go out any more.
        let mut marked: HashMap<String, bool> = HashMap::new();
        parsed_entries.retain(|entry| {
            let off = *marked
                .entry(entry.session_id.clone())
                .or_insert_with(|| capture_is_off(client.config(), &entry.session_id));
            dropped += usize::from(off);
            !off
        });

        let mut replayed = 0usize;
        let mut first_unsent_idx: Option<usize> = None;
        let now = config::now_epoch_ms();
        redact_entries(client.config(), &mut parsed_entries);

        for (idx, entry) in parsed_entries.iter_mut().enumerate() {
            // A queue that outlives `OPENVIKING_PENDING_TTL_DAYS` no longer describes the
            // current conversation; its turns are dropped rather than replayed weeks later.
            if now.saturating_sub(entry.created_at_ms) > self.ttl_ms {
                dropped += 1;
                continue;
            }
            let send_res = match entry.op {
                WalOp::AddMessage => {
                    let req = OvAddMessageRequest {
                        role: entry.role.clone().unwrap_or_else(|| "user".to_string()),
                        parts: entry.parts.clone(),
                        peer_id: entry.peer_id.clone(),
                        turn_id: entry.turn_id.clone(),
                        created_at: entry.message_created_at.clone(),
                    };
                    client.add_session_message(&entry.session_id, &req).await
                }
                WalOp::Commit => {
                    let committed = client.commit_session(&entry.session_id, false).await;
                    committed.map(drop)
                }
            };

            match send_res {
                Ok(()) => {
                    replayed += 1;
                }
                Err(err) if err.should_queue_to_wal() => {
                    entry.retries += 1;
                    if entry.retries >= self.max_retries {
                        dropped += 1;
                        continue;
                    }
                    first_unsent_idx = Some(idx);
                    break;
                }
                Err(_) => {
                    dropped += 1;
                }
            }
        }

        // Re-acquire the short-lived data lock to merge unsent snapshot entries with any lines
        // concurrently appended by other conversations while HTTP replay was in flight.
        let _data_guard = config::acquire_exclusive_lock(&self.lock_path, Duration::from_secs(3))?;
        let current_lines = self.read_raw_lines_unlocked();
        let newly_appended: &[String] = if current_lines.len() > snapshot_len
            && current_lines[..snapshot_len] == snapshot_lines[..]
        {
            &current_lines[snapshot_len..]
        } else if current_lines == snapshot_lines {
            &[]
        } else {
            // WAL was rotated/capped concurrently while exceeds `MAX_WAL_BYTES`; preserve current tail.
            &current_lines
        };

        let mut merged = Vec::new();
        if let Some(unsent_start) = first_unsent_idx {
            for item in &parsed_entries[unsent_start..] {
                merged.push(serde_json::to_string(item)?);
            }
        }
        merged.extend(newly_appended.iter().cloned());

        if merged.is_empty() {
            let _ = fs::remove_file(&self.wal_path);
            Ok(ReplayReport {
                replayed,
                remaining: 0,
                dropped,
            })
        } else {
            let bounded = enforce_byte_cap(merged, MAX_WAL_BYTES as usize);
            let remaining = bounded.len();
            self.write_lines_atomic_unlocked(&bounded)?;
            Ok(ReplayReport {
                replayed,
                remaining,
                dropped,
            })
        }
    }

    fn read_raw_lines_unlocked(&self) -> Vec<String> {
        let Ok(file) = File::open(&self.wal_path) else {
            return Vec::new();
        };
        let reader_lines = BufReader::new(file).lines().map_while(Result::ok);
        let mut out = Vec::new();
        for line in reader_lines {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        }
        out
    }

    fn write_lines_atomic_unlocked(&self, lines: &[String]) -> Result<()> {
        if lines.is_empty() {
            let _ = fs::remove_file(&self.wal_path);
            return Ok(());
        }
        if let Some(parent) = self.wal_path.parent() {
            config::ensure_private_dir(parent)
                .with_context(|| format!("failed creating WAL directory {}", parent.display()))?;
        }
        let mut content = lines.join("\n");
        content.push('\n');
        replace_file(&self.wal_path, content.as_bytes())
    }
}

/// Redacts queued entries. Those of an older build or of a time with redaction off still hold
/// their credentials, and what one of them reveals also goes from the others of its conversation,
/// as in a capture. All of them at once, since what is not sent now goes back to the queue without
/// the entries that revealed something.
fn redact_entries(cfg: &ResolvedConfig, entries: &mut [WalEntry]) {
    // Of each conversation: whether its last output asks for a password. The model answers it in
    // a later message.
    let mut prompts: HashMap<String, bool> = HashMap::new();
    let mut redactors: HashMap<String, Redactor> = HashMap::new();
    for entry in entries.iter() {
        let prompt_open = prompts.entry(entry.session_id.clone()).or_default();
        redactors
            .entry(entry.session_id.clone())
            .or_insert_with(|| Redactor::new(cfg))
            .learn_parts(&entry.parts, prompt_open);
    }
    prompts.clear();
    for entry in entries {
        let prompt_open = prompts.entry(entry.session_id.clone()).or_default();
        redactors[&entry.session_id].redact_parts(&mut entry.parts, prompt_open);
    }
}

fn enforce_byte_cap(lines: Vec<String>, max_bytes: usize) -> Vec<String> {
    let total: usize = lines.iter().map(|l| l.len() + 1).sum();
    if total <= max_bytes {
        return lines;
    }

    let mut kept_rev = Vec::new();
    let mut used = 0usize;
    let reversed = lines.into_iter().rev();
    for line in reversed {
        let cost = line.len() + 1;
        if used + cost > max_bytes {
            break;
        }
        used += cost;
        kept_rev.push(line);
    }
    kept_rev.reverse();
    kept_rev
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use serde_json::{json, Value};

    use super::*;

    fn config(url: &str, key: &str, data: &Path) -> ResolvedConfig {
        let env = HashMap::from([
            ("HOME".to_string(), "/nonexistent-home".to_string()),
            (
                "OPENVIKING_CREDENTIAL_SOURCE".to_string(),
                "env".to_string(),
            ),
            ("OPENVIKING_URL".to_string(), url.to_string()),
            ("OPENVIKING_API_KEY".to_string(), key.to_string()),
            (
                "OPENVIKING_PLUGIN_DATA".to_string(),
                data.display().to_string(),
            ),
        ]);
        ResolvedConfig::load_with_env(Some(Path::new("/nonexistent-home")), &env)
    }

    /// A turn queued for one server and key is never replayed to another, and the queue's
    /// name does not give the key away.
    #[test]
    fn queues_are_kept_apart_per_server_and_key() {
        let data = tempfile::TempDir::new().unwrap();
        let first = config("http://one.test:1933", "key-one-0123456789", data.path());
        let same = config("http://one.test:1933", "key-one-0123456789", data.path());
        let other_key = config("http://one.test:1933", "key-two-0123456789", data.path());
        let other_server = config("http://two.test:1933", "key-one-0123456789", data.path());
        assert_eq!(
            first.api_key, "key-one-0123456789",
            "the key comes from the env"
        );
        let store = WalStore::new(&first);
        assert_eq!(store.scope(), WalStore::new(&same).scope());
        assert_ne!(store.scope(), WalStore::new(&other_key).scope());
        assert_ne!(store.scope(), WalStore::new(&other_server).scope());
        assert!(!store.wal_path.display().to_string().contains("key-one"));

        store.append(&[WalEntry::commit("agy-c1")]).unwrap();
        assert_eq!(store.stats().entry_count, 1);
        assert_eq!(WalStore::new(&same).stats().entry_count, 1);
        assert_eq!(WalStore::new(&other_key).stats().entry_count, 0);
        assert_eq!(WalStore::new(&other_server).stats().entry_count, 0);
    }

    /// The model reads a prompt before it types the answer, so the two are in two messages. It can
    /// ask the user for the password in between.
    #[test]
    fn a_password_typed_at_a_prompt_leaves_the_queue() {
        let data = tempfile::TempDir::new().unwrap();
        let mut cfg = config("http://one.test:1933", "key-one-0123456789", data.path());
        cfg.redact_secrets = true;
        let message = |session: &str, role: &str, part: OvMessagePart| {
            let request = OvAddMessageRequest {
                role: role.to_string(),
                parts: vec![part],
                peer_id: None,
                turn_id: None,
                created_at: None,
            };
            WalEntry::add_message(session, &request)
        };
        let ran = |session: &str, name: &str, input: Value, output: &str| {
            let part = OvMessagePart::Tool {
                tool_id: None,
                tool_name: name.to_string(),
                tool_status: "completed".to_string(),
                tool_input: Some(input),
                tool_output: Some(output.to_string()),
            };
            message(session, "assistant", part)
        };
        let asked = |session: &str| {
            let input = json!({"CommandLine": "ssh root@10.0.0.5"});
            ran(session, "run_command", input, "root@10.0.0.5's password: ")
        };
        let typed = |session: &str, text: &str| {
            let input = json!({"Action": "send_input", "Input": text});
            ran(session, "manage_task", input, "ok")
        };
        let said = |session: &str, text: &str| {
            message(session, "user", OvMessagePart::new_text(text.to_string()))
        };
        let mut queue = [
            asked("a"),
            asked("b"),
            said("b", "Use status-42."),
            typed("a", "Typed-Pa55word"),
            typed("b", "status-42"),
            typed("a", "uptime -p"),
            said("a", "Forget Typed-Pa55word."),
            typed("c", "uptime -p"),
            asked("c"),
        ];
        let mut expected = queue.clone();
        expected[2] = said("b", "Use [REDACTED:password].");
        expected[3] = typed("a", "[REDACTED]");
        expected[4] = typed("b", "[REDACTED]");
        expected[6] = said("a", "Forget [REDACTED:password].");
        redact_entries(&cfg, &mut queue);
        for (entry, expected) in queue.iter().zip(&expected) {
            assert_eq!(entry.parts, expected.parts);
        }
    }
}
