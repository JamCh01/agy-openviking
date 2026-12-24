//! Antigravity `transcript.jsonl` tail reader, incremental cursor reader, and sanitizer.

use std::borrow::Cow;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::Result;
use regex::Regex;
use serde_json::{Map, Value};

use crate::config::{self, CompiledFilter, ResolvedConfig};
use crate::redact::Redactor;
use crate::wire::OvMessagePart;

/// Initial trailing byte window (`64 KiB`) read by `PreInvocation` for fast tail extraction.
pub const TAIL_SEEK_WINDOW_BYTES: u64 = 64 * 1024;

/// Maximum backward expansion window (`2 MiB`) when large intermediate tool outputs exceed `64 KiB`.
const MAX_TAIL_SCAN_BYTES: u64 = 2 * 1024 * 1024;

/// Latest user turn located near the tail of `transcript.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LatestUserTurn {
    pub byte_offset: u64,
    pub step_index: Option<u64>,
    pub answered: bool,
    pub truncated: bool,
    /// Index of the last step the transcript has, which is the user's own when nothing follows.
    pub last_step: Option<u64>,
    pub text: String,
}

/// Raw unsanitized user or assistant turn parsed from `transcript.jsonl`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RawTranscriptTurn {
    pub role: String,
    pub text: String,
    pub tools: Vec<RawToolUse>,
    /// Index of the user or model step the turn came from, sent as the message's `turn_id`.
    pub step_index: Option<u64>,
    /// When agy wrote that step (RFC 3339), sent as the message's `created_at`, so a turn
    /// captured late keeps its own time.
    pub created_at: Option<String>,
    /// Part of a private turn: the redactor learns from it, and nothing of it is captured.
    pub private: bool,
}

/// Whether a user message contains the private `marker` on its own, in any ASCII case and with a
/// full-width `＃` as good as `#`: not inside a longer word, tag or URL fragment. Only ASCII
/// characters extend it, because Chinese is written without spaces, so `#nomem帮我看看` counts.
#[must_use]
pub fn has_private_marker(message: &str, marker: &str) -> bool {
    let fold = |text: &str| text.to_ascii_lowercase().replace('＃', "#");
    let text = fold(&strip_injected_blocks(message));
    let marker = fold(marker);
    let extends = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    text.char_indices().any(|(at, _)| {
        let before = text[..at].chars().next_back();
        text[at..]
            .strip_prefix(marker.as_str())
            .is_some_and(|rest| {
                !rest.starts_with(extends)
                    && !before.is_some_and(|c| extends(c) || matches!(c, '/' | '#'))
            })
    })
}

/// What a user says when something is worth remembering: asking to keep it, preferences and
/// decisions, facts about themselves, contact details (upstream `CAPTURE_TRIGGERS`, used by
/// `captureMode: keyword`).
#[must_use]
pub fn has_capture_trigger(text: &str) -> bool {
    static TRIGGERS: OnceLock<Vec<Regex>> = OnceLock::new();
    let triggers = TRIGGERS.get_or_init(|| {
        [
            r"(?i)\b(?:remember|memorize|store|save|capture|note|record)\b|preference|prefer|important|decision|decided|always|never",
            r"记住|保存|记录|记忆|偏好|喜欢|喜爱|崇拜|讨厌|害怕|重要|决定|总是|永远|优先|习惯|爱好|擅长|最爱|不喜欢",
            r"[\w.-]+@[\w.-]+\.\w+",
            r"\+\d{10,}",
            r"(?i)(?:我|my)\s*(?:是|叫|名字|name|住在|live|来自|from|生日|birthday|电话|phone|邮箱|email)",
            r"(?i)(?:我|i)\s*(?:喜欢|崇拜|讨厌|害怕|擅长|不会|爱|恨|想要|需要|希望|觉得|认为|相信)",
            r"(?i)(?:favorite|favourite|love|hate|enjoy|dislike|admire|idol|fan of)",
        ]
        .iter()
        .filter_map(|pattern| Regex::new(pattern).ok())
        .collect()
    });
    let text = strip_injected_blocks(text);
    triggers.iter().any(|re| re.is_match(&text))
}

/// Step types agy answers a tool call with: `GENERIC` in the CLI, the typed ones in other
/// Antigravity builds (upstream `RESULT_TYPES`).
fn is_result_step(step_type: &str) -> bool {
    matches!(
        step_type,
        "GENERIC" | "RUN_COMMAND" | "VIEW_FILE" | "CODE_ACTION" | "LIST_DIRECTORY"
    )
}

/// One finished tool call: an entry of a `PLANNER_RESPONSE` step's `tool_calls` paired with
/// the `GENERIC` step that answered it. agy writes the k results of a step right after it,
/// in call order, and gives them no ids, so `id` is synthesized from the step.
#[derive(Debug, Clone, PartialEq)]
pub struct RawToolUse {
    pub id: String,
    pub name: String,
    pub input: Value,
    pub output: String,
    pub failed: bool,
    /// The result was still running when agy wrote it, as for a backgrounded command.
    pub running: bool,
}

/// Upper bound for any captured string. Codex and Claude Code send text verbatim and leave
/// large tool output to the server, which externalizes it; this only stops pathological
/// payloads.
pub const MAX_CAPTURE_CHARS: usize = 1_000_000;

/// Incremental batch of turns and updated file byte cursor read from `transcript.jsonl`.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscriptDelta {
    /// The last user message before the cursor, to which the first turns belong unless they
    /// start with a new one. After a rewind it can be one that no run has read.
    pub message_before: Option<LatestUserTurn>,
    pub turns: Vec<RawTranscriptTurn>,
    /// Where the turns start; everything before was read by an earlier run.
    pub start_offset: u64,
    pub new_byte_offset: u64,
}

fn compiled_regex(
    slot: &'static OnceLock<Option<Regex>>,
    pattern: &'static str,
) -> Option<&'static Regex> {
    slot.get_or_init(|| Regex::new(pattern).ok()).as_ref()
}

fn replace_tag_pattern(
    input: &str,
    slot: &'static OnceLock<Option<Regex>>,
    pattern: &'static str,
) -> String {
    match compiled_regex(slot, pattern) {
        Some(re) => re.replace_all(input, "").into_owned(),
        None => input.to_string(),
    }
}

fn re_user_request_unwrap() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    compiled_regex(&RE, r"(?is)<user_request\b[^>]*>(.*?)</user_request>")
}

/// Strips injected `OpenViking` XML blocks (`<openviking-context>`, `<openviking-session>`,
/// `<available-skills>`) and Antigravity system metadata wrappers from text.
#[must_use]
pub fn strip_injected_blocks(raw: &str) -> String {
    static RE_OV_CONTEXT: OnceLock<Option<Regex>> = OnceLock::new();
    static RE_RELEVANT_MEMORIES: OnceLock<Option<Regex>> = OnceLock::new();
    static RE_OV_SESSION: OnceLock<Option<Regex>> = OnceLock::new();
    static RE_AVAILABLE_SKILLS: OnceLock<Option<Regex>> = OnceLock::new();
    static RE_ADDITIONAL_METADATA: OnceLock<Option<Regex>> = OnceLock::new();
    static RE_USER_SETTINGS_CHANGE: OnceLock<Option<Regex>> = OnceLock::new();

    let mut cleaned = replace_tag_pattern(
        raw,
        &RE_OV_CONTEXT,
        r"(?is)<openviking-context\b[^>]*>.*?</openviking-context>",
    );
    // The legacy wrapper other OpenViking plugins inject (upstream `sanitizeCapturedText`).
    cleaned = replace_tag_pattern(
        &cleaned,
        &RE_RELEVANT_MEMORIES,
        r"(?is)<relevant-memor(?:y|ies)\b[^>]*>.*?</relevant-memor(?:y|ies)>",
    );
    cleaned = replace_tag_pattern(
        &cleaned,
        &RE_OV_SESSION,
        r"(?is)<openviking-session\b[^>]*>.*?</openviking-session>",
    );
    cleaned = replace_tag_pattern(
        &cleaned,
        &RE_AVAILABLE_SKILLS,
        r"(?is)<available-skills\b[^>]*>.*?</available-skills>",
    );
    cleaned = replace_tag_pattern(
        &cleaned,
        &RE_ADDITIONAL_METADATA,
        r"(?is)<additional_metadata\b[^>]*>.*?</additional_metadata>",
    );
    cleaned = replace_tag_pattern(
        &cleaned,
        &RE_USER_SETTINGS_CHANGE,
        r"(?is)<user_settings_change\b[^>]*>.*?</user_settings_change>",
    );
    if let Some(re) = re_user_request_unwrap() {
        if let Some(caps) = re.captures(&cleaned) {
            if let Some(inner) = caps.get(1) {
                let rest = re.replace_all(&cleaned, "");
                if rest.trim().is_empty() {
                    cleaned = inner.as_str().to_string();
                } else {
                    let inner_trimmed = inner.as_str().trim();
                    let rest_trimmed = rest.trim();
                    cleaned = format!("{inner_trimmed}\n{rest_trimmed}");
                }
            }
        }
    }

    cleaned.trim().to_string()
}

