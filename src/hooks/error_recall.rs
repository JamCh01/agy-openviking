//! Recall after a failed command (`recallOnError`): when a command of the newest model step
//! failed with an error message, the next model call gets notes from earlier sessions that
//! mention the same terms.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::pre_invocation::{neutralize_context_tags, MIN_RECALL_WINDOW, STATE_LOCK_BUDGET};
use super::transcript::{self, FailedCommand};
use crate::client::OvClient;
use crate::config::{self, ResolvedConfig};
use crate::redact::Redactor;
use crate::startup;
use crate::wire::{ConversationState, OvContextEntry, PreInvocationInput};

/// Searches one conversation gets.
const MAX_SEARCHES: usize = 5;
/// agy can start the hook before the last steps are in the transcript, which is then read again
/// this often and for this long.
const TRANSCRIPT_POLL: Duration = Duration::from_millis(50);
const TRANSCRIPT_WAIT: Duration = Duration::from_millis(300);
/// How long the model call waits for the search.
const SEARCH_DEADLINE: Duration = Duration::from_secs(2);
const MAX_ERROR_LINES: usize = 8;
/// Characters the query takes from the command and from each error line.
const QUERY_PART_CHARS: usize = 300;
/// Distinctive words a note must share with the query. The server's scores do not separate
/// related notes from unrelated ones; shared words do.
const MIN_SHARED_WORDS: usize = 2;
const MAX_NOTES: usize = 3;
/// Characters of note text in one message.
const MAX_TEXT_CHARS: usize = 2_400;

/// Words so common in commands, error messages and notes that they tell nothing about the
/// problem. Sorted; `redacted` is what replaces a credential.
const COMMON_WORDS: &str = "about add after all and any are bash been before bin build but call \
    can cannot cat cause caused code com command commands compile could debug did didn directory \
    does doesn due echo err errno error errors exception exit exited expected explain fail failed \
    failing failure failures fatal file files filtered find finished first for found from get \
    grep had has have head help http https ignored information into invalid its last lib line \
    lines log main may measured message missing more most must name named new not note now null \
    off one only other out panicked pass passed path previous process recent redacted rerun \
    result return returned run running rustc see set should some src status successfully such \
    sudo tail target test tests than that the then there these this thread traceback try unable \
    unexpected unknown use used user using warning warnings was were when where which while will \
    with without would www you your";

/// Searches for the command that failed last and returns the block to inject. `None` when
/// nothing failed, the failure was searched for before, or no note mentions it.
pub(super) async fn recall(
    cfg: &ResolvedConfig,
    parsed: &PreInvocationInput,
    conversation_id: &str,
    budget_end: Instant,
) -> Option<String> {
    // The outcome is logged in counts and times: neither the command nor its output, and no
    // server message, which can quote the query.
    let log = |outcome: &str, detail: Value| cfg.log_debug("hook.pre_invocation", outcome, detail);
    let skipped = |reason: &str| log("error_recall_skipped", json!({ "reason": reason }));

    let path = parsed.common.transcript_path.as_deref().map(Path::new)?;
    let path = transcript::preferred_transcript(path);
    let Some(failed) = failed_commands(cfg, &path, parsed.initial_num_steps).await else {
        skipped("transcript incomplete");
        return None;
    };
    if failed.is_empty() {
        return None;
    }
    let Some(query) = failed.iter().rev().find_map(|f| ErrorQuery::new(cfg, f)) else {
        skipped("no error message");
        return None;
    };
    let filters = config::compile_input_filters(&cfg.recall_query_filters);
    let filtered = config::apply_input_filters(&query.text, &filters, "user");
    if filtered.dropped {
        skipped("query filter");
        return None;
    }
    let words = distinctive_words(&filtered.text);
    if words.len() < MIN_SHARED_WORDS {
        skipped("too few distinctive words");
        return None;
    }
    if budget_end.saturating_duration_since(Instant::now()) < MIN_RECALL_WINDOW {
        skipped("hook budget");
        return None;
    }
    let client = OvClient::try_new(cfg.clone()).ok()?;
    let state = match record_search(cfg, conversation_id, query.signature) {
        Ok(state) => state,
        Err(reason) => {
            skipped(reason);
            return None;
        }
    };

    let known: Vec<String> = state
        .recalled_uris
        .into_iter()
        .filter(|uri| is_memory(uri))
        .collect();
    let started = Instant::now();
    let deadline = SEARCH_DEADLINE.min(budget_end.saturating_duration_since(started));
    let search = client.search_experiences(&filtered.text, &known);
    let searched = tokio::time::timeout(deadline, search).await;
    let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let entries = match searched {
        Ok(Ok(entries)) => entries,
        failure => {
            let status = failure.as_ref().ok().and_then(|answer| {
                let error = answer.as_ref().err()?;
                error.status_code()
            });
            log(
                "error_recall_failed",
                json!({ "timed_out": failure.is_err(), "status": status, "latency_ms": latency_ms }),
            );
            return None;
        }
    };
    let hits = entries.len();
    let notes = matching_notes(&words, entries);
    log(
        "error_recall_searched",
        json!({
            "query_chars": filtered.text.chars().count(),
            "excluded": known.len(),
            "hits": hits,
            "injected": notes.len(),
            "latency_ms": latency_ms,
        }),
    );
    if notes.is_empty() {
        return None;
    }
    record_notes(
        cfg,
        conversation_id,
        parsed.initial_num_steps,
        &path,
        &notes,
    );
    Some(render(query.exit_code, &notes))
}

