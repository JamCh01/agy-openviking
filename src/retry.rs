//! `ov-agy retry`: the commits whose extraction failed, and with `--yes` their extraction once
//! more, which the server never does by itself. Each one costs several calls of its model. So they
//! run one after the other, none is started twice, and it stops when the next one would only fail
//! as well.

use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use futures_util::stream::{self, StreamExt};
use tokio::time::sleep;

use crate::archives::{
    self, conversation_id, reason, wait, Cause, Commit, Local, Outcome, DAYS, READS_AT_ONCE,
};
use crate::cli::RetryArgs;
use crate::client::{ClientError, OvClient};
use crate::config::ResolvedConfig;
use crate::data_dirs;
use crate::doctor::describe_age;
use crate::learned;
use crate::output::{self, line, plain, plural, program, MAX_ADDRESSES};

/// How long it waits for the end of one extraction. They usually take minutes.
const PATIENCE: Duration = Duration::from_mins(30);

/// How long the questions about it may fail.
const SILENCE: Duration = Duration::from_mins(2);

/// What the server needs after an extraction before it takes on the next one of a session.
const PAUSE: Duration = Duration::from_secs(1);

/// Lists the failed commits, or with `--yes` retries them. Returns 0 when it showed them, or when
/// everything it started was extracted; 1 when something failed or was not finished, when it had
/// to stop, or when it could not look at everything; and 2 for a wrong id.
pub async fn run(args: RetryArgs) -> i32 {
    let base = ResolvedConfig::load(None);
    let choice = match choose(&base, &args) {
        Ok(choice) => choice,
        Err(exit_code) => return exit_code,
    };
    let client = match archives::client(&base) {
        Ok(client) => client,
        Err(err) => return failed(&reason(&err)),
    };
    let sessions = &choice.sessions;
    let survey = archives::survey(&client, sessions, choice.since_ms, None).await;
    let is_partial = survey.seen < sessions.len();
    if is_partial {
        let (unseen, all) = (sessions.len() - survey.seen, sessions.len());
        let why = survey.problem.unwrap_or_default();
        let url = &base.base_url;
        let exit_code = failed(&format!(
            "{url} could not be asked about {unseen} of {}: {why}",
            plural(all, "conversation", "conversations")
        ));
        if survey.seen == 0 {
            return exit_code;
        }
    } else if args.conversation_id.is_some() && survey.commits.is_empty() {
        let (session, url) = (&sessions[0], &base.base_url);
        let id = session.strip_prefix("agy-").unwrap_or(session);
        return failed(&format!(
            "nothing was found for {id}: there is no commit of {session} at {url}"
        ));
    }

    let mut commits = survey.commits;
    commits.retain(|commit| commit.archive.outcome == Outcome::Failed);
    let limit = args.limit.map_or(usize::MAX, NonZeroUsize::get);
    let selection = Selection {
        chosen: limit.min(commits.len()),
        commits,
        scope: choice.scope,
        command: command(&args),
    };
    let exit_code = if selection.commits.is_empty() {
        line(&if is_partial {
            "No commit it could look at failed.".to_string()
        } else {
            format!("No commit {} failed.", selection.scope)
        });
        0
    } else if args.yes {
        selection.retry(&base, &client).await
    } else {
        selection.show(&client).await
    };
    exit_code.max(i32::from(is_partial))
}

// ── Which commits ─────────────────────────────────────────────────────────

/// The conversations to look at.
struct Choice {
    sessions: Vec<String>,
    /// What ended before that does not count.
    since_ms: u64,
    /// `of the last 7 days`.
    scope: String,
}

/// Takes the conversation on the command line, else all that `doctor` would look at. The error is
/// the exit code after saying why there is none.
fn choose(base: &ResolvedConfig, args: &RetryArgs) -> Result<Choice, i32> {
    let Some(given) = &args.conversation_id else {
        let days = args.days.unwrap_or(DAYS);
        let since_ms = archives::days_ago(days);
        return Ok(Choice {
            sessions: archives::active_since(base, &data_dirs::find(base), since_ms),
            since_ms,
            scope: match days {
                1 => "of the last day".to_string(),
                days => format!("of the last {days} days"),
            },
        });
    };
    let Some(id) = conversation_id(given) else {
        return Err(output::usage("retry", &archives::not_an_id(given)));
    };
    let off = archives::switched_off(base);
    let mut sessions = Local::find(base, id).sessions();
    if off.contains(&sessions[0]) {
        return Err(failed(&format!(
            "{id} is forgotten or private, so its messages do not go to a model again"
        )));
    }
    sessions.retain(|session| !off.contains(session));
    let subagents = if sessions.len() > 1 {
        " and its subagents"
    } else {
        ""
    };
    Ok(Choice {
        sessions,
        since_ms: 0,
        scope: format!("of conversation {id}{subagents}"),
    })
}

/// The indented command that retries the same commits.
fn command(args: &RetryArgs) -> String {
    let mut command = format!("  {} retry", program());
    let days = args.days.map(|days| format!("--days {days}"));
    let limit = args.limit.map(|limit| format!("--limit {limit}"));
    let id = args.conversation_id.as_deref().and_then(conversation_id);
    for option in [id.map(str::to_string), days, limit].into_iter().flatten() {
        command = format!("{command} {option}");
    }
    command + " --yes"
}