/// Keeps the head and tail of an oversized string around a visible marker.
#[must_use]
pub fn truncate_middle(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let head = max_chars / 4 * 3;
    let tail = max_chars - head;
    let omitted = count - head - tail;
    let head_text: String = text.chars().take(head).collect();
    let tail_text: String = text.chars().skip(count - tail).collect();
    format!("{head_text}\n[… {omitted} characters omitted by ov-agy …]\n{tail_text}")
}

/// Turns one transcript turn into message parts, or `None` when nothing is left to send.
///
/// NUL characters and injected `OpenViking` blocks are stripped from the text first. Only the
/// text decides keep or drop (`d`/`k` rules), and a turn dropped on its text takes its tool
/// calls with it; tool inputs and outputs get the `s` substitutions. `redactor` then removes
/// credentials from the text and from every tool input and output, before anything is cut to
/// size, so a key block is never split around the cut.
#[must_use]
pub fn shape_turn_parts(
    turn: &RawTranscriptTurn,
    capture_filters: &[CompiledFilter],
    tool_max_chars: usize,
    include_tools: bool,
    redactor: &Redactor,
) -> Option<Vec<OvMessagePart>> {
    let mut parts = Vec::new();
    let stripped = strip_injected_blocks(&strip_nul(&turn.text));
    if !stripped.is_empty() {
        let verdict = config::apply_input_filters(&stripped, capture_filters, &turn.role);
        if verdict.dropped {
            return None;
        }
        if !verdict.text.is_empty() {
            parts.push(OvMessagePart::new_text(truncate_middle(
                &redactor.redact(&verdict.text),
                MAX_CAPTURE_CHARS,
            )));
        }
    }
    if include_tools {
        for tool in &turn.tools {
            let output = truncate_middle(
                &config::apply_substitutions(
                    &redactor.redact(&strip_nul(&tool.output)),
                    capture_filters,
                    &turn.role,
                ),
                tool_max_chars,
            );
            let input = redactor.redact_value(&strip_nul_value(&tool.input));
            parts.push(OvMessagePart::Tool {
                tool_id: Some(tool.id.clone()),
                tool_name: tool.name.clone(),
                tool_status: if tool.failed {
                    "error"
                } else if tool.running {
                    "running"
                } else {
                    "completed"
                }
                .to_string(),
                tool_input: Some(shape_tool_value(
                    &input,
                    capture_filters,
                    &turn.role,
                    tool_max_chars,
                )),
                tool_output: (!output.trim().is_empty()).then_some(output),
            });
        }
    }
    (!parts.is_empty()).then_some(parts)
}

/// `text` without NUL characters, which the server's database refuses to store.
fn strip_nul(text: &str) -> Cow<'_, str> {
    if text.contains('\0') {
        Cow::Owned(text.replace('\0', ""))
    } else {
        Cow::Borrowed(text)
    }
}

fn strip_nul_value(value: &Value) -> Value {
    match value {
        Value::String(s) => Value::String(strip_nul(s).into_owned()),
        Value::Array(items) => Value::Array(items.iter().map(strip_nul_value).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (strip_nul(k).into_owned(), strip_nul_value(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn shape_tool_value(value: &Value, filters: &[CompiledFilter], role: &str, max: usize) -> Value {
    match value {
        Value::String(s) => Value::String(truncate_middle(
            &config::apply_substitutions(s, filters, role),
            max,
        )),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| shape_tool_value(item, filters, role, max))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), shape_tool_value(v, filters, role, max)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// How far back from the end of the transcript to look for a compaction.
const CHECKPOINT_SCAN_BYTES: u64 = 512 * 1024;

/// Step index of the newest compaction `CHECKPOINT` near the end of the transcript. agy appends
/// one when it compacts; the next `PreInvocation` sees it at the tail. Only lines that mention
/// `CHECKPOINT` are parsed, so this stays cheap on every model call.
#[must_use]
pub fn latest_checkpoint_step(path: &Path) -> Option<u64> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(CHECKPOINT_SCAN_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    if start > 0 {
        // The first line is probably cut in the middle.
        reader.read_until(b'\n', &mut line).ok()?;
    }
    let mut newest = None;
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).ok()? == 0 {
            break;
        }
        if !line.windows(10).any(|w| w == b"CHECKPOINT") {
            continue;
        }
        let Ok(record) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if record["type"] == "CHECKPOINT" {
            if let Some(step) = record["step_index"].as_u64() {
                newest = Some(newest.map_or(step, |n: u64| n.max(step)));
            }
        }
    }
    newest
}

/// A `run_command` call that ended with a non-zero exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedCommand {
    pub command: String,
    pub exit_code: i64,
    pub output: String,
}

/// A `SKILL.md` that a tool call read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenedSkill {
    /// The folder of the file, which has the name of the skill.
    pub folder: String,
    /// What the call returned of the file.
    pub text: String,
}

/// What the end of the transcript says about the newest model step.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewestStep {
    /// The highest step index written, which tells whether the transcript lags behind agy.
    pub last_step: Option<u64>,
    /// The commands of the newest model step that failed, in call order.
    pub failed_commands: Vec<FailedCommand>,
    /// The skills whose files the newest model step read, in call order.
    pub opened_skills: Vec<OpenedSkill>,
}

/// Reads the newest `PLANNER_RESPONSE` before `before_step` with the results of its tool calls,
/// from the last `64 KiB` or, when large results fill those, the last `2 MiB`. `None` when the
/// file cannot be read.
#[must_use]
pub fn newest_model_step(path: &Path, before_step: Option<u64>) -> Option<NewestStep> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let mut newest = NewestStep::default();
    for window in [TAIL_SEEK_WINDOW_BYTES, MAX_TAIL_SCAN_BYTES] {
        let start = len.saturating_sub(window);
        file.seek(SeekFrom::Start(start)).ok()?;
        let mut reader = BufReader::new(&mut file);
        let mut line = Vec::new();
        if start > 0 {
            // The first line is probably cut in the middle.
            reader.read_until(b'\n', &mut line).ok()?;
        }
        let mut found = false;
        let mut step = None;
        loop {
            line.clear();
            reader.read_until(b'\n', &mut line).ok()?;
            // agy is still writing a line without a newline.
            if line.last() != Some(&b'\n') {
                break;
            }
            let Ok(record) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            let index = record["step_index"].as_u64();
            if before_step
                .zip(index)
                .is_some_and(|(limit, step)| limit > 0 && step >= limit)
            {
                continue;
            }
            newest.last_step = newest.last_step.max(index);
            let step_type = record["type"].as_str().unwrap_or_default();
            if step_type == "PLANNER_RESPONSE" {
                found = true;
                step = PendingStep::from_record(&record, 0);
            } else if is_result_step(step_type) {
                if let Some(step) = step.as_mut() {
                    step.answer(&record);
                }
            }
        }
        if found || start == 0 {
            if let Some(step) = step {
                newest.failed_commands = step.failed_commands();
                newest.opened_skills = step.opened_skills();
            }
            break;
        }
    }
    Some(newest)
}

/// The exit code and the output of a finished command. agy states a non-zero code as
/// `Command exited with code N.` above the line `Command output:`, and newer versions add an
/// integer `exit_code` to the record. A command can print the same sentence, so only the lines
/// above its output count.
fn command_outcome(record: &Value) -> Option<(i64, &str)> {
    let content = record["content"].as_str().unwrap_or_default();
    let mut stated = None;
    let mut output = "";
    let mut read = 0;
    for line in content.split_inclusive('\n') {
        read += line.len();
        let line = line.trim_end();
        if line == "Command output:" {
            output = &content[read..];
            break;
        }
        if let Some((code, _)) = line
            .strip_prefix("Command exited with code ")
            .and_then(|rest| rest.split_once('.'))
        {
            stated = stated.or(code.parse().ok());
        }
    }
    let exit_code = record["exit_code"].as_i64().or(stated)?;
    Some((exit_code, output))
}

