//! `ov-agy recall`: the recall of a message by hand, for a user who wonders what the
//! `PreInvocation` hook asks, how the hits score or why there are none. The message takes the hook's
//! own steps, as one outside any conversation: the request names no session, because the server
//! would create it, and nothing is written on this machine.

use std::fmt::Write as _;
use std::io::{self, IsTerminal, Read};
use std::path::Path;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::Value;

use crate::cli::RecallArgs;
use crate::client::{one_line, ClientError, OvClient, RecallHit, Recalled};
use crate::config::ResolvedConfig;
use crate::git_peer;
use crate::hooks::pre_invocation::{
    self, RecallQuery, SkipReason, Unsent, AFTER_URI, RECALL_BUDGET,
};
use crate::output::{failed, item, line, plain, plural, usage};

/// The largest question taken from stdin.
const MAX_STDIN_BYTES: u64 = 1 << 20;

/// How much of the query is shown. All of it is sent.
const SHOWN_QUERY_CHARS: usize = 200;

/// How much of an error is shown, as in `last-recall.json`: a reply that is no JSON is in it whole.
const MAX_ERROR_CHARS: usize = 300;

/// What `--json` prints. Other tools read it, so every key is always there.
#[derive(Debug, Default, Serialize)]
struct Report {
    /// What was sent, `None` when nothing was.
    query: Option<String>,
    skipped: Option<SkipReason>,
    /// What else the user should know.
    notes: Vec<String>,
    base_url: String,
    peer: Option<String>,
    peer_scope: String,
    /// The path that answered: `context`, `recall` or `find`.
    via: Option<&'static str>,
    latency_ms: Option<u64>,
    deadline_ms: Option<u64>,
    error: Option<String>,
    /// In the server's order.
    hits: Vec<Hit>,
    stats: Option<Value>,
    injected_chars: usize,
    block: Option<String>,
}

#[derive(Debug, Serialize)]
struct Hit {
    #[serde(flatten)]
    found: RecallHit,
    /// Whether the injected text names its address.
    injected: bool,
}

/// Searches for the question as the hook does, and prints what came of it. Returns 0 also when the
/// hook would not search, 1 when the search failed, and 2 without a question.
pub async fn run(args: RecallArgs) -> i32 {
    let question = match question(args.question) {
        Ok(question) => question,
        Err(reason) => return usage("recall", &reason),
    };
    // agy names a workspace by its whole path, and that is what `bypassSessionPatterns` match.
    let here = std::env::current_dir().unwrap_or_default();
    let cwd = git_peer::lexical_clean(&here.join(args.cwd.unwrap_or_default()));
    let cfg = ResolvedConfig::load(Some(&cwd));

    let mut report = Report {
        notes: switched_off(&cfg, &cwd),
        base_url: cfg.base_url.clone(),
        peer: Some(cfg.peer_id.clone()).filter(|peer| !peer.is_empty()),
        peer_scope: cfg.recall_peer_scope.clone(),
        ..Report::default()
    };
    let unsent = match pre_invocation::preview_query(&cfg, question) {
        Ok(query) => {
            search(&cfg, query, args.show, &mut report).await;
            None
        }
        Err(unsent) => {
            report.skipped = Some(unsent.reason);
            Some(unsent)
        }
    };
    if args.json {
        print_json(&report);
    } else {
        print(&cfg, &report, unsent.as_ref());
    }
    match report.error {
        Some(_) if args.json => 1,
        Some(error) => failed("recall", &format!("the search failed: {error}")),
        None => 0,
    }
}

/// The question from the command line or stdin, or why there is none.
fn question(argument: Option<String>) -> Result<String, String> {
    let question = match argument {
        Some(question) => question,
        None if io::stdin().is_terminal() => {
            return Err("pass the question as an argument or on stdin".to_string());
        }
        None => {
            let mut bytes = Vec::new();
            io::stdin()
                .take(MAX_STDIN_BYTES + 1)
                .read_to_end(&mut bytes)
                .map_err(|err| format!("cannot read the question: {err}"))?;
            if bytes.len() as u64 > MAX_STDIN_BYTES {
                return Err("the question is larger than 1 MiB".to_string());
            }
            String::from_utf8(bytes).map_err(|_| "the question is not UTF-8".to_string())?
        }
    };
    if question.trim().is_empty() {
        return Err("the question is empty".to_string());
    }
    Ok(question)
}