/// The failed commits, the oldest failure first.
struct Selection {
    commits: Vec<Commit>,
    /// How many of them to retry at most.
    chosen: usize,
    scope: String,
    command: String,
}

impl Selection {
    fn count(&self) -> String {
        let count = plural(self.commits.len(), "failed commit", "failed commits");
        format!("{count} {}", self.scope)
    }

    /// Lists what `--yes` would retry.
    async fn show(&self, client: &OvClient) -> i32 {
        let shown = &self.commits[..self.chosen.min(MAX_ADDRESSES)];
        let causes = shown.iter().map(|commit| async move {
            match archives::cause(client, &commit.session, &commit.archive.name).await {
                Ok(cause) => cause.to_string(),
                Err(err) => format!("the reason could not be read: {}", reason(&err)),
            }
        });
        let causes = stream::iter(causes).buffered(READS_AT_ONCE);
        let causes: Vec<String> = causes.collect().await;
        let order = match self.commits.len() {
            1 => String::new(),
            all if self.chosen < all => format!(", the oldest {}", self.chosen),
            _ => ", the oldest first".to_string(),
        };
        line(&format!("{}{order}:", self.count()));
        for (commit, cause) in shown.iter().zip(causes) {
            let age = commit.archive.at_ms;
            let age = age.map_or_else(|| "?".to_string(), describe_age);
            row(commit, &format!("{age:<10}{cause}"));
        }
        if self.chosen > shown.len() {
            line(&format!("  … and {} more", self.chosen - shown.len()));
        }
        line("");
        line(
            "Nothing has been retried. With --yes the server extracts memories from these commits \
             again, one after the other. Each one takes several calls of its model, and some \
             minutes.",
        );
        line(&self.command);
        0
    }

    /// Has the server extract one commit after the other, and says what came of each.
    async fn retry(&self, base: &ResolvedConfig, client: &OvClient) -> i32 {
        let heading = if self.chosen < self.commits.len() {
            format!("Retrying at most {} of {}", self.chosen, self.count())
        } else {
            format!("Retrying {}", self.count())
        };
        let order = if self.chosen > 1 {
            ", the oldest first"
        } else {
            ""
        };
        line(&format!("{heading}{order}:"));

        let mut tally = Tally::default();
        let mut busy: HashSet<&str> = HashSet::new();
        let mut in_a_row = 0;
        let mut go_on = "Go on with the rest:";
        for commit in &self.commits {
            if tally.started() == self.chosen {
                break;
            }
            let session = commit.session.as_str();
            let attempt = if busy.contains(session) {
                Attempt::Busy
            } else if archives::switched_off(base).contains(session) {
                // The user can have forgotten it while the last one ran.
                Attempt::Skipped("its conversation is forgotten or private".to_string())
            } else {
                if tally.started() > 0 {
                    sleep(wait(PAUSE)).await;
                }
                attempt(client, commit).await
            };
            match attempt {
                Attempt::Extracted(what) => {
                    row(commit, &format!("extracted{what}"));
                    tally.extracted += 1;
                    in_a_row = 0;
                }
                Attempt::Failed(cause) => {
                    row(commit, &format!("failed again: {cause}"));
                    tally.failed += 1;
                    in_a_row += 1;
                    if !matches!(cause, Cause::OutputLimit | Cause::Other(_)) {
                        go_on = "It stopped because the next one would fail for the same reason. \
                                 When that is solved, go on with the rest:";
                        break;
                    }
                    if in_a_row == 2 {
                        go_on = "It stopped after two failures in a row. When that is solved, go \
                                 on with the rest:";
                        break;
                    }
                }
                Attempt::Unfinished(why) => {
                    row(commit, &why);
                    tally.unfinished += 1;
                    go_on = "When that has ended, go on with the rest:";
                    break;
                }
                Attempt::Skipped(why) => {
                    row(commit, &format!("skipped: {why}"));
                    tally.skipped += 1;
                }
                Attempt::Busy => {
                    row(commit, "skipped: the server is working on this session");
                    tally.skipped += 1;
                    busy.insert(session);
                }
                Attempt::Stop(why) => {
                    failed(&why);
                    tally.is_stopped = true;
                    go_on = "When that is solved, go on with the rest:";
                    break;
                }
            }
        }
        let left = self.commits.len() - tally.started() - tally.skipped;
        line("");
        if left > 0 {
            line(&format!("{} {go_on}", tally.counts(left)));
            line(&self.command);
        } else {
            line(&tally.counts(left));
        }
        i32::from(tally.is_stopped || tally.failed + tally.unfinished > 0)
    }
}

/// What came of the commits so far.
#[derive(Default)]
struct Tally {
    extracted: usize,
    failed: usize,
    unfinished: usize,
    skipped: usize,
    is_stopped: bool,
}

impl Tally {
    fn started(&self) -> usize {
        self.extracted + self.failed + self.unfinished
    }