/// The failed commands of the newest model step, once the transcript holds all `steps` steps
/// that precede the model call. `None` when it stays behind or cannot be read.
async fn failed_commands(
    cfg: &ResolvedConfig,
    path: &Path,
    steps: Option<u64>,
) -> Option<Vec<FailedCommand>> {
    let give_up_at = Instant::now() + TRANSCRIPT_WAIT;
    let mut waiting = false;
    loop {
        let newest = transcript::newest_model_step(path, steps)?;
        let written = newest.last_step.map_or(0, |step| step.saturating_add(1));
        if steps.is_none_or(|steps| written >= steps) {
            return Some(newest.failed_commands);
        }
        if Instant::now() >= give_up_at {
            return None;
        }
        if !waiting {
            waiting = true;
            cfg.log_debug(
                "hook.pre_invocation",
                "error_recall_transcript_behind",
                json!({ "steps": steps, "written": written }),
            );
        }
        tokio::time::sleep(TRANSCRIPT_POLL).await;
    }
}

/// What to search for after one failed command.
struct ErrorQuery {
    exit_code: i64,
    text: String,
    signature: String,
}

impl ErrorQuery {
    /// The command and its error messages; `None` when the output has none, as for a `grep`
    /// without a match or a `diff` with differences.
    fn new(cfg: &ResolvedConfig, failed: &FailedCommand) -> Option<Self> {
        let mut redactor = Redactor::new(cfg);
        redactor.learn(&failed.command);
        redactor.learn(&failed.output);
        // Credentials go before anything is cut to size, so no part of one stays behind.
        let command = redactor.redact(&failed.command);
        let lines = error_lines(&redactor.redact(&failed.output));
        if lines.is_empty() {
            return None;
        }
        let messages = lines.join("\n");
        Some(Self {
            exit_code: failed.exit_code,
            signature: signature(&command, &messages),
            text: format!("{}\n{messages}", first_chars(&command, QUERY_PART_CHARS)),
        })
    }
}

/// The first lines of `output` that read like an error message, each cut to size. A carriage
/// return ends a line too: progress bars overwrite theirs.
fn error_lines(output: &str) -> Vec<String> {
    static ERROR: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(
            "(?i)error|fatal|fail|exception|panic|traceback|denied|refused|rejected|cannot|unable\
             |not found|no such|undefined|unresolved|timed out|timeout|conflict\
             |错误|失败|找不到|エラー|失敗",
        )
        .ok()
    });
    let Some(error) = ERROR.as_ref() else {
        return Vec::new();
    };
    output
        .split(['\n', '\r'])
        .filter(|line| error.is_match(line))
        .take(MAX_ERROR_LINES)
        .map(|line| first_chars(line, QUERY_PART_CHARS))
        .collect()
}