/// The settings that keep the hook from searching at all.
fn switched_off(cfg: &ResolvedConfig, cwd: &Path) -> Vec<String> {
    let mut reasons = Vec::new();
    if !cfg.enabled {
        reasons.push(format!("the plugin is off ({})", cfg.enabled_reason));
    }
    if !cfg.auto_recall {
        reasons.push("autoRecall is off".to_string());
    }
    if cfg.bypass_session {
        reasons.push("bypassSession is on".to_string());
    } else if cfg.is_bypassed(None, cwd.to_str()) {
        reasons.push("bypassSessionPatterns matches this directory".to_string());
    }
    for reason in &mut reasons {
        reason.push_str(", so the hook does not search");
    }
    reasons
}

/// Sends the query and adds what came of it to `report`.
async fn search(cfg: &ResolvedConfig, query: RecallQuery, show: bool, report: &mut Report) {
    if query.filtered {
        report.note("recallQueryFilters changed the question");
    }
    if query.redacted {
        report.note("redactSecrets removed credentials from the question");
    }
    // A recall that timed out before does not shorten this one, because no conversation waits.
    let deadline = cfg.recall_deadline(&query.text, false).min(RECALL_BUDGET);
    let client = OvClient::try_new(cfg.clone());
    let started = Instant::now();
    let searched = match client {
        Ok(client) => client.recall(&query.text, "", deadline).await,
        Err(err) => Err(err),
    };
    report.latency_ms = u64::try_from(started.elapsed().as_millis()).ok();
    report.deadline_ms = u64::try_from(deadline.as_millis()).ok();
    report.query = Some(query.text);
    match searched {
        Ok(recalled) => report.add(cfg, recalled, show),
        Err(err) => report.error = Some(describe(&err, deadline)),
    }
}

/// The error on one line.
fn describe(err: &ClientError, deadline: Duration) -> String {
    match err {
        // A connection has a shorter timeout of its own.
        ClientError::Transport(source) if source.is_timeout() && !source.is_connect() => format!(
            "OpenViking did not answer within the deadline of {:.1} s",
            deadline.as_secs_f64()
        ),
        _ => plain(&err.to_string())
            .chars()
            .take(MAX_ERROR_CHARS)
            .collect(),
    }
}

impl Report {
    fn note(&mut self, note: &str) {
        self.notes.push(note.to_string());
    }

    fn add(&mut self, cfg: &ResolvedConfig, recalled: Recalled, show: bool) {
        if recalled.via != "context" {
            self.note("the context search was not available, so an older endpoint answered");
        }
        if let Some(error) = recalled.partial {
            let error = one_line(&error, MAX_ERROR_CHARS);
            self.note(&format!("part of the search failed: {error}"));
        }
        let block = recalled
            .text
            .and_then(|text| pre_invocation::recall_block(cfg, &text))
            .map(|(block, _)| block);
        let hits = recalled.hits.into_iter().map(|found| Hit {
            injected: block
                .as_deref()
                .is_some_and(|block| names(block, &found.uri)),
            found,
        });
        self.hits = hits.collect();
        self.via = Some(recalled.via);
        self.stats = recalled.stats;
        self.injected_chars = block.as_ref().map_or(0, |block| block.chars().count());
        self.block = block.filter(|_| show);
    }

    /// One of the server's numbers, unless it is zero or missing.
    fn number(&self, key: &str) -> Option<usize> {
        let number = self.stats.as_ref()?.get(key)?.as_u64()?;
        usize::try_from(number).ok().filter(|number| *number > 0)
    }

    /// Whether the server's `rewrite` ended like this.
    fn rewrite_is(&self, end: &str) -> bool {
        let rewrite = self.stats.as_ref().and_then(|stats| stats.get("rewrite"));
        let rewrite = rewrite.and_then(Value::as_str);
        rewrite.is_some_and(|rewrite| rewrite.eq_ignore_ascii_case(end))
    }
}

/// Whether `block` names the address itself, and not only a longer one that starts with it. The
/// server writes an address into an attribute with the escapes of XML.
fn names(block: &str, uri: &str) -> bool {
    let ends = |rest: &str| {
        let mut rest = rest.chars();
        // A dot can be a part of the longer address.
        let next = rest.find(|c| !c.is_ascii() || !AFTER_URI.contains(c));
        next.is_none_or(|c| {
            c.is_whitespace() || AFTER_URI.contains(&c) || "\"'<>()[]`,".contains(c)
        })
    };
    let escaped = uri
        .replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;");
    !uri.is_empty()
        && [uri, &escaped].iter().any(|form| {
            let mut found = block.match_indices(form);
            found.any(|(at, _)| ends(&block[at + form.len()..]))
        })
}