    /// `2 extracted, 1 left.`
    fn counts(&self, left: usize) -> String {
        let counts = [
            (self.extracted, "extracted"),
            (self.failed, "failed again"),
            (self.unfinished, "not finished"),
            (self.skipped, "skipped"),
            (left, "left"),
        ];
        let counts = counts.iter().filter(|(n, _)| *n > 0);
        let counts: Vec<String> = counts.map(|(n, what)| format!("{n} {what}")).collect();
        format!("{}.", counts.join(", "))
    }
}

/// One row: the conversation, the archive, and what there is to say about it.
fn row(commit: &Commit, text: &str) {
    let id = commit.session.strip_prefix("agy-");
    let id = id.unwrap_or(&commit.session);
    line(&format!("  {id:<36}  {:<13}{text}", commit.archive.name));
}

fn failed(message: &str) -> i32 {
    output::failed("retry", message)
}

// ── One retry ─────────────────────────────────────────────────────────────

/// What came of the retry of one commit.
enum Attempt {
    /// It worked, and did this to the memories.
    Extracted(String),
    Failed(Cause),
    /// It was started, and how it ended is not known.
    Unfinished(String),
    /// It cannot be retried, for a reason of its own.
    Skipped(String),
    /// The server is working on the session, so its other commits have to wait as well.
    Busy,
    /// The server takes no retries, or nobody knows whether it took this one.
    Stop(String),
}

/// Has the server extract a commit again, and waits for the end.
async fn attempt(client: &OvClient, commit: &Commit) -> Attempt {
    let (session, archive) = (commit.session.as_str(), commit.archive.name.as_str());
    let hash = match archives::messages_sha256(client, session, archive).await {
        Ok(Some(hash)) => hash,
        Ok(None) => {
            let why = "it cannot be retried: the server has no hash of its messages";
            return Attempt::Skipped(why.to_string());
        }
        Err(err) => return Attempt::Stop(archives::unanswered(client.config(), session, &err)),
    };

    let url = &client.config().base_url;
    let unconfirmed = |answer: &str| {
        Attempt::Stop(format!(
            "{url} did not confirm the retry of {archive} of {session}: {answer}"
        ))
    };
    let reply = match client.retry_archive(session, archive, &hash).await {
        Ok(reply) => reply,
        Err(err) => {
            return match &err {
                ClientError::HttpStatus {
                    status: 412,
                    message,
                    ..
                } => Attempt::Skipped(format!("it cannot be retried: {message}")),
                // The server answers an unknown path with the code of a missing archive.
                ClientError::HttpStatus { message, .. }
                    if err.is_not_found() && message != "Not Found" =>
                {
                    Attempt::Skipped("the server does not have it any more".to_string())
                }
                ClientError::HttpStatus {
                    status: 404 | 405, ..
                } => Attempt::Stop(format!(
                    "{url} cannot retry a commit; OpenViking can since 0.5.4"
                )),
                _ => unconfirmed(&reason(&err)),
            };
        }
    };
    let why = reply.reason.unwrap_or_default();
    match (reply.status.as_str(), why.as_str(), reply.task_id) {
        ("accepted", _, Some(task)) => {
            row(commit, "started");
            wait_for(client, commit, &task).await
        }
        ("skipped", "already_covered", _) => {
            Attempt::Skipped("a later commit has covered its messages".to_string())
        }
        ("skipped", "archive_owned" | "session_busy", _) => Attempt::Busy,
        (status, _, _) => unconfirmed(&plain(&format!("{status}: {why}"))),
    }
}

/// Waits for the end of the task that extracts a commit again.
async fn wait_for(client: &OvClient, commit: &Commit, task: &str) -> Attempt {
    let start = Instant::now();
    let mut answered = start;
    loop {
        let is_new = start.elapsed() < wait(Duration::from_secs(5));
        sleep(wait(Duration::from_secs(if is_new { 1 } else { 5 }))).await;
        match client.task(task).await {
            Ok(task) => match task.status.as_str() {
                "completed" => return Attempt::Extracted(result(client, commit).await),
                "failed" => return Attempt::Failed(Cause::of(&task.error.unwrap_or_default())),
                "cancelled" => return Attempt::Failed(Cause::Other("cancelled".to_string())),
                _ => answered = Instant::now(),
            },
            Err(err) if answered.elapsed() > wait(SILENCE) => {
                return Attempt::Unfinished(format!(
                    "the server has not said for 2 minutes how far it is, and may go on with it: \
                     {}",
                    reason(&err)
                ));
            }
            Err(_) => {}
        }
        if start.elapsed() > wait(PATIENCE) {
            let why = "not finished after 30 minutes; the server goes on with it";
            return Attempt::Unfinished(why.to_string());
        }
    }
}

/// What a retry that worked did to the memories, as the end of a sentence.
async fn result(client: &OvClient, commit: &Commit) -> String {
    match archives::record(client, &commit.session, &commit.archive.name).await {
        Ok(Some(record)) => format!(": {}", learned::summary(&record)),
        Ok(None) => "; the server kept no record of what it did".to_string(),
        Err(err) => format!("; what it did could not be read: {}", reason(&err)),
    }
}