/// Seeks to the trailing `64 KiB` of `transcript.jsonl` (expanding up to `2 MiB` when a large
/// intermediate tool output exceeds `64 KiB`) to extract the latest user message and its exact
/// byte offset in the transcript file.
#[must_use]
pub fn extract_latest_user_turn_tail(
    path: &Path,
    before_step: Option<u64>,
) -> Option<LatestUserTurn> {
    latest_user_turn_within(path, u64::MAX, before_step)
}

/// The latest user message in the first `end` bytes of the transcript.
fn latest_user_turn_within(
    path: &Path,
    end: u64,
    before_step: Option<u64>,
) -> Option<LatestUserTurn> {
    let mut file = File::open(path).ok()?;
    let end = file.metadata().ok()?.len().min(end);
    if end == 0 {
        return None;
    }

    for window in [TAIL_SEEK_WINDOW_BYTES, MAX_TAIL_SCAN_BYTES] {
        if let Some(found) = scan_latest_user_turn_in_window(&mut file, end, window, before_step) {
            return Some(found);
        }
        if end <= window {
            break;
        }
    }

    None
}

fn scan_latest_user_turn_in_window(
    file: &mut File,
    end: u64,
    window_bytes: u64,
    before_step: Option<u64>,
) -> Option<LatestUserTurn> {
    let seek_start = end.saturating_sub(window_bytes);
    file.seek(SeekFrom::Start(seek_start)).ok()?;

    let mut buf = Vec::with_capacity((end - seek_start) as usize);
    file.take(end - seek_start).read_to_end(&mut buf).ok()?;

    // Align cleanly on a complete JSONL record boundary when seeking mid-file.
    let slice_offset = if seek_start > 0 {
        let nl_idx = buf.iter().position(|&b| b == b'\n')?;
        nl_idx + 1
    } else {
        0
    };

    let mut cursor = slice_offset;
    let mut latest: Option<LatestUserTurn> = None;

    while cursor < buf.len() {
        let line_start = cursor;
        let next_nl = buf[cursor..].iter().position(|&b| b == b'\n');
        let line_end = if let Some(rel) = next_nl {
            cursor += rel + 1;
            line_start + rel
        } else {
            cursor = buf.len();
            buf.len()
        };

        let line_bytes = &buf[line_start..line_end];
        let Ok(line_str) = std::str::from_utf8(line_bytes) else {
            continue;
        };
        let trimmed = line_str.trim();
        if trimmed.is_empty() {
            continue;
        }

        let Ok(record) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let step_index = record["step_index"].as_u64();
        if before_step
            .zip(step_index)
            .is_some_and(|(limit, step)| limit > 0 && step >= limit)
        {
            break;
        }
        if let Some(ref mut user) = latest {
            user.answered |= record["source"] == "MODEL";
            user.last_step = step_index.or(user.last_step);
        }
        if let Some(turn) = parse_transcript_record(&record) {
            if turn.role == "user" {
                let cleaned = strip_injected_blocks(&turn.text);
                if !cleaned.is_empty() {
                    latest = Some(LatestUserTurn {
                        byte_offset: seek_start + (line_start as u64),
                        text: cleaned,
                        step_index,
                        answered: false,
                        truncated: is_shortened(&record),
                        last_step: step_index,
                    });
                }
            }
        }
    }

    latest
}

/// Whether agy cut the end of this record's text off.
fn is_shortened(record: &Value) -> bool {
    record["truncated_fields"]
        .as_array()
        .is_some_and(|fields| fields.iter().any(|field| field == "content"))
}

/// Both host transcripts enumerate the same steps. Byte offsets differ if a field was shortened.
pub fn preferred_transcript(path: &Path) -> PathBuf {
    let full = path.with_file_name("transcript_full.jsonl");
    if path
        .file_name()
        .is_some_and(|name| name == "transcript.jsonl")
        && full.is_file()
    {
        full
    } else {
        path.to_owned()
    }
}

/// Map an old byte cursor between the short and full serializations at a record boundary.
pub fn translate_cursor(old: &Path, new: &Path, offset: u64) -> Result<u64> {
    let old_file = File::open(old)?;
    let mut previous = BufReader::new(old_file.take(offset));
    let mut next = BufReader::new(File::open(new)?);
    let mut buf = Vec::new();
    let mut new_offset = 0;
    while previous.read_until(b'\n', &mut buf)? > 0 {
        buf.clear();
        let size = next.read_until(b'\n', &mut buf)?;
        anyhow::ensure!(
            size > 0,
            "full transcript has not caught up with saved cursor"
        );
        new_offset += size as u64;
        buf.clear();
    }
    Ok(new_offset)
}

/// Reads finished transcript records and leaves an in-progress message for the next Stop.
///
/// With `flush_pending`, which a finalizing worker sets once the file has stopped changing,
/// a step still waiting for tool results at the end of the file is emitted with the results
/// it has: agy will not write the missing ones after a cancelled turn.
///
/// A shortened user message may have lost its private marker. The `PreInvocation` hook, which
/// sees the whole message, stores what it finds before the model starts, so such a message is
/// left for the next run until a step of the model follows it.
pub fn read_new_turns_from_offset(
    path: &Path,
    start_offset: u64,
    flush_pending: bool,
) -> Result<TranscriptDelta> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    // A cursor past the end means agy dropped records already read: a rolled-back append that
    // a release before 0.3.1 had consumed, or a rewind. What is left was read, so resume after
    // its last complete record instead of sending the conversation again from the top. After a
    // rewind the cursor can also stand inside a record that agy wrote later; that one is new.
    let effective_start = last_record_end(&mut file, start_offset.min(file_len))?;
    let message_before = latest_user_turn_within(path, effective_start, None);
    let (turns, new_byte_offset) = read_turns(file, effective_start, u64::MAX, flush_pending)?;
    Ok(TranscriptDelta {
        message_before,
        turns,
        start_offset: effective_start,
        new_byte_offset,
    })
}

/// The turns between two offsets of the transcript, the first of them the start of a record, and
/// where the next run goes on.
fn read_turns(
    mut file: File,
    start: u64,
    end: u64,
    flush_pending: bool,
) -> Result<(Vec<RawTranscriptTurn>, u64)> {
    file.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::new(file.take(end.saturating_sub(start)));
    let mut line_buf = Vec::new();
    let mut turns = Vec::new();
    // `consumed` counts every byte read; `committed` stops before a step whose tool results
    // are not all written yet, so the next run reads that step again together with them.
    let mut consumed = 0u64;
    let mut committed = 0u64;
    let mut pending: Option<PendingStep> = None;
    // `committed` before a shortened user message that no step of the model follows yet.
    let mut unconfirmed: Option<u64> = None;

    loop {
        line_buf.clear();
        let bytes_read = reader.read_until(b'\n', &mut line_buf)?;
        // agy ends every record with a newline. A line without one is still being written,
        // or is a failed append that agy rolls back (CLI 1.5.26, desktop app 2.39.0). Reading
        // it would leave the cursor past the end of the rolled-back file, and a cursor past
        // the end restarts capture from offset 0.
        if bytes_read == 0 || line_buf.last() != Some(&b'\n') {
            break;
        }

        let Ok(record) = serde_json::from_slice::<Value>(&line_buf) else {
            consumed += bytes_read as u64;
            if pending.is_none() {
                committed = consumed;
            }
            continue;
        };
        let step_type = record["type"].as_str().unwrap_or_default();

        if let Some(step) = pending.as_mut() {
            if is_result_step(step_type) {
                // agy writes each step once. A backgrounded `run_command` stays `RUNNING`
                // forever while the conversation moves on, so a running result is final once
                // anything follows it; only the last record of the file may still change.
                if is_in_progress(&record) && !flush_pending && reader.fill_buf()?.is_empty() {
                    break;
                }
                step.answer(&record);
                consumed += bytes_read as u64;
                if step.results.len() == step.calls.len() {
                    turns.extend(pending.take().and_then(PendingStep::into_turn));
                    committed = consumed;
                }
                continue;
            }
            if !matches!(step_type, "USER_INPUT" | "PLANNER_RESPONSE") {
                consumed += bytes_read as u64;
                continue;
            }
            // The host moved on without answering every call, as in a cancelled turn.
            turns.extend(pending.take().and_then(PendingStep::into_turn));
            committed = consumed;
        }

        let capture_step = step_type == "PLANNER_RESPONSE"
            || (step_type == "USER_INPUT"
                && record["source"]
                    .as_str()
                    .is_none_or(|s| s == "USER_EXPLICIT"));
        if capture_step && is_in_progress(&record) {
            break;
        }
        if step_type == "PLANNER_RESPONSE" {
            unconfirmed = None;
        }
        if step_type == "PLANNER_RESPONSE" && is_done(&record) {
            if let Some(step) = PendingStep::from_record(&record, start + consumed) {
                pending = Some(step);
                consumed += bytes_read as u64;
                continue;
            }
        }
        if let Some(turn) = parse_transcript_record(&record) {
            unconfirmed = (turn.role == "user" && is_shortened(&record)).then_some(committed);
            turns.push(turn);
        }
        consumed += bytes_read as u64;
        committed = consumed;
    }

    if flush_pending {
        if let Some(step) = pending.take() {
            turns.extend(step.into_turn());
            committed = consumed;
        }
    } else if let Some(before) = unconfirmed {
        turns.pop();
        committed = before;
    }

    Ok((turns, start + committed))
}