// ── What it prints ────────────────────────────────────────────────────────

/// Prints `report` as JSON. What `plain` drops is escaped: the value stays exact, and the terminal
/// does not act on it.
fn print_json(report: &Report) {
    let json = serde_json::to_string_pretty(report).unwrap_or_default();
    let mut text = String::with_capacity(json.len());
    for c in json.chars() {
        if c == '\n' || !plain(c.encode_utf8(&mut [0; 4])).is_empty() {
            text.push(c);
        } else {
            let _ = write!(text, "\\u{:04x}", u32::from(c));
        }
    }
    crate::write_stdout_raw_line(&text);
}

/// Prints `report` for a person, but for the error, which goes to stderr.
fn print(cfg: &ResolvedConfig, report: &Report, unsent: Option<&Unsent>) {
    if let Some(unsent) = unsent {
        let reason = explain(cfg, unsent);
        item("skipped", &format!("{reason}, so the hook does not search"));
    }
    if let Some(query) = &report.query {
        let length = plural(query.chars().count(), "character", "characters");
        let query = one_line(query, SHOWN_QUERY_CHARS);
        item("query", &format!("{query} ({length})"));
    }
    for note in &report.notes {
        item("note", note);
    }
    if let Some(deadline) = report.deadline_ms {
        item("search", &settings(cfg, report, deadline));
    }
    if report.via.is_none() {
        return;
    }
    item("found", &found(cfg, report));
    for hit in hit_lines(report) {
        line(&hit);
    }
    let left_out: Vec<String> = [
        ("dropped", "over the token budget"),
        ("deduped", "with the text of another hit"),
        ("excluded", "by recallExcludeUris"),
    ]
    .iter()
    .filter_map(|(key, why)| Some(format!("{} {why}", report.number(key)?)))
    .collect();
    if !left_out.is_empty() {
        item("left out", &left_out.join(", "));
    }
    if let Some(queries) = expansion(report) {
        let queries = queries.join("; ");
        item(
            "expansion",
            &format!("the server also searched for: {queries}"),
        );
    }
    if let Some(block) = &report.block {
        item("block", "what the hook would inject");
        for text in block.lines() {
            line(&text.replace('\t', "    "));
        }
    }
}

/// Why the hook does not search for the message.
fn explain(cfg: &ResolvedConfig, unsent: &Unsent) -> String {
    match unsent.reason {
        SkipReason::Private => {
            let marker = cfg.private_marker.as_deref().unwrap_or_default();
            format!("the message has the private marker {marker}")
        }
        SkipReason::Filtered => "recallQueryFilters drops the message".to_string(),
        SkipReason::Command => "the message is only a slash command".to_string(),
        SkipReason::Short => {
            let left = plural(unsent.rest.chars().count(), "character", "characters");
            let least = cfg.min_query_length;
            format!("{left} to search for, and minQueryLength is {least}")
        }
        SkipReason::PasswordPrompt => "a command waits for a password".to_string(),
    }
}

/// What the search went by: the endpoint, unless it is the context search that failed, and the
/// settings.
fn settings(cfg: &ResolvedConfig, report: &Report, deadline_ms: u64) -> String {
    let endpoint = match report.via {
        Some("context") => "context search, ",
        Some("recall") => "/api/v1/search/recall, ",
        Some("find") => "/api/v1/search/find, ",
        _ => "",
    };
    let peer = match &report.peer {
        Some(peer) => format!("peer {peer}"),
        None => "no peer".to_string(),
    };
    let scope = if cfg.recall_peer_scope == "actor" {
        "no other peers"
    } else {
        "all peers"
    };
    let deadline = Duration::from_millis(deadline_ms).as_secs_f64();
    let threshold = cfg.score_threshold;
    format!("{endpoint}{peer}, {scope}, threshold {threshold}, deadline {deadline:.1} s")
}

