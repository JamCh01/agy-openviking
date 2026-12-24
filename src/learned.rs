//! `ov-agy learned`: what each commit of one conversation did to the memories on the server, from
//! the archives of its session and of the sessions of its subagents. It only reads.

use std::collections::HashMap;

use futures_util::stream::{self, StreamExt, TryStreamExt};

use crate::archives::{
    self, conversation_id, Archive, Cause, Local, Outcome, Session, READS_AT_ONCE,
};
use crate::cli::LearnedArgs;
use crate::config::ResolvedConfig;
use crate::doctor::describe_age;
use crate::output::{self, line, plural, program, MAX_ADDRESSES};
use crate::wire::OvMemoryDiff;

/// Why the failed commits failed, by session and archive.
type Causes<'a> = HashMap<(&'a str, &'a str), Cause>;

/// Shows the commits of a conversation, then those of its subagents. Returns 0 when that worked, 1
/// when the server did not answer or has no session of it, and 2 for a wrong id.
pub async fn run(args: LearnedArgs) -> i32 {
    let failed = |reason: &str| output::failed("learned", reason);
    let base = ResolvedConfig::load(None);
    let given = args.conversation_id;
    let Some(given) = given.or_else(archives::running_conversation) else {
        archives::list(&base, "See what one of them left behind:", "learned");
        return 0;
    };
    let Some(id) = conversation_id(&given) else {
        return output::usage("learned", &archives::not_an_id(&given));
    };

    let local = Local::find(&base, id);
    let sent = local.sent();
    let sessions = match local.ask(&base).await {
        Ok(sessions) => sessions,
        Err(reason) => return failed(&reason),
    };
    if let Some(reason) = archives::missing(&sessions, sent) {
        return failed(&reason);
    }
    if !sessions.iter().any(Session::exists) {
        let url = &base.base_url;
        return failed(&format!(
            "nothing was found for {id}: there is no session agy-{id} at {url}"
        ));
    }
    let causes = match causes(&base, &sessions).await {
        Ok(causes) => causes,
        Err(reason) => return failed(&reason),
    };

    line(&local.header());
    for (at, session) in sessions.iter().enumerate() {
        if at > 0 {
            if session.commits() == 0 {
                continue;
            }
            line("");
            let id = session.name.strip_prefix("agy-");
            line(&format!("Subagent {}", id.unwrap_or(&session.name)));
        } else if !session.exists() {
            line(&format!(
                "  no session {} at {}",
                session.name, base.base_url
            ));
        } else if session.commits() == 0 {
            line("  no commit yet");
        }
        show(session, &causes, args.diff);
    }
    if !causes.is_empty() && !archives::switched_off(&base).contains(&sessions[0].name) {
        line("");
        line("The server can extract the failed commits again:");
        line(&format!("  {} retry {id}", program()));
    }
    0
}

/// Reads why the failed commits of these sessions failed, or says why that is not possible.
async fn causes<'a>(base: &ResolvedConfig, sessions: &'a [Session]) -> Result<Causes<'a>, String> {
    let failed = sessions.iter().flat_map(|session| {
        let archives = session.archives.iter();
        let failed = archives.filter(|archive| archive.outcome == Outcome::Failed);
        failed.map(move |archive| (session, archive.name.as_str()))
    });
    let reads = failed.map(|(session, archive)| async move {
        let name = session.name.as_str();
        let cause = archives::cause(&session.client, name, archive).await;
        let cause = cause.map_err(|err| archives::unanswered(base, name, &err))?;
        Ok(((name, archive), cause))
    });
    let reads = stream::iter(reads).buffer_unordered(READS_AT_ONCE);
    reads.try_collect().await
}

// ── Output ────────────────────────────────────────────────────────────────

/// Prints a row for each commit, with the memories it changed below it.
fn show(session: &Session, causes: &Causes, with_lines: bool) {
    for archive in &session.archives {
        let cause = causes.get(&(session.name.as_str(), archive.name.as_str()));
        let age = archive.at_ms.map_or_else(|| "?".to_string(), describe_age);
        row(
            &archive.name,
            &format!("{age:<10}{}", ending(archive, cause)),
        );
        // What a running extraction has done so far is no result yet.
        let ended = archive.outcome != Outcome::Running;
        let record = archive.record.as_ref().filter(|_| ended);
        let changes = record.map(changes).unwrap_or_default();
        for change in changes.iter().take(MAX_ADDRESSES) {
            below(15, &format!("{} {}", change.sign, change.uri));
            if with_lines {
                change.lines().iter().for_each(|text| below(19, text));
            }
        }
        if changes.len() > MAX_ADDRESSES {
            below(15, &format!("… and {} more", changes.len() - MAX_ADDRESSES));
        }
    }
    if session.lost() > 0 {
        let commits = plural(session.lost(), "commit", "commits");
        let text = format!("{commits} the server counts but has no archive of");
        row("unlisted", &text);
    }
    let meta = session.meta.as_ref();
    let pending = meta.and_then(|meta| meta.pending_tokens).unwrap_or(0);
    if pending > 0 {
        let text = format!("about {pending} tokens are not committed yet");
        row("pending", &text);
    }
}