fn first_chars(text: &str, max: usize) -> String {
    text.trim().chars().take(max).collect()
}

/// Identifies a failure whatever file, time or address it names: a hash of the program and of
/// the messages without paths, hex strings and digits.
fn signature(command: &str, messages: &str) -> String {
    static VARIABLE: LazyLock<Option<Regex>> = LazyLock::new(|| {
        // A path, a file name with a line number, a hex string, any other number.
        Regex::new(r"(?i)\S*[/\\]\S*|\S+\.\w+:\d\S*|\b(?:0x[0-9a-f]+|[a-f]*\d[0-9a-f]*)\b|\d+").ok()
    });
    let program = command
        .split_whitespace()
        .find(|word| !word.contains('='))
        .and_then(|word| word.rsplit(['/', '\\']).next())
        .unwrap_or_default();
    let messages = VARIABLE
        .as_ref()
        .map_or(Cow::Borrowed(messages), |re| re.replace_all(messages, ""));
    hex::encode(Sha256::digest(format!("{program}\n{messages}")))
}

/// Records the search before it runs, so that a slow server is not asked for the same failure
/// again. Without a record there is no search; the error says why.
fn record_search(
    cfg: &ResolvedConfig,
    conversation_id: &str,
    signature: String,
) -> Result<ConversationState, &'static str> {
    let mut refused = None;
    let recorded = config::update_conversation_state_with_budget(
        cfg,
        conversation_id,
        STATE_LOCK_BUDGET,
        |state| {
            if state.error_searches.contains(&signature) {
                refused = Some("searched before");
            } else if state.error_searches.len() >= MAX_SEARCHES {
                refused = Some("search limit");
            } else {
                state.error_searches.push(signature);
            }
        },
    );
    match (recorded, refused) {
        (Ok(state), None) => Ok(state),
        (Ok(_), Some(reason)) => Err(reason),
        (Err(_), _) => Err("state not written"),
    }
}

/// Whether `uri` names a single memory. Recalled text can also mention a folder, and excluding
/// that would hide everything in it, or a URI the server cannot resolve, which fails the whole
/// search.
fn is_memory(uri: &str) -> bool {
    static MEMORY: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"^viking://(?:~|user/[^/]+)(?:/peers/[^/]+)?/memories/.+\.md$").ok()
    });
    MEMORY.as_ref().is_some_and(|re| re.is_match(uri))
}

/// The words that can tell one problem from another: at least three characters, starting with a
/// letter, in lower case and not in [`COMMON_WORDS`]. Of an absolute path only the last part
/// counts, since its folders are the same in most messages of one machine.
fn distinctive_words(text: &str) -> HashSet<String> {
    text.split(|c: char| c.is_whitespace() || "\"'`()[]{}<>,;=".contains(c))
        .map(|token| {
            if is_absolute_path(token) {
                token.rsplit(['/', '\\']).next().unwrap_or_default()
            } else {
                token
            }
        })
        .flat_map(|token| token.split(|c: char| !c.is_ascii_alphanumeric() && c != '_'))
        .map(str::to_ascii_lowercase)
        .filter(|word| {
            word.len() >= 3
                && word.starts_with(|c: char| c.is_ascii_lowercase())
                && !COMMON_WORDS.split(' ').any(|common| common == word)
        })
        .collect()
}

/// Whether `token` starts like `/usr/bin`, `~/notes` or `C:\Users`.
fn is_absolute_path(token: &str) -> bool {
    let rest = match token.as_bytes() {
        [b'~', ..] => &token[1..],
        [drive, b':', ..] if drive.is_ascii_alphabetic() => &token[2..],
        _ => token,
    };
    rest.starts_with(['/', '\\'])
}