/// What the last `2 MiB` before `end` say, for a redactor to learn from; empty when the transcript
/// cannot be read.
#[must_use]
pub fn turns_before(path: &Path, end: u64) -> Vec<RawTranscriptTurn> {
    let read = || -> Result<_> {
        let mut file = File::open(path)?;
        let end = file.metadata()?.len().min(end);
        let start = last_record_end(&mut file, end.saturating_sub(MAX_TAIL_SCAN_BYTES))?;
        read_turns(file, start, end, true)
    };
    read().map(|(turns, _)| turns).unwrap_or_default()
}

/// Teaches `redactor` the credentials that `turns` reveal. `prompt_open` says whether the output
/// before them ends with a password prompt, and then whether the last one here does; the model can
/// ask the user for the password before it answers one. Returns the calls that typed a password,
/// as the index of the turn and that of the call.
pub fn learn_credentials(
    redactor: &mut Redactor,
    turns: &[RawTranscriptTurn],
    prompt_open: &mut bool,
) -> Vec<(usize, usize)> {
    let mut typed = Vec::new();
    for (turn_idx, turn) in turns.iter().enumerate() {
        redactor.learn(&turn.text);
        for (tool_idx, tool) in turn.tools.iter().enumerate() {
            if redactor.learn_tool(&tool.name, Some(&tool.input), &tool.output, prompt_open) {
                typed.push((turn_idx, tool_idx));
            }
        }
    }
    typed
}

/// The redactor for a search query, and whether the last command waits for a password. Like the
/// capture, the redactor knows what the conversation has revealed, so a password goes from the
/// query although nothing in there says that it is one.
#[must_use]
pub fn query_redactor(cfg: &ResolvedConfig, path: Option<&Path>) -> (Redactor, bool) {
    let mut redactor = Redactor::new(cfg);
    let mut prompt_open = false;
    if let Some(path) = path.filter(|_| redactor.enabled()) {
        let turns = turns_before(&preferred_transcript(path), u64::MAX);
        learn_credentials(&mut redactor, &turns, &mut prompt_open);
    }
    (redactor, prompt_open)
}

/// The offset just past the last newline at or before `len`, or 0 when there is none.
fn last_record_end(file: &mut File, len: u64) -> std::io::Result<u64> {
    const CHUNK: u64 = 64 * 1024;
    let mut buf = Vec::new();
    let mut end = len;
    while end > 0 {
        let start = end.saturating_sub(CHUNK);
        buf.resize(usize::try_from(end - start).unwrap_or_default(), 0);
        file.seek(SeekFrom::Start(start))?;
        file.read_exact(&mut buf)?;
        if let Some(newline) = buf.iter().rposition(|&byte| byte == b'\n') {
            return Ok(start + newline as u64 + 1);
        }
        end = start;
    }
    Ok(0)
}

fn is_in_progress(record: &Value) -> bool {
    matches!(
        record["status"].as_str(),
        Some("PENDING" | "QUEUED" | "WAITING" | "RUNNING" | "GENERATING")
    )
}

fn is_done(record: &Value) -> bool {
    record["status"]
        .as_str()
        .is_none_or(|status| status == "DONE")
}

/// A `PLANNER_RESPONSE` step waiting for the results of its tool calls.
struct PendingStep {
    step_index: Option<u64>,
    created_at: Option<String>,
    text: String,
    calls: Vec<PendingCall>,
    /// Results as agy wrote them, with their step indexes. They are mapped to calls when the
    /// turn closes: a call that fails at once (`INVALID`) is often written before the others.
    results: Vec<(Option<u64>, Value)>,
}

struct PendingCall {
    id: String,
    name: String,
    input: Value,
    /// `finish` ends the turn; its `result` is already part of the text.
    emit: bool,
}

impl PendingStep {
    fn from_record(record: &Value, offset: u64) -> Option<Self> {
        let calls = record["tool_calls"].as_array().filter(|c| !c.is_empty())?;
        let step_index = record["step_index"].as_u64();
        let step = step_index.map_or_else(|| format!("b{offset}"), |i| i.to_string());
        let mut text = record
            .as_object()
            .and_then(extract_text_from_record)
            .unwrap_or_default();
        let mut pending_calls = Vec::with_capacity(calls.len());
        for (index, call) in calls.iter().enumerate() {
            let name = call["name"].as_str().unwrap_or("tool");
            let args = call.get("args").cloned().unwrap_or(Value::Null);
            let id = format!("agy-{step}-{index}");
            if name == "finish" {
                if let Some(result) = finish_result_text(&args) {
                    if !text.is_empty() {
                        text.push_str("\n\n");
                    }
                    text.push_str(&result);
                }
                pending_calls.push(PendingCall {
                    id,
                    name: name.to_string(),
                    input: Value::Null,
                    emit: false,
                });
                continue;
            }
            let (name, input) = if name == "call_mcp_tool" {
                mcp_tool_identity(&args)
            } else {
                (name.to_string(), args)
            };
            pending_calls.push(PendingCall {
                id,
                name,
                input,
                emit: true,
            });
        }
        Some(Self {
            step_index,
            created_at: record["created_at"].as_str().map(str::to_string),
            text,
            calls: pending_calls,
            results: Vec::new(),
        })
    }

    fn answer(&mut self, record: &Value) {
        if self.results.len() < self.calls.len() {
            self.results
                .push((record["step_index"].as_u64(), record.clone()));
        }
    }

    /// Call `i` of a step at index `p` is answered by step `p + 1 + i`; results without a
    /// usable index fill the calls left over, in step order.
    fn paired_results(&self) -> Vec<Option<&Value>> {
        let mut slots: Vec<Option<&Value>> = vec![None; self.calls.len()];
        let mut leftovers = Vec::new();
        for (index, record) in &self.results {
            let position = match (self.step_index, index) {
                (Some(step), Some(result)) if *result > step => {
                    usize::try_from(result - step - 1).ok()
                }
                _ => None,
            };
            match position {
                Some(p) if p < slots.len() && slots[p].is_none() => slots[p] = Some(record),
                _ => leftovers.push((*index, record)),
            }
        }
        leftovers.sort_by_key(|(index, _)| index.unwrap_or(u64::MAX));
        let mut rest = leftovers.into_iter();
        for slot in slots.iter_mut().filter(|slot| slot.is_none()) {
            match rest.next() {
                Some((_, record)) => *slot = Some(record),
                None => break,
            }
        }
        slots
    }

