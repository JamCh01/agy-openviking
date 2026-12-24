//! `ov-agy statusline`: one line for the status bar of agy's CLI, which runs the command up to
//! three times a second with JSON about the conversation on stdin. It reads local files only, and
//! any input gets a line, because agy stops asking after 30 failures in a row. The input holds the
//! account's e-mail address, so none of it is printed, logged or stored.

use std::io::{self, IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::cli::HostArg;
use crate::config::{self, ResolvedConfig};
use crate::data_dirs;
use crate::update;
use crate::wal;
use crate::wire::RecallEnd;

/// Far more than agy sends.
const MAX_STDIN_BYTES: u64 = 1 << 20;

/// Prints the line.
pub fn run() {
    let input = read_input();
    let width = input["terminal_width"]
        .as_u64()
        .filter(|width| *width > 0)
        .and_then(|width| usize::try_from(width).ok());
    let color = std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty());
    crate::write_stdout_raw_line(&StatusLine::new(&input).render(width, color));
}

/// agy's JSON, or `Null` when there is none. A terminal is somebody trying the command, and
/// reading it would wait for them to type.
fn read_input() -> Value {
    let stdin = io::stdin();
    let mut raw = Vec::new();
    if !stdin.is_terminal() {
        let _ = stdin.take(MAX_STDIN_BYTES).read_to_end(&mut raw);
    }
    serde_json::from_slice(&raw).unwrap_or_default()
}

/// Text of one colour. Yellow is for what needs a look.
struct Span {
    text: String,
    yellow: bool,
}

fn plain(text: impl Into<String>) -> Span {
    Span {
        text: text.into(),
        yellow: false,
    }
}

fn yellow(text: impl Into<String>) -> Span {
    Span {
        text: text.into(),
        yellow: true,
    }
}

/// The parts of the line, in the order they are shown.
struct StatusLine {
    /// `OpenViking` and whether the conversation is captured.
    capture: Vec<Span>,
    recall: Option<Span>,
    queue: Option<Span>,
    /// A newer version of the plugin that waits for the user.
    update: Option<Span>,
}

impl StatusLine {
    fn new(input: &Value) -> Self {
        let text = |value: &Value| {
            let text = value.as_str().unwrap_or_default().trim();
            (!text.is_empty()).then(|| text.to_string())
        };
        let conversation = text(&input["conversation_id"]);
        let conversation = conversation.as_deref();
        let workspace = text(&input["workspace"]["current_dir"])
            .or_else(|| text(&input["cwd"]))
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok());
        let workspace = workspace.as_deref();

        let mut cfg = ResolvedConfig::load(workspace);
        let only = |state: &str| Self {
            capture: vec![plain(state)],
            recall: None,
            queue: None,
            update: None,
        };
        if !cfg.enabled {
            return only("OpenViking off");
        }
        if cfg.is_bypassed(conversation, workspace.and_then(Path::to_str)) {
            return only("OpenViking bypassed");
        }

        let dir = if cfg.state_dir_from_env {
            Some(cfg.state_dir.clone())
        } else {
            // Only the CLI has a status bar, so a conversation without state yet is the CLI's.
            conversation
                .and_then(|id| data_dirs::holding(&cfg, id).into_iter().next())
                .or_else(|| data_dirs::choose(&cfg, Some(HostArg::Cli)).ok()?.pop())
                .map(|dir| dir.path)
        };
        let (state, queued) = match dir {
            Some(dir) => {
                cfg.state_dir = dir;
                let (scopes, _) = wal::survey_queues(&cfg.state_dir);
                (
                    conversation.map(|id| config::load_conversation_state(&cfg, id)),
                    scopes.iter().map(|queue| queue.stats.entry_count).sum(),
                )
            }
            None => (None, 0),
        };

        let private = state.as_ref().is_some_and(|state| state.private_turn);
        let mut capture = vec![plain("OpenViking")];
        if let Some(reason) = state.as_ref().and_then(|state| state.capture_off.as_ref()) {
            let reason = reason.replace(char::is_control, " ");
            capture.push(plain(" "));
            capture.push(yellow(format!("not captured ({reason})")));
        } else if private {
            capture.push(plain(" private turn"));
        } else if !cfg.auto_capture {
            capture.push(plain(" capture off"));
        } else if conversation.is_some() {
            capture.push(plain(" capturing"));
        }

        let recall = if private {
            // Nothing is recalled in such a turn, and the last recall is an earlier one's.
            None
        } else if cfg.auto_recall {
            state.and_then(|state| describe_recall(&state.last_recall?))
        } else {
            Some(plain("recall off"))
        };
        Self {
            capture,
            recall,
            queue: (queued > 0).then(|| yellow(format!("queue {queued}"))),
            update: update::waiting(&cfg).map(|version| yellow(format!("update {version}"))),
        }
    }

    /// Every character of the line, and whether it is yellow.
    fn characters(&self) -> Vec<(char, bool)> {
        let separator = plain(" · ");
        let parts = [&self.recall, &self.queue, &self.update];
        self.capture
            .iter()
            .chain(
                parts
                    .into_iter()
                    .flatten()
                    .flat_map(|part| [&separator, part]),
            )
            .flat_map(|span| span.text.chars().map(|c| (c, span.yellow)))
            .collect()
    }

    /// The line in at most `width` characters. The recall goes first, since the rest tells
    /// whether memory works at all; then the end is cut.
    fn render(mut self, width: Option<usize>, color: bool) -> String {
        let width = width.unwrap_or(usize::MAX);
        if self.characters().len() > width {
            self.recall = None;
        }
        let mut line = self.characters();
        if line.len() > width {
            line.truncate(width.saturating_sub(1));
            let yellow = line.last().is_some_and(|(_, yellow)| *yellow);
            line.push(('…', yellow));
        }
        line.chunk_by(|(_, a), (_, b)| a == b)
            .map(|run| {
                let text: String = run.iter().map(|(c, _)| c).collect();
                if color && run[0].1 {
                    format!("\u{1b}[33m{text}\u{1b}[0m")
                } else {
                    text
                }
            })
            .collect()
    }
}

/// `None` for an outcome this version does not know.
fn describe_recall(last: &RecallEnd) -> Option<Span> {
    let took = Duration::from_millis(last.latency_ms).as_secs_f64();
    match last.outcome.as_str() {
        "injected" => Some(plain(match last.memories {
            // Not every recalled text names its sources.
            0 => format!("recall {took:.1} s"),
            1 => format!("recall 1 memory, {took:.1} s"),
            memories => format!("recall {memories} memories, {took:.1} s"),
        })),
        "no_relevant" => Some(plain("nothing relevant")),
        "failed" => Some(yellow("recall failed")),
        _ => None,
    }
}