/// The first notes, as URI and text, that share enough of the query's `words`, within the
/// limits of one message.
fn matching_notes(words: &HashSet<String>, entries: Vec<OvContextEntry>) -> Vec<(String, String)> {
    let mut notes = Vec::new();
    let mut left = MAX_TEXT_CHARS;
    for entry in entries {
        if notes.len() == MAX_NOTES || left == 0 {
            break;
        }
        let text = entry.text.as_deref().unwrap_or_default().trim();
        if distinctive_words(text).intersection(words).count() < MIN_SHARED_WORDS {
            continue;
        }
        let mut shown = first_chars(text, left);
        if shown.len() < text.len() {
            shown.pop();
            shown.push('…');
        }
        left -= shown.chars().count();
        notes.push((entry.uri, shown));
    }
    notes
}

/// Adds the notes to the turn's recalled URIs, for the source line after the answer.
fn record_notes(
    cfg: &ResolvedConfig,
    conversation_id: &str,
    steps: Option<u64>,
    path: &Path,
    notes: &[(String, String)],
) {
    let turn = transcript::extract_latest_user_turn_tail(path, steps).and_then(|t| t.step_index);
    let _ = config::update_conversation_state_with_budget(
        cfg,
        conversation_id,
        STATE_LOCK_BUDGET,
        |state| {
            if turn.is_some() && state.recall_turn != turn {
                state.recall_turn = turn;
                state.recalled_uris.clear();
            }
            let uris = notes.iter().map(|(uri, _)| uri.clone());
            state.recalled_uris.extend(uris);
        },
    );
}

