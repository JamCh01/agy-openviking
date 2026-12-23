//! `ov-agy rule-search`: the compiled team Rules that apply to a task, from
//! `POST /api/v1/rules/search`. `OpenViking` 0.5.10 removed the MCP `rule_search` tool; the
//! endpoint takes the same input and is served by older releases too.

use std::fmt::Write as _;
use std::io::{self, IsTerminal, Read, Write};
use std::time::Duration;

use serde_json::Value;

use crate::cli::RuleSearchArgs;
use crate::client::{ClientError, OvClient};
use crate::config::ResolvedConfig;
use crate::redact::Redactor;
use crate::wire::OvRuleSearchRequest;

/// The server's limit on `task_context`, in characters.
const MAX_TASK_CONTEXT_CHARS: usize = 64_000;

/// The server's judge model scores the candidate Rules, which can take longer than the request
/// timeout that suits hooks. MCP tool calls get the same floor.
const MIN_TIMEOUT_MS: u64 = 60_000;

/// The exit code for input the server would refuse, as for a command-line usage error.
const EXIT_USAGE: i32 = 2;

/// Far more than 64,000 characters take in UTF-8, so longer input is refused unread.
const MAX_STDIN_BYTES: u64 = 1 << 20;

/// Searches the Rules and prints them. Returns 0 when the server answered, also when no Rule
/// matched; 1 when the search did not run; 2 for input the server would refuse.
pub async fn run(args: RuleSearchArgs) -> i32 {
    let raw = match args.task_context {
        Some(text) => text,
        None if io::stdin().is_terminal() => {
            return usage("pass the task with --task-context or on stdin");
        }
        None => match read_stdin() {
            Ok(text) => text,
            Err(code) => return code,
        },
    };
    let task_context = raw.trim();
    if task_context.is_empty() {
        return usage("the task context is empty");
    }
    if args
        .threshold
        .is_some_and(|threshold| !(0.0..=1.0).contains(&threshold))
    {
        return usage("--threshold must be from 0 to 1");
    }

    let cwd = args.cwd.or_else(|| std::env::current_dir().ok());
    let cfg = ResolvedConfig::load(cwd.as_deref());
    // The context leaves the machine, so it loses credentials first, as recall queries do. The
    // limit applies to what is sent, and a redaction marker can be longer than the secret.
    let task_context = Redactor::new(&cfg).redact(task_context).into_owned();
    let chars = task_context.chars().count();
    if chars > MAX_TASK_CONTEXT_CHARS {
        return usage(&format!(
            "the task context has {chars} characters; the server takes at most \
             {MAX_TASK_CONTEXT_CHARS}"
        ));
    }
    let client = match OvClient::try_new(cfg.clone()) {
        Ok(client) => client,
        Err(err) => return failed(&err.to_string()),
    };
    let request = OvRuleSearchRequest {
        task_context,
        rule_probability_threshold: args.threshold,
    };
    let timeout = Duration::from_millis(cfg.timeout_ms.max(MIN_TIMEOUT_MS));
    match client.search_rules(&request, timeout).await {
        Ok(result) => {
            let text = if args.json {
                serde_json::to_string_pretty(&result).unwrap_or_default()
            } else {
                printable(&render(&result))
            };
            // A caller that reads the output must not take a result it never got as a pass.
            match write_line(&text) {
                Ok(()) => 0,
                Err(err) => failed(&format!("could not write the result: {err}")),
            }
        }
        Err(err) => failed(&describe(&err, timeout)),
    }
}

/// The task from stdin, or the exit code after saying why there is none. Input that could not
/// be read whole is never searched, since a partial task can miss the Rules that apply.
fn read_stdin() -> Result<String, i32> {
    let mut buf = Vec::new();
    if let Err(err) = io::stdin().take(MAX_STDIN_BYTES + 1).read_to_end(&mut buf) {
        return Err(failed(&format!(
            "could not read the task from stdin: {err}"
        )));
    }
    if buf.len() > MAX_STDIN_BYTES as usize {
        return Err(usage(&format!(
            "the task on stdin is over {MAX_STDIN_BYTES} bytes; the server takes at most \
             {MAX_TASK_CONTEXT_CHARS} characters"
        )));
    }
    String::from_utf8(buf).map_err(|_| usage("the task on stdin is not UTF-8"))
}