/// How many hits there are, how long they took and how much of them the hook injects.
fn found(cfg: &ResolvedConfig, report: &Report) -> String {
    let hits = report.hits.len();
    let candidates = report.number("candidates");
    let candidates = candidates.map(|n| plural(n, "candidate", "candidates"));
    let mut text = match (hits, candidates) {
        (0, _) if report.injected_chars > 0 => "a text without a list of hits".to_string(),
        (0, None) => "nothing".to_string(),
        (0, Some(candidates)) => format!("none of {candidates}"),
        (_, None) => plural(hits, "hit", "hits"),
        (_, Some(candidates)) => format!("{hits} of {candidates}"),
    };
    let took = Duration::from_millis(report.latency_ms.unwrap_or_default()).as_secs_f64();
    let _ = write!(text, " in {took:.2} s");
    if report.injected_chars > 0 {
        let _ = write!(text, ", {} characters to inject", report.injected_chars);
        if report.rewrite_is("ok") {
            text.push_str(", condensed by the server");
        }
    } else if report.rewrite_is("no_relevant") {
        text.push_str(", nothing to inject: the server's rewrite found nothing relevant");
    } else if hits > 0 {
        text.push_str(", nothing to inject");
    } else {
        let _ = write!(text, " (threshold {})", cfg.score_threshold);
    }
    text
}

/// One line per hit, the best score first: score, category, address and what else is known.
fn hit_lines(report: &Report) -> Vec<String> {
    let category = |hit: &Hit| plain(hit.found.category.as_deref().unwrap_or_default());
    let widths = report.hits.iter().map(|hit| category(hit).chars().count());
    let width = widths.max().unwrap_or(0);
    let score = |hit: &Hit| hit.found.score.unwrap_or(f64::NEG_INFINITY);
    let mut hits: Vec<&Hit> = report.hits.iter().collect();
    hits.sort_by(|a, b| score(b).total_cmp(&score(a)));
    let lines = hits.iter().map(|hit| {
        let score = hit.found.score;
        let score = score.map_or_else(|| "-".to_string(), |score| format!("{score:.2}"));
        let category = match width {
            0 => String::new(),
            _ => format!("{:<width$}  ", category(hit)),
        };
        let facts = facts(report, hit).join(", ");
        format!("    {score:>4}  {category}{}   {facts}", hit.found.uri)
    });
    lines.map(|line| line.trim_end().to_string()).collect()
}

/// Where a hit comes from and how much of it is injected.
fn facts<'a>(report: &Report, hit: &'a Hit) -> Vec<&'a str> {
    let origin = hit.found.origin.as_deref().map(|origin| match origin {
        "actor_peer" => "this project",
        "self" => "shared",
        "other_peer" => "other project",
        other => other,
    });
    // A condensed text has none of it as the server first rendered it.
    let whole = hit.injected && !report.rewrite_is("ok");
    let detail = hit.found.detail.as_deref().filter(|_| whole);
    let detail = detail.map(|detail| match detail {
        "uri" => "address only",
        "full" => "full text",
        other => other,
    });
    let missing = !hit.injected && report.injected_chars > 0;
    let missing = missing.then_some("not injected");
    [origin, detail, missing].into_iter().flatten().collect()
}

/// What the server searched for besides the query.
fn expansion(report: &Report) -> Option<Vec<&str>> {
    let stats = report.stats.as_ref()?;
    if stats.get("query_expansion")?.as_str()? != "used" {
        return None;
    }
    let queries = stats.get("planned_queries")?.as_array()?;
    let sent = report.query.as_deref();
    let others = queries.iter().filter_map(Value::as_str);
    let others: Vec<&str> = others.filter(|query| Some(*query) != sent).collect();
    (!others.is_empty()).then_some(others)
}

#[cfg(test)]
mod tests {
    use super::names;

    #[test]
    fn an_address_is_named_only_as_a_whole() {
        let uri = "viking://user/alice/memories/q&a (old).md";
        for block in [
            uri.to_string(),
            format!("- [memory] {uri}: a note"),
            format!("- see ({uri})."),
            format!("参见 {uri}。还有"),
            format!("{uri}.bak and {uri}, both"),
            "<memory uri=\"viking://user/alice/memories/q&amp;a (old).md\" type=\"events\" />"
                .to_string(),
        ] {
            assert!(names(&block, uri), "{block}");
        }
        for block in [
            format!("{uri}.bak"),
            format!("- {uri}/part.md: a note"),
            format!("{uri}…"),
            "viking://user/alice/memories/q&a".to_string(),
        ] {
            assert!(!names(&block, uri), "{block}");
        }
        assert!(!names("any text", ""), "a hit without an address");
    }
}