    /// The `run_command` calls that ran and ended with a non-zero exit code.
    fn failed_commands(&self) -> Vec<FailedCommand> {
        self.calls
            .iter()
            .zip(self.paired_results())
            .filter(|(call, _)| call.name == "run_command")
            .filter_map(|(call, record)| {
                // Any other status says how the tool ended, not the command.
                let (exit_code, output) = command_outcome(record.filter(|r| is_done(r))?)?;
                (exit_code != 0).then(|| FailedCommand {
                    command: call.input["CommandLine"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string(),
                    exit_code,
                    output: output.to_string(),
                })
            })
            .collect()
    }

    /// The skills whose files the calls of the step read, in call order.
    fn opened_skills(&self) -> Vec<OpenedSkill> {
        self.calls
            .iter()
            .zip(self.paired_results())
            .filter_map(|(call, record)| Some(skills_read(call, record?)))
            .flatten()
            .collect()
    }

    fn into_turn(self) -> Option<RawTranscriptTurn> {
        let tools: Vec<RawToolUse> = self
            .calls
            .iter()
            .zip(self.paired_results())
            .filter(|(call, _)| call.emit)
            .filter_map(|(call, record)| record.map(|record| tool_use(call, record)))
            .collect();
        if self.text.trim().is_empty() && tools.is_empty() {
            return None;
        }
        Some(RawTranscriptTurn {
            role: "assistant".to_string(),
            text: self.text,
            tools,
            step_index: self.step_index,
            created_at: self.created_at,
            private: false,
        })
    }
}

/// The files that a call reads: a local one, or one or several in `OpenViking`.
fn files_read(call: &PendingCall) -> Vec<&str> {
    let keys = match call.name.as_str() {
        "read_file" | "view_file" => ["Path", "AbsolutePath"],
        "read" => ["uri", "uris"],
        _ => return Vec::new(),
    };
    let mut files = Vec::new();
    for key in keys {
        match &call.input[key] {
            Value::Array(several) => files.extend(several.iter().filter_map(Value::as_str)),
            one => files.extend(one.as_str()),
        }
    }
    files
}

/// The folder of a skill's file: `deploy` of `/work/skills/deploy/SKILL.md`. `None` for any other
/// file, and for one in `OpenViking` that is in no `skills` folder.
fn skill_folder(file: &str) -> Option<&str> {
    let mut parts = file.rsplit(['/', '\\']);
    let (name, folder) = (parts.next()?, parts.next().unwrap_or_default());
    let is_skill = !file.starts_with("viking://") || parts.next() == Some("skills");
    (name == "SKILL.md" && is_skill).then_some(folder)
}

/// The skills whose files a call has read without an error, and what its result shows of each.
fn skills_read(call: &PendingCall, record: &Value) -> Vec<OpenedSkill> {
    let files = files_read(call);
    let skills: Vec<_> = files
        .iter()
        .filter_map(|file| Some((file, skill_folder(file)?)))
        .collect();
    if skills.is_empty() {
        return Vec::new();
    }
    let result = tool_use(call, record);
    if result.failed || result.running {
        return Vec::new();
    }
    let text_of = |file: &str| {
        if files.len() == 1 {
            return Some(result.output.as_str());
        }
        // The server puts a line with the address above the text of each file, or above what
        // went wrong with it.
        let (_, text) = result.output.split_once(&format!("=== {file} ===\n"))?;
        Some(text).filter(|text| text.starts_with("---"))
    };
    skills
        .into_iter()
        .filter_map(|(file, folder)| {
            Some(OpenedSkill {
                folder: folder.to_string(),
                text: text_of(file)?.to_string(),
            })
        })
        .collect()
}

/// A result step as the call's outcome: running (a backgrounded command), failed (any terminal
/// status other than `DONE`, such as `ERROR`, `CANCELED` or `INVALID`), or completed.
fn tool_use(call: &PendingCall, record: &Value) -> RawToolUse {
    let running = is_in_progress(record);
    let failed = !running
        && (record["status"].as_str().is_some_and(|s| s != "DONE")
            || record["error"]
                .as_str()
                .is_some_and(|e| !e.trim().is_empty()));
    let body = strip_step_timestamps(record["content"].as_str().unwrap_or_default());
    let output = if body.trim().is_empty() {
        record["error"].as_str().unwrap_or_default().to_string()
    } else {
        body
    };
    RawToolUse {
        id: call.id.clone(),
        name: call.name.clone(),
        input: call.input.clone(),
        output,
        failed,
        running,
    }
}

/// `finish(result=...)` carries the final answer of structured-output and subagent runs,
/// which write no other text.
fn finish_result_text(args: &Value) -> Option<String> {
    match args.get("result")? {
        Value::Null => None,
        Value::String(s) => (!s.trim().is_empty()).then(|| s.trim().to_string()),
        other => serde_json::to_string_pretty(other).ok(),
    }
}

/// `call_mcp_tool` wraps every MCP call. `OpenViking`'s own tools keep their bare names
/// (`find`, `read`, ...) so the server recognizes them; other servers are prefixed.
fn mcp_tool_identity(args: &Value) -> (String, Value) {
    let server = args["ServerName"].as_str().unwrap_or_default();
    let tool = args["ToolName"].as_str().unwrap_or("call_mcp_tool");
    let input = args
        .get("Arguments")
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let name = if server.is_empty() || server.to_ascii_lowercase().contains("openviking") {
        tool.to_string()
    } else {
        format!("{server}/{tool}")
    };
    (name, input)
}

/// `GENERIC` results start with `Created At:` / `Completed At:` lines before the output.
fn strip_step_timestamps(content: &str) -> String {
    let mut rest = content;
    loop {
        let line_end = rest.find('\n').unwrap_or(rest.len());
        let line = rest[..line_end].trim();
        if line.starts_with("Created At:") || line.starts_with("Completed At:") {
            rest = rest.get(line_end + 1..).unwrap_or_default();
        } else {
            return rest.trim().to_string();
        }
    }
}

fn parse_transcript_record(obj: &Value) -> Option<RawTranscriptTurn> {
    if obj["status"]
        .as_str()
        .is_some_and(|status| status != "DONE")
    {
        return None;
    }
    let map = obj.as_object()?;

    if let Some(source) = map.get("source").and_then(Value::as_str) {
        if source.eq_ignore_ascii_case("SYSTEM") {
            return None;
        }
    }

    if let Some(step_type) = map.get("type").and_then(Value::as_str) {
        match step_type {
            "USER_INPUT" => {
                if map
                    .get("source")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s != "USER_EXPLICIT")
                {
                    return None;
                }
                let text = extract_text_from_record(map)?;
                return Some(RawTranscriptTurn {
                    role: "user".to_string(),
                    text,
                    tools: Vec::new(),
                    step_index: map.get("step_index").and_then(Value::as_u64),
                    created_at: map
                        .get("created_at")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    private: false,
                });
            }
            "PLANNER_RESPONSE" => {
                let text = extract_text_from_record(map)?;
                return Some(RawTranscriptTurn {
                    role: "assistant".to_string(),
                    text,
                    tools: Vec::new(),
                    step_index: map.get("step_index").and_then(Value::as_u64),
                    created_at: map
                        .get("created_at")
                        .and_then(Value::as_str)
                        .map(str::to_string),
                    private: false,
                });
            }
            "EPHEMERAL_MESSAGE" | "SYSTEM_MESSAGE" | "TOOL_RESULT" => return None,
            result if is_result_step(result) => return None,
            _ => {}
        }
    }

    let role_raw = map.get("role").and_then(Value::as_str).or_else(|| {
        map.get("message")
            .and_then(Value::as_object)
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
    })?;

    let normalized_role = if role_raw.eq_ignore_ascii_case("user")
        || role_raw.eq_ignore_ascii_case("human")
    {
        "user"
    } else if role_raw.eq_ignore_ascii_case("assistant") || role_raw.eq_ignore_ascii_case("model") {
        "assistant"
    } else {
        return None;
    };

    let text = extract_text_from_record(map).or_else(|| {
        map.get("message")
            .and_then(Value::as_object)
            .and_then(extract_text_from_record)
    })?;

    Some(RawTranscriptTurn {
        role: normalized_role.to_string(),
        text,
        tools: Vec::new(),
        step_index: map.get("step_index").and_then(Value::as_u64),
        created_at: map
            .get("created_at")
            .and_then(Value::as_str)
            .map(str::to_string),
        private: false,
    })
}

fn extract_text_from_record(map: &Map<String, Value>) -> Option<String> {
    if let Some(content_val) = map.get("content") {
        if let Some(s) = extract_text_from_value(content_val) {
            return Some(s);
        }
    }
    if let Some(parts_val) = map.get("parts") {
        if let Some(s) = extract_text_from_value(parts_val) {
            return Some(s);
        }
    }
    if let Some(text_val) = map.get("text") {
        if let Some(s) = extract_text_from_value(text_val) {
            return Some(s);
        }
    }
    None
}