fn row(label: &str, text: &str) {
    line(&format!("  {label:<13}{text}"));
}

fn below(indent: usize, text: &str) {
    line(&format!("{:indent$}{text}", ""));
}

/// How a commit ended, in one line.
#[must_use]
pub fn ending(archive: &Archive, cause: Option<&Cause>) -> String {
    match archive.outcome {
        Outcome::Running => "still running".to_string(),
        Outcome::Extracted => match &archive.record {
            Some(record) => summary(record),
            None => "ended, but the server kept no record of what it did".to_string(),
        },
        Outcome::Failed => {
            let cause = cause.map(Cause::to_string).unwrap_or_default();
            // The server keeps what an extraction did before it failed.
            let counts = archive
                .record
                .as_ref()
                .map(|record| counts(&changes(record)));
            match counts.filter(|counts| !counts.is_empty()) {
                Some(counts) => format!("failed: {cause}; before that {counts}"),
                None => format!("failed: {cause}"),
            }
        }
    }
}

/// What an extraction that worked did to the memories: `3 added, 1 changed` or `nothing new`.
#[must_use]
pub fn summary(record: &OvMemoryDiff) -> String {
    let counts = counts(&changes(record));
    if counts.is_empty() {
        "nothing new".to_string()
    } else {
        counts
    }
}

/// `3 added, 1 changed`, without what there is none of.
fn counts(changes: &[Change]) -> String {
    let kinds = [('+', "added"), ('~', "changed"), ('-', "deleted")];
    let counts = kinds.iter().filter_map(|(sign, what)| {
        let of_kind = changes.iter().filter(|change| change.sign == *sign);
        Some(of_kind.count())
            .filter(|n| *n > 0)
            .map(|n| format!("{n} {what}"))
    });
    counts.collect::<Vec<_>>().join(", ")
}

// ── What a commit changed ─────────────────────────────────────────────────

/// What a commit did to one memory.
struct Change<'a> {
    /// `+` for a new memory, `~` for a changed and `-` for a deleted one.
    sign: char,
    uri: &'a str,
    /// Its text before the commit and after it; blank when there was none, or when the record
    /// does not have it.
    before: &'a str,
    after: &'a str,
}

/// The changes in the record of a commit, each memory once: the server extracts a long commit in
/// batches, and several of them can write to the same memory. One that was written and deleted is
/// both, because the record does not tell which came last.
fn changes(record: &OvMemoryDiff) -> Vec<Change<'_>> {
    let operations = &record.operations;
    let lists = [
        ('+', &operations.adds),
        ('~', &operations.updates),
        ('-', &operations.deletes),
    ];
    let mut changes: Vec<Change<'_>> = Vec::new();
    let mut places: HashMap<(bool, &str), usize> = HashMap::new();
    for (sign, entries) in lists {
        for entry in entries {
            let (uri, next) = (entry.uri.as_str(), changes.len());
            let at = *places.entry((sign == '-', uri)).or_insert(next);
            if at == next {
                changes.push(Change {
                    sign,
                    uri,
                    before: "",
                    after: "",
                });
            }
            let change = &mut changes[at];
            let (before, after) = match change.sign {
                '+' => ("", entry.after.as_str()),
                '~' => (entry.before.as_str(), entry.after.as_str()),
                _ => (entry.deleted_content.as_deref().unwrap_or_default(), ""),
            };
            if change.before.trim().is_empty() {
                change.before = before;
            }
            if !after.trim().is_empty() {
                change.after = after;
            }
        }
    }
    changes
}

impl Change<'_> {
    /// The lines it took out of the memory, then those it put in, each with its sign.
    fn lines(&self) -> Vec<String> {
        let (before, after) = (written(self.before), written(self.after));
        let is_untold = match self.sign {
            '+' => after.is_empty(),
            '~' => before.is_empty() || after.is_empty(),
            _ => before.is_empty(),
        };
        if is_untold {
            return vec!["the server did not record the text".to_string()];
        }
        let went = without(&before, &after);
        let came = without(&after, &before);
        let went = went.iter().map(|text| format!("- {text}"));
        went.chain(came.iter().map(|text| format!("+ {text}")))
            .collect()
    }
}

/// The lines of a text without the blank ones.
fn written(text: &str) -> Vec<&str> {
    let lines = text.lines().map(str::trim_end);
    lines.filter(|line| !line.is_empty()).collect()
}

/// `lines` without those that are in `others`, each as often as it is there.
fn without<'a>(lines: &[&'a str], others: &[&'a str]) -> Vec<&'a str> {
    let mut left: HashMap<&str, usize> = HashMap::new();
    for line in others {
        *left.entry(*line).or_default() += 1;
    }
    let mut lines = lines.to_vec();
    lines.retain(|line| match left.get_mut(line) {
        Some(times) if *times > 0 => {
            *times -= 1;
            false
        }
        _ => true,
    });
    lines
}