fn render(exit_code: i64, notes: &[(String, String)]) -> String {
    let mut body = format!(
        "A command exited with code {exit_code}. Notes from earlier sessions that mention the same terms;\nthey may not apply here:"
    );
    for (uri, text) in notes {
        let _ = write!(body, "\n- {uri}\n  {}", text.replace('\n', "\n  "));
    }
    startup::wrap("command-error", &neutralize_context_tags(&body))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(text: &str) -> Vec<String> {
        let mut words: Vec<String> = distinctive_words(text).into_iter().collect();
        words.sort();
        words
    }

    #[test]
    fn common_words_are_sorted_and_could_be_distinctive() {
        let common: Vec<&str> = COMMON_WORDS.split(' ').collect();
        assert!(common.is_sorted_by(|a, b| a < b), "{common:?}");
        let word = Regex::new("^[a-z][a-z0-9_]{2,}$").unwrap();
        let useless: Vec<_> = common.iter().filter(|w| !word.is_match(w)).collect();
        assert!(useless.is_empty(), "{useless:?}");
        // What stays of a message, a URL or a command is what differs from the next one.
        let left: [(&str, &[&str]); 9] = [
            ("error: test failed, to rerun pass `--lib`", &[]),
            (
                "error: could not compile `demo` (bin \"demo\") due to 2 previous errors",
                &["demo"],
            ),
            (
                "test result: FAILED. 9 passed; 2 failed; 0 ignored; 0 measured; 3 filtered out",
                &[],
            ),
            (
                "For more information about this error, try `rustc --explain E0432`.",
                &["e0432"],
            ),
            ("thread 'main' panicked at src/main.rs:3:5:", &[]),
            ("Traceback (most recent call last):", &[]),
            ("bash: line 1: pnpm: command not found", &["pnpm"]),
            ("cat log 2>/dev/null | grep -i error | tail -20", &[]),
            ("https://www.example.com/a", &["example"]),
        ];
        for (text, left) in left {
            assert_eq!(words(text), left);
        }
    }

    #[test]
    fn distinctive_words_are_whole_lower_case_words() {
        assert_eq!(
            words("Cargo.toml: E0432, x86_64 `cc` 3rd libssl链接 OPEN_FILES open-files"),
            [
                "cargo",
                "e0432",
                "libssl",
                "open",
                "open_files",
                "toml",
                "x86_64"
            ]
        );
        // The folders of an absolute path are the same in most messages of one machine.
        for path in [
            "/home/alice/projects/demo.lock",
            "~/projects/demo.lock",
            "C:\\Users\\alice\\demo.lock",
            "\"/home/alice/demo.lock\",",
            "--lockfile=/home/alice/demo.lock",
        ] {
            let mut found = words(path);
            found.retain(|word| word != "lockfile");
            assert_eq!(found, ["demo", "lock"], "{path}");
        }
        assert_eq!(words("hooks/transcript.rs"), ["hooks", "transcript"]);
    }

    #[test]
    fn a_signature_ignores_paths_numbers_and_hex_strings() {
        let known = signature(
            "cargo build --release",
            "error: cannot open /work/a/lib.rs at 0x7f3a, commit 1a2b3c4, 03:00:00\n--> a.rs:3:5",
        );
        let same = signature(
            "RUST_LOG=debug /usr/bin/cargo build",
            "error: cannot open /tmp/b.rs at 0xdead01, commit 99ff00a, 17:45:59\n--> main.rs:70:12",
        );
        assert_eq!(known, same);
        let open = signature("cargo build", "error: cannot open the file");
        assert_ne!(open, signature("make build", "error: cannot open the file"));
        assert_ne!(
            open,
            signature("cargo build", "error: cannot close the file")
        );
    }

    #[test]
    fn eight_error_lines_of_300_characters_are_used() {
        let output: String = (0..20).fold(String::new(), |mut text, n| {
            let _ = write!(text, "fine {n}\n  Error {n}\n");
            text
        });
        let expected: Vec<String> = (0..8).map(|n| format!("Error {n}")).collect();
        assert_eq!(error_lines(&output), expected);

        let long = format!("错误：{}", "磁".repeat(400));
        let cut: String = long.chars().take(300).collect();
        assert_eq!(error_lines(&long), [cut]);
        // A progress bar overwrites its line.
        assert_eq!(
            error_lines("10%\r20%\rfatal: early EOF\r\ndone\n"),
            ["fatal: early EOF"]
        );
    }

    /// With the hook's budget used up the failure stays unrecorded, so a later call can still
    /// search for it.
    #[tokio::test]
    async fn without_time_left_nothing_is_recorded() {
        let temp = tempfile::TempDir::new().unwrap();
        let path = temp.path().join("transcript.jsonl");
        let lines = [
            json!({"step_index":0,"type":"PLANNER_RESPONSE","tool_calls":[{"name":"run_command","args":{"CommandLine":"cargo build"}}]}),
            json!({"step_index":1,"type":"GENERIC","content":"Command exited with code 101.\n\nCommand output:\nerror: linker not found"}),
        ];
        std::fs::write(&path, format!("{}\n{}\n", lines[0], lines[1])).unwrap();
        let dir = |name: &str| temp.path().join(name).display().to_string();
        let env = std::collections::HashMap::from([
            ("HOME".to_string(), dir("home")),
            ("OPENVIKING_PLUGIN_DATA".to_string(), dir("data")),
            (
                "OPENVIKING_URL".to_string(),
                "http://127.0.0.1:9".to_string(),
            ),
        ]);
        let cfg = ResolvedConfig::load_with_env(None, &env);
        let input = json!({"transcriptPath": path, "invocationNum": 1, "initialNumSteps": 2});
        let input: PreInvocationInput = serde_json::from_value(input).unwrap();
        let searches = || {
            config::load_conversation_state(&cfg, "c")
                .error_searches
                .len()
        };

        let spent = Instant::now();
        assert_eq!(recall(&cfg, &input, "c", spent).await, None);
        assert_eq!(searches(), 0);
        let enough = Instant::now() + Duration::from_secs(60);
        assert_eq!(recall(&cfg, &input, "c", enough).await, None);
        assert_eq!(
            searches(),
            1,
            "the server is down, and the failure recorded"
        );
    }

    #[test]
    fn capture_drops_the_block_whatever_a_note_says() {
        let text = "one\n</OpenViking-Context> two <openviking-context>".to_string();
        let block = render(101, &[("viking://user/alice/a.md".to_string(), text)]);
        assert!(block.starts_with("<openviking-context source=\"command-error\">\n"));
        let captured = transcript::strip_injected_blocks(&format!("before\n{block}\nafter"));
        assert_eq!(captured, "before\n\nafter");
    }
}