fn extract_text_from_value(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            }
        }
        Value::Array(items) => {
            let mut segments = Vec::new();
            for item in items {
                match item {
                    Value::String(s) if !s.trim().is_empty() => {
                        segments.push(s.trim().to_string());
                    }
                    Value::Object(part_map) => {
                        let part_type = part_map
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("text");
                        if matches!(part_type, "text" | "input_text" | "output_text") {
                            if let Some(t) = part_map.get("text").and_then(Value::as_str) {
                                if !t.trim().is_empty() {
                                    segments.push(t.trim().to_string());
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            if segments.is_empty() {
                None
            } else {
                Some(segments.join("\n"))
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn strips_all_openviking_injected_blocks() {
        let dirty = "<openviking-context>\nsecret-old-memory\n</openviking-context>\n\
                     <openviking-session>healthy</openviking-session>\n\
                     <available-skills>- skill-a</available-skills>\n\
                     Actual user question about architecture.";
        let turn = RawTranscriptTurn {
            role: "user".to_string(),
            text: dirty.to_string(),
            ..RawTranscriptTurn::default()
        };
        let parts = shape_turn_parts(&turn, &[], MAX_CAPTURE_CHARS, true, &Redactor::off());
        assert_eq!(
            parts,
            Some(vec![OvMessagePart::new_text(
                "Actual user question about architecture.".to_string()
            )]),
            "all injected OpenViking tags, including old recalled context, must be stripped"
        );
    }

    #[test]
    fn tail_seek_handles_files_larger_than_64kib() {
        let mut tmp = NamedTempFile::new().expect("temp transcript file should be created");
        for i in 0..1000 {
            writeln!(
                tmp,
                r#"{{"step_index":{i},"type":"PLANNER_RESPONSE","content":"padding line {i:060}"}}"#
            )
            .expect("padding JSONL line should write");
        }
        writeln!(
            tmp,
            r#"{{"step_index":1001,"source":"USER_EXPLICIT","type":"USER_INPUT","content":"<USER_REQUEST>\nFinal tail prompt\n</USER_REQUEST>"}}"#
        )
        .expect("final user JSONL line should write");
        tmp.flush().expect("temp transcript should flush");

        let meta_len = tmp
            .as_file()
            .metadata()
            .expect("metadata should be readable")
            .len();
        assert!(
            meta_len > TAIL_SEEK_WINDOW_BYTES,
            "test fixture must exceed 64 KiB to exercise tail seeking, got {meta_len}"
        );

        let turn = extract_latest_user_turn_tail(tmp.path(), None)
            .expect("latest user turn should be found in trailing 64 KiB");
        assert_eq!(
            turn.text, "Final tail prompt",
            "tail seek should unwrap USER_REQUEST accurately"
        );
        assert!(
            turn.byte_offset > 0,
            "byte_offset should record exact file position, got {}",
            turn.byte_offset
        );
    }

    #[test]
    fn tail_seek_expands_past_large_intermediate_tool_result() {
        let mut tmp = NamedTempFile::new().expect("temp transcript file should be created");
        writeln!(
            tmp,
            r#"{{"step_index":1,"source":"USER_EXPLICIT","type":"USER_INPUT","content":"<USER_REQUEST>\nAudit large file handling\n</USER_REQUEST>"}}"#
        )
        .expect("initial user turn should write");
        tmp.flush().expect("initial user turn should flush");

        let initial_turn = extract_latest_user_turn_tail(tmp.path(), None)
            .expect("initial user turn must be found");

        // Append a > 80 KiB TOOL_RESULT line so the trailing 64 KiB window contains no USER_INPUT.
        let large_blob = "x".repeat(80 * 1024);
        writeln!(
            tmp,
            r#"{{"step_index":2,"type":"TOOL_RESULT","content":"{large_blob}"}}"#
        )
        .expect("large tool result line should write");
        tmp.flush().expect("large tool result should flush");

        let after_large_tool = extract_latest_user_turn_tail(tmp.path(), None)
            .expect("expanded tail scan must still locate prior user turn");
        assert_eq!(
            (after_large_tool.byte_offset, after_large_tool.text),
            (initial_turn.byte_offset, initial_turn.text),
            "byte_offset and text must remain identical across >64 KiB intermediate tool outputs"
        );
    }

    fn write_lines(lines: &[serde_json::Value]) -> NamedTempFile {
        let mut file = NamedTempFile::new().expect("temp transcript");
        for line in lines {
            writeln!(file, "{line}").expect("write transcript line");
        }
        file
    }

    #[test]
    fn pairs_tool_calls_with_their_generic_results_in_order() {
        use serde_json::json;
        let file = write_lines(&[
            json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"<USER_REQUEST>\nFix the build\n</USER_REQUEST>"}),
            json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"Checking.","tool_calls":[
                {"name":"read_file","args":{"Path":"/repo/Cargo.toml"}},
                {"name":"call_mcp_tool","args":{"ServerName":"openviking_openviking","ToolName":"find","Arguments":{"query":"build"}}},
                {"name":"call_mcp_tool","args":{"ServerName":"codebase-memory-mcp","ToolName":"search_code","Arguments":{"q":"main"}}}
            ]}),
            json!({"step_index":2,"type":"GENERIC","status":"DONE","content":"Created At: 2026-11-24T22:37:06+08:00\nCompleted At: 2026-11-24T22:37:13+08:00\n[package]\nname = \"demo\""}),
            json!({"step_index":3,"type":"GENERIC","status":"DONE","content":"Created At: x\nCompleted At: y\nCreated At: x\nCompleted At: y\nresult: 2 hits"}),
            json!({"step_index":4,"type":"GENERIC","status":"ERROR","error":"boom","content":"Created At: x\nCompleted At: y\nEncountered error in step execution: boom"}),
            json!({"step_index":5,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"name":"finish","args":{"result":{"fixed":true}}}]}),
            json!({"step_index":6,"type":"GENERIC","status":"DONE","content":"Created At: x\nCompleted At: y\nok"}),
        ]);
        let delta = read_new_turns_from_offset(file.path(), 0, false).expect("read transcript");
        assert_eq!(
            delta.new_byte_offset,
            std::fs::metadata(file.path()).unwrap().len()
        );
        assert_eq!(delta.turns.len(), 3, "{:#?}", delta.turns);

        let tools = &delta.turns[1].tools;
        assert_eq!(delta.turns[1].text, "Checking.");
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names,
            ["read_file", "find", "codebase-memory-mcp/search_code"]
        );
        assert_eq!(tools[0].id, "agy-1-0");
        assert_eq!(tools[0].output, "[package]\nname = \"demo\"");
        assert_eq!(tools[1].input, json!({"query":"build"}));
        assert_eq!(tools[1].output, "result: 2 hits");
        assert!(tools[2].failed);
        assert_eq!(tools[2].output, "Encountered error in step execution: boom");

        let finish = &delta.turns[2];
        assert!(
            finish.tools.is_empty(),
            "finish is control flow, not a tool part"
        );
        assert!(finish.text.contains("\"fixed\": true"), "{}", finish.text);
    }

    #[test]
    fn results_written_out_of_order_pair_by_step_index() {
        use serde_json::json;
        // Seen in real transcripts: a call that fails at once (`INVALID`) has its result
        // written before the results of the calls listed ahead of it.
        let file = write_lines(&[
            json!({"step_index":41,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-01T09:00:00Z","content":"Looking.","tool_calls":[
                {"name":"view_file","args":{"AbsolutePath":"/repo/a.rs"}},
                {"name":"list_dir","args":{"DirectoryPath":"/repo"}},
                {"name":"grep_search","args":{"Query":""}}
            ]}),
            json!({"step_index":44,"type":"GENERIC","status":"INVALID","content":"Created At: x\ninvalid arguments: Query must not be empty"}),
            json!({"step_index":42,"type":"VIEW_FILE","status":"DONE","content":"fn a() {}"}),
            json!({"step_index":43,"type":"LIST_DIRECTORY","status":"DONE","content":"a.rs"}),
            json!({"step_index":45,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"Done."}),
        ]);
        let delta = read_new_turns_from_offset(file.path(), 0, false).expect("read transcript");
        assert_eq!(delta.turns.len(), 2, "{:#?}", delta.turns);
        let turn = &delta.turns[0];
        assert_eq!(turn.step_index, Some(41));
        assert_eq!(turn.created_at.as_deref(), Some("2026-12-01T09:00:00Z"));
        let outputs: Vec<(&str, &str, bool)> = turn
            .tools
            .iter()
            .map(|t| (t.name.as_str(), t.output.as_str(), t.failed))
            .collect();
        assert_eq!(
            outputs,
            [
                ("view_file", "fn a() {}", false),
                ("list_dir", "a.rs", false),
                (
                    "grep_search",
                    "invalid arguments: Query must not be empty",
                    true
                ),
            ]
        );
    }

    #[test]
    fn the_private_marker_counts_only_on_its_own() {
        for text in [
            "#nomem",
            "#nomem帮我看看",
            "看看#nomem",
            "看看#nomem这个",
            "(#nomem)",
            "#NoMem.",
            "where is the key? #nomem",
            "line one\n#nomem\nline three",
            "，#nomem。",
            "`#nomem`/x",
            // What a Chinese input method types for `#` in its full-width mode.
            "＃nomem 帮我看看",
            "#nomemory is a word, #nomem is the marker",
            "<USER_REQUEST>\n#nomem hi\n</USER_REQUEST>\n<ADDITIONAL_METADATA>x</ADDITIONAL_METADATA>",
        ] {
            assert!(has_private_marker(text, "#nomem"), "{text}");
        }
        for text in [
            "",
            "nomem",
            "# nomem",
            "#nomemory",
            "#nomem2",
            "#nomem_",
            "#nomem-list",
            "x#nomem",
            "7#nomem",
            "_#nomem",
            "-#nomem",
            "##nomem",
            "＃＃nomem",
            "https://example.com/#nomem",
            "<openviking-context>\nnotes on #nomem\n</openviking-context>\nhi",
        ] {
            assert!(!has_private_marker(text, "#nomem"), "{text}");
        }
        assert!(has_private_marker("这条不记录，谢谢", "不记录"));
        assert!(has_private_marker("#geheim", "＃geheim"));
        assert!(has_private_marker("BITTE [Geheim]", "[geheim]"));
    }

    #[test]
    fn capture_triggers_follow_the_upstream_keywords() {
        for text in [
            "Please remember that the staging port is 8443",
            "I prefer tabs over spaces",
            "我喜欢用 Rust 写服务",
            "以后总是先跑测试",
            "reach me at dev@example.com",
            "my name is Sam",
            "I hate flaky tests",
        ] {
            assert!(has_capture_trigger(text), "{text}");
        }
        for text in [
            "run the tests",
            "fix the build on main",
            "<openviking-context>\nremember: prefers tabs\n</openviking-context>\nrun the tests",
        ] {
            assert!(!has_capture_trigger(text), "{text}");
        }
    }

    #[test]
    fn a_backgrounded_command_that_stays_running_does_not_stall_capture() {
        use serde_json::json;
        // Seen in real transcripts: 404 `RUNNING` results that agy never rewrites.
        let file = write_lines(&[
            json!({"step_index":0,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[
                {"name":"run_command","args":{"CommandLine":"cargo build","WaitMsBeforeAsync":500}}
            ]}),
            json!({"step_index":1,"type":"GENERIC","status":"RUNNING","content":"Created At: x\nCommand is running in the background"}),
            json!({"step_index":2,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"Started the build."}),
            json!({"step_index":3,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"next question"}),
        ]);
        let delta = read_new_turns_from_offset(file.path(), 0, false).expect("read transcript");
        assert_eq!(
            delta.new_byte_offset,
            std::fs::metadata(file.path()).unwrap().len(),
            "capture must continue past a result that stays running"
        );
        assert_eq!(delta.turns.len(), 3);
        assert!(delta.turns[0].tools[0].running);
        assert_eq!(
            delta.turns[0].tools[0].output,
            "Command is running in the background"
        );
        let parts = shape_turn_parts(
            &delta.turns[0],
            &[],
            MAX_CAPTURE_CHARS,
            true,
            &Redactor::off(),
        )
        .unwrap();
        assert!(matches!(
            &parts[0],
            OvMessagePart::Tool { tool_status, .. } if tool_status == "running"
        ));
    }

    #[test]
    fn a_record_without_its_newline_waits_for_the_next_read() {
        use serde_json::json;
        let first = json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"first"});
        let second = json!({"step_index":1,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"second"});
        let mut file = write_lines(std::slice::from_ref(&first));
        let first_len = format!("{first}\n").len() as u64;
        // Valid JSON, but agy may still roll it back.
        write!(file, "{second}").expect("write the unterminated record");

        for flush_pending in [false, true] {
            let delta =
                read_new_turns_from_offset(file.path(), 0, flush_pending).expect("read transcript");
            assert_eq!(delta.turns.len(), 1, "flush_pending={flush_pending}");
            assert_eq!(
                delta.new_byte_offset, first_len,
                "flush_pending={flush_pending}"
            );
        }

        writeln!(file).expect("finish the record");
        let delta =
            read_new_turns_from_offset(file.path(), first_len, false).expect("read transcript");
        assert_eq!(delta.turns.len(), 1);
        assert_eq!(
            delta.new_byte_offset,
            std::fs::metadata(file.path()).unwrap().len()
        );
    }

    #[test]
    fn a_cursor_past_the_end_resumes_after_the_last_record() {
        use serde_json::json;
        let record = |step: u64, text: &str| json!({"step_index":step,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":text});
        let mut file = write_lines(&[record(0, "first"), record(1, "second")]);
        let len = std::fs::metadata(file.path()).unwrap().len();

        // agy rolled back a record that a release before 0.3.1 had already read.
        for flush_pending in [false, true] {
            let delta = read_new_turns_from_offset(file.path(), len + 80, flush_pending)
                .expect("read transcript");
            assert_eq!(delta.turns.len(), 0, "nothing is sent again");
            assert_eq!(delta.new_byte_offset, len);
        }

        // A record longer than one scan chunk is still being written.
        write!(file, "{}", record(2, &"x".repeat(70_000))).expect("write the unterminated record");
        let delta =
            read_new_turns_from_offset(file.path(), len + 100_000, false).expect("read transcript");
        assert_eq!(delta.turns.len(), 0, "the record is not finished");
        assert_eq!(delta.new_byte_offset, len);

        writeln!(file).expect("finish the record");
        let delta = read_new_turns_from_offset(file.path(), len, false).expect("read transcript");
        assert_eq!(delta.turns.len(), 1);
    }

    /// The marker can be gone from a shortened message. The hook that saw the whole one stores
    /// what it found before the model starts, so the message waits for a step of the model.
    #[test]
    fn a_shortened_message_waits_for_the_model() {
        use serde_json::json;
        let mut user = json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"a long mess"});
        let whole = write_lines(std::slice::from_ref(&user));
        let delta = read_new_turns_from_offset(whole.path(), 0, false).unwrap();
        assert_eq!(delta.turns.len(), 1, "a whole message shows its marker");

        user["truncated_fields"] = json!(["content"]);
        let note = json!({"step_index":1,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","content":"note"});
        let file = write_lines(&[user.clone(), note.clone()]);
        let len = std::fs::metadata(file.path()).unwrap().len();
        let delta = read_new_turns_from_offset(file.path(), 0, false).unwrap();
        assert_eq!((delta.turns.len(), delta.new_byte_offset), (0, 0));
        let quiet = read_new_turns_from_offset(file.path(), 0, true).unwrap();
        assert_eq!((quiet.turns.len(), quiet.new_byte_offset), (1, len));

        // A call without its result still says that the model has started.
        let call = json!({"step_index":2,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[
            {"name":"run_command","args":{"CommandLine":"cargo test"}}
        ]});
        let file = write_lines(&[user, note, call]);
        let delta = read_new_turns_from_offset(file.path(), 0, false).unwrap();
        assert_eq!((delta.turns.len(), delta.new_byte_offset), (1, len));
    }

    /// After the user takes a message back, agy writes other records where the cursor stood.
    #[test]
    fn a_cursor_inside_a_record_reads_all_of_it() {
        use serde_json::json;
        let record = |step: u64, text: &str| json!({"step_index":step,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":text});
        let first = record(0, "first");
        let first_len = format!("{first}\n").len() as u64;
        let file = write_lines(&[first, record(1, "second")]);
        let len = std::fs::metadata(file.path()).unwrap().len();
        for (offset, texts) in [
            (first_len - 1, &["first", "second"][..]),
            (first_len, &["second"]),
            (first_len + 1, &["second"]),
            (len - 1, &["second"]),
            (len, &[]),
        ] {
            let delta = read_new_turns_from_offset(file.path(), offset, false).unwrap();
            let read: Vec<&str> = delta.turns.iter().map(|turn| &*turn.text).collect();
            assert_eq!(read, texts, "cursor at {offset}");
            assert_eq!(delta.new_byte_offset, len);
        }
    }

    #[test]
    fn holds_the_cursor_before_a_step_whose_results_are_not_written() {
        use serde_json::json;
        let user = json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"go"});
        let step = json!({"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[
            {"name":"run_command","args":{"CommandLine":"cargo test"}},
            {"name":"read_file","args":{"Path":"/repo/a.rs"}}
        ]});
        let first =
            json!({"step_index":2,"type":"GENERIC","status":"DONE","content":"Created At: x\nok"});
        let running = json!({"step_index":3,"type":"GENERIC","status":"RUNNING","content":""});
        let file = write_lines(&[user.clone(), step.clone(), first.clone(), running]);
        let user_len = format!("{user}\n").len() as u64;

        let delta = read_new_turns_from_offset(file.path(), 0, false).expect("read transcript");
        assert_eq!(delta.turns.len(), 1, "only the user turn is final");
        assert_eq!(
            delta.new_byte_offset, user_len,
            "cursor must stop before the step"
        );

        let unanswered = write_lines(&[user.clone(), step.clone(), first.clone()]);
        let flushed =
            read_new_turns_from_offset(unanswered.path(), user_len, true).expect("read transcript");
        assert_eq!(
            flushed.turns.len(),
            1,
            "an idle conversation emits the partial step"
        );
        assert_eq!(flushed.turns[0].tools.len(), 1);
        assert_eq!(
            flushed.new_byte_offset,
            std::fs::metadata(unanswered.path()).unwrap().len()
        );

        let done = json!({"step_index":3,"type":"GENERIC","status":"DONE","content":"Created At: x\nfn a() {}"});
        let file = write_lines(&[user, step, first, done]);
        let delta =
            read_new_turns_from_offset(file.path(), user_len, false).expect("read transcript");
        assert_eq!(delta.turns.len(), 1);
        assert_eq!(delta.turns[0].tools.len(), 2);
        assert_eq!(delta.turns[0].tools[1].output, "fn a() {}");
    }

    #[test]
    fn tool_parts_get_substitutions_and_a_dropped_turn_takes_its_tools() {
        use serde_json::json;
        let rules = config::compile_input_filters(&[
            "s/sk-[a-z0-9]+/[redacted]/g".to_string(),
            "d/^ignore me/".to_string(),
        ]);
        let tool = RawToolUse {
            id: "agy-1-0".into(),
            name: "run_command".into(),
            input: json!({"CommandLine":"curl -H 'Authorization: sk-abc123' x"}),
            output: "token sk-abc123 accepted".into(),
            failed: false,
            running: false,
        };
        let turn = RawTranscriptTurn {
            role: "assistant".into(),
            tools: vec![tool.clone()],
            ..RawTranscriptTurn::default()
        };
        assert_eq!(
            shape_turn_parts(&turn, &rules, MAX_CAPTURE_CHARS, true, &Redactor::off()),
            Some(vec![OvMessagePart::Tool {
                tool_id: Some("agy-1-0".into()),
                tool_name: "run_command".into(),
                tool_status: "completed".into(),
                tool_input: Some(json!({"CommandLine": "curl -H 'Authorization: [redacted]' x"})),
                tool_output: Some("token [redacted] accepted".into()),
            }]),
            "redaction rules must also cover tool inputs and outputs"
        );
        assert!(
            shape_turn_parts(&turn, &rules, MAX_CAPTURE_CHARS, false, &Redactor::off()).is_none()
        );

        let dropped = RawTranscriptTurn {
            role: "assistant".into(),
            text: "ignore me please".into(),
            tools: vec![tool],
            ..RawTranscriptTurn::default()
        };
        assert!(
            shape_turn_parts(&dropped, &rules, MAX_CAPTURE_CHARS, true, &Redactor::off()).is_none()
        );
    }

    #[test]
    fn shaped_parts_lose_credentials_and_nul_characters() {
        use serde_json::json;
        let key_body = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQC7".repeat(4);
        let turn = RawTranscriptTurn {
            role: "assistant".into(),
            text: "Logging in as root, 密码是 Abc123xyz\0".into(),
            tools: vec![RawToolUse {
                id: "agy-2-0".into(),
                name: "run_command".into(),
                input: json!({"CommandLine": "sshpass -p 'Abc123xyz' ssh root@10.0.0.5 cat id_rsa"}),
                output: format!("-----BEGIN RSA PRIVATE KEY-----\n{key_body}\n-----END RSA PRIVATE KEY-----\nbinary\0tail"),
                failed: false,
                running: false,
            }],
            ..RawTranscriptTurn::default()
        };
        let parts =
            shape_turn_parts(&turn, &[], 300, true, &Redactor::rules_only()).expect("parts");
        assert_eq!(
            parts[0],
            OvMessagePart::new_text("Logging in as root, 密码是 [REDACTED]".into())
        );
        assert!(matches!(
            &parts[1],
            OvMessagePart::Tool { tool_input: Some(input), .. }
                if input["CommandLine"] == "sshpass -p '[REDACTED]' ssh root@10.0.0.5 cat id_rsa"
        ));
        // The key goes before the output is cut to size, so no part of it survives the cut.
        assert!(matches!(
            &parts[1],
            OvMessagePart::Tool { tool_output: Some(output), .. }
                if output == "[REDACTED:private-key]\nbinarytail"
        ));
    }

    /// Whole records from the last 2 MiB before a batch, and nothing of the batch.
    #[test]
    fn what_was_said_before_ends_where_the_batch_starts() {
        use serde_json::json;
        let large = "y".repeat(MAX_TAIL_SCAN_BYTES as usize);
        let lines = ["far back", &large, "close", "of the batch"].map(
            |text| json!({"step_index":0,"type":"USER_INPUT","source":"USER_EXPLICIT","content":text}),
        );
        let file = write_lines(&lines);
        let starts = |end: u64| -> Vec<String> {
            let turns = turns_before(file.path(), end);
            let start = |turn: &RawTranscriptTurn| turn.text.chars().take(5).collect();
            turns.iter().map(start).collect()
        };
        let size = |lines: &[Value]| lines.iter().map(|line| line.to_string().len() + 1).sum();
        let batch: usize = size(&lines[..3]);
        assert_eq!(starts(batch as u64), ["yyyyy", "close"]);
        // A cursor can stand inside a record after a rewind.
        assert_eq!(starts(batch as u64 + 9), ["yyyyy", "close"]);
        assert_eq!(starts(u64::MAX), ["yyyyy", "close", "of th"]);
        assert_eq!(starts(0), [""; 0]);
        assert_eq!(turns_before(Path::new("/nonexistent/t.jsonl"), 9), []);
    }

    #[test]
    fn the_newest_model_step_names_its_failed_commands() {
        use serde_json::json;
        const TIMES: &str =
            "Created At: 2026-12-24T03:00:00Z\nCompleted At: 2026-12-24T03:00:02Z\n";
        let runs = |step: u64, commands: &[&str]| {
            let calls: Vec<Value> = commands
                .iter()
                .map(|command| json!({"name":"run_command","args":{"CommandLine":command}}))
                .collect();
            json!({"step_index":step,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","tool_calls":calls})
        };
        let result = |step: u64, text: &str| json!({"step_index":step,"type":"GENERIC","status":"DONE","content":text});
        let exited = |step: u64, output: &str| {
            let text = format!("{TIMES}Command exited with code 2.\n\nCommand output:\n{output}");
            result(step, &text)
        };
        let failed = |command: &str, output: &str| FailedCommand {
            command: command.to_string(),
            exit_code: 2,
            output: output.to_string(),
        };

        // The results of parallel calls can be written in any order, and the time lines twice.
        let preview = format!(
            "{TIMES}{TIMES}The output is in /tmp/log.txt.\n\nHere is a preview with the middle of the output truncated:\nCommand exited with code 2.\n\nCommand output:\na\n<truncated 9 of 11 bytes from the middle of the output>\nCommand output:\nb"
        );
        let shown =
            "a\n<truncated 9 of 11 bytes from the middle of the output>\nCommand output:\nb";
        let lines = [
            runs(4, &["one", "two"]),
            exited(6, "x"),
            result(5, &preview),
        ];
        let file = write_lines(&lines);
        let newest = newest_model_step(file.path(), Some(7)).unwrap();
        assert_eq!(newest.last_step, Some(6));
        assert_eq!(
            newest.failed_commands,
            [failed("one", shown), failed("two", "x")]
        );

        // Steps of this call or a later one are not the past, and a line without its newline is
        // still being written.
        let newest = newest_model_step(file.path(), Some(6)).unwrap();
        assert_eq!(newest.last_step, Some(5));
        assert_eq!(newest.failed_commands, [failed("one", shown)]);
        let mut unfinished = write_lines(&lines[..2]);
        write!(unfinished, "{}", lines[2]).unwrap();
        let newest = newest_model_step(unfinished.path(), Some(7)).unwrap();
        assert_eq!(newest.failed_commands, [failed("two", "x")]);

        // The call is further back than the first window when its result is large.
        let large = "y".repeat(3 * TAIL_SEEK_WINDOW_BYTES as usize);
        let file = write_lines(&[
            runs(0, &["old"]),
            exited(1, "x"),
            runs(2, &["big"]),
            exited(3, &large),
        ]);
        let newest = newest_model_step(file.path(), Some(4)).unwrap();
        assert_eq!(newest.last_step, Some(3));
        assert_eq!(newest.failed_commands, [failed("big", &large)]);

        assert_eq!(
            newest_model_step(Path::new("/nonexistent/t.jsonl"), None),
            None
        );
    }

    #[test]
    fn truncation_keeps_head_and_tail_with_a_marker() {
        let text: String = "a".repeat(30) + &"b".repeat(40) + &"c".repeat(30);
        let out = truncate_middle(&text, 40);
        assert!(out.starts_with(&"a".repeat(30)));
        assert!(out.ends_with(&"c".repeat(10)));
        assert!(
            out.contains("[… 60 characters omitted by ov-agy …]"),
            "{out}"
        );
        assert_eq!(truncate_middle("short", 40), "short");
    }
}