fn write_line(text: &str) -> io::Result<()> {
    let mut stdout = io::stdout().lock();
    stdout.write_all(text.as_bytes())?;
    stdout.write_all(b"\n")?;
    stdout.flush()
}

/// `text` without the control characters a terminal acts on, except newlines and tabs: the
/// Rules and error messages come from the server.
fn printable(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

/// What the model reads: the server's rendering of the Rules, then the delivery facts that
/// the skill checks and the rendering leaves out.
fn render(result: &Value) -> String {
    let rendered = result
        .get("rendered")
        .and_then(Value::as_str)
        .map_or("", str::trim);
    if rendered.is_empty() {
        // OpenViking's own MCP tool answered with the whole result when nothing was rendered.
        return serde_json::to_string_pretty(result).unwrap_or_default();
    }
    let mut notes = Vec::new();
    let delivery = result.get("delivery");
    let count = delivery
        .and_then(|d| d.get("rule_count"))
        .and_then(Value::as_u64)
        .map_or_else(String::new, |n| {
            format!(", {n} Rule{}", if n == 1 { "" } else { "s" })
        });
    match delivery
        .and_then(|d| d.get("complete"))
        .and_then(Value::as_bool)
    {
        Some(true) => notes.push(format!("Delivery: complete{count}.")),
        Some(false) => {
            let mut note = format!(
                "Delivery: incomplete{count}. Read these Rules, which the text above lacks, \
                 before acting:"
            );
            for uri in missing_uris(result, rendered) {
                let _ = write!(note, "\n- {uri}");
            }
            notes.push(note);
        }
        None => {}
    }
    for (key, label) in [("judge", "Judge"), ("warning", "Warning")] {
        let text = match result.get(key) {
            None | Some(Value::Null) => continue,
            Some(Value::String(text)) => text.trim().to_string(),
            Some(other) => other.to_string(),
        };
        if !text.is_empty() {
            notes.push(format!("{label}: {text}"));
        }
    }
    if notes.is_empty() {
        rendered.to_string()
    } else {
        format!("{rendered}\n\n---\n{}", notes.join("\n"))
    }
}

/// The URIs of matched Rules without a `Compiled Rule URI:` line in the rendering. When every
/// Rule has one, the delivery cut something else short, so the answer is all of them.
fn missing_uris<'a>(result: &'a Value, rendered: &str) -> Vec<&'a str> {
    let uris: Vec<&str> = result
        .get("rules")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|rule| rule.get("uri").and_then(Value::as_str))
        .collect();
    let missing: Vec<&str> = uris
        .iter()
        .copied()
        .filter(|uri| {
            let line = format!("Compiled Rule URI: {uri}");
            !rendered.lines().any(|candidate| candidate.trim() == line)
        })
        .collect();
    if missing.is_empty() {
        uris
    } else {
        missing
    }
}

/// Why the search did not run, with what to do about it.
fn describe(err: &ClientError, timeout: Duration) -> String {
    match err {
        ClientError::HttpStatus {
            status,
            code,
            message,
            ..
        } => {
            let code = code
                .as_deref()
                .map_or_else(String::new, |c| format!(" {c}"));
            let hint = match status {
                400 | 422 => format!(
                    "\nThe server refused the request: the task context must have 1 to \
                     {MAX_TASK_CONTEXT_CHARS} characters and the threshold must be from 0 to 1."
                ),
                401 | 403 => "\nCheck the credentials with `ov-agy doctor`.".to_string(),
                404 | 405 => {
                    "\nThis server has no rule search (POST /api/v1/rules/search).".to_string()
                }
                _ => String::new(),
            };
            format!("OpenViking answered HTTP {status}{code}: {message}{hint}")
        }
        ClientError::Transport(source) if source.is_timeout() => {
            format!("OpenViking did not answer within {} s", timeout.as_secs())
        }
        ClientError::Transport(_) => format!("{err}\nCheck the server with `ov-agy doctor`."),
        ClientError::InvalidJson(_) | ClientError::UnexpectedBody { .. } => err.to_string(),
    }
}

fn usage(message: &str) -> i32 {
    say(&format!("ov-agy rule-search: {message}"));
    EXIT_USAGE
}

fn failed(message: &str) -> i32 {
    say(&format!(
        "ov-agy rule-search: {message}\nThe Rule check did not run, which does not mean that no \
         Rules apply."
    ));
    1
}

fn say(text: &str) {
    let _ = writeln!(io::stderr(), "{}", printable(text));
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{missing_uris, printable, render};

    const GUIDANCE: &str = "# Applicable OpenViking Rules\n\nMatched 1 active Rule(s).";

    #[test]
    fn render_adds_the_delivery_judge_and_warning_after_the_rules() {
        let result = json!({
            "rules": [{"uri": "viking://rules/a"}],
            "rendered": format!("{GUIDANCE}\n\nCompiled Rule URI: viking://rules/a\n"),
            "delivery": {"complete": true, "rule_count": 1, "rendered_chars": 90},
            "judge": "pass",
            "warning": "  every candidate scored 1.0  ",
        });
        assert_eq!(
            render(&result),
            format!(
                "{GUIDANCE}\n\nCompiled Rule URI: viking://rules/a\n\n---\nDelivery: complete, \
                 1 Rule.\nJudge: pass\nWarning: every candidate scored 1.0"
            )
        );
    }

    #[test]
    fn render_lists_the_rules_an_incomplete_delivery_left_out() {
        let result = json!({
            "rules": [{"uri": "viking://rules/a"}, {"uri": "viking://rules/a1"}],
            "rendered": format!("{GUIDANCE}\n\nCompiled Rule URI: viking://rules/a"),
            "delivery": {"complete": false, "rule_count": 2},
        });
        let text = render(&result);
        assert!(text.ends_with(
            "Delivery: incomplete, 2 Rules. Read these Rules, which the text above lacks, before \
             acting:\n- viking://rules/a1"
        ));
    }

    #[test]
    fn render_falls_back_to_the_json_result_without_a_rendering() {
        let result = json!({"rules": [], "rendered": "  ", "delivery": {"complete": true}});
        let text = render(&result);
        assert!(text.starts_with('{'));
        assert!(text.contains("\"delivery\""));
    }

    #[test]
    fn render_leaves_out_the_separator_without_delivery_facts() {
        let result = json!({"rendered": GUIDANCE});
        assert_eq!(render(&result), GUIDANCE);
    }

    #[test]
    fn missing_uris_lists_every_rule_the_rendering_does_not_name() {
        let result = json!({"rules": [{"uri": "viking://rules/a"}, {"uri": "viking://rules/b"}]});
        assert_eq!(
            missing_uris(&result, "Compiled Rule URI: viking://rules/b"),
            vec!["viking://rules/a"]
        );
        assert_eq!(
            missing_uris(&result, "a format without URI lines"),
            vec!["viking://rules/a", "viking://rules/b"]
        );
    }

    #[test]
    fn missing_uris_lists_every_rule_when_the_rendering_names_them_all() {
        let result = json!({"rules": [{"uri": "viking://rules/a"}, {"uri": "viking://rules/b"}]});
        let rendered = "Compiled Rule URI: viking://rules/a\nCompiled Rule URI: viking://rules/b";
        assert_eq!(
            missing_uris(&result, rendered),
            vec!["viking://rules/a", "viking://rules/b"]
        );
    }

    #[test]
    fn printable_drops_terminal_controls_but_keeps_line_breaks() {
        assert_eq!(
            printable("a\u{1b}[31mred\u{7}\r\n\tb\u{9b}c\u{7f}"),
            "a[31mred\n\tbc"
        );
    }
}
