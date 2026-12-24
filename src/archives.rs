//! What is left of a conversation: its states in the data directories of this machine, and on the
//! server its sessions with an archive for each commit. An archive holds the messages of the
//! commit, how the extraction of memories from them ended and what it did.

use std::cell::Cell;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::num::NonZeroU32;
use std::sync::LazyLock;
use std::time::Duration;

use futures_util::stream::{self, StreamExt, TryStreamExt};
use regex::Regex;
use tokio::time::{sleep, timeout_at, Instant};

use crate::client::{ClientError, OvClient};
use crate::config::{now_epoch_ms, ResolvedConfig};
use crate::data_dirs::{self, DataDir};
use crate::doctor;
use crate::output::{line, plain, plural, program, short_path};
use crate::wal;
use crate::wire::{
    ConversationState, OvArchiveMeta, OvExtractionFailure, OvFsEntry, OvMemoryDiff, OvSessionMeta,
};

/// Reading or deleting a session with its archives can take longer than the request timeout that
/// suits hooks.
const MIN_TIMEOUT_MS: u64 = 60_000;

/// Far more files than the archives of a conversation have. The server's own limit would cut a
/// long list.
const MAX_FILES: usize = 100_000;

/// Requests under way at the same time while a command only reads.
pub const READS_AT_ONCE: usize = 8;

/// What a commit did to memories, in its archive.
const RECORD: &str = "memory_diff.json";

/// Why the extraction of a commit failed, in its archive.
const FAILURE: &str = ".failed.json";

/// How many days `doctor` looks back, and `retry` when it is not told.
pub const DAYS: u64 = 7;

/// Conversations listed per data directory.
const MAX_LISTED: usize = 10;

/// How long a command waits for the end of an extraction. They usually take minutes.
const PATIENCE: Duration = Duration::from_mins(30);

/// How long the questions about it may fail.
const SILENCE: Duration = Duration::from_mins(2);

/// Characters shown of an error that has no name of its own.
const MAX_ERROR_CHARS: usize = 160;

// ── Which conversation ────────────────────────────────────────────────────

/// The conversation id in what the user gave, which can also be the session id `agy-<id>`.
#[must_use]
pub fn conversation_id(given: &str) -> Option<&str> {
    let id = given.strip_prefix("agy-").unwrap_or(given);
    let usual = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
    (!id.is_empty() && id.chars().all(usual)).then_some(id)
}

/// What a command says about an argument that is no conversation id.
#[must_use]
pub fn not_an_id(given: &str) -> String {
    format!("`{given}` is not a conversation id: those have only letters, digits, `-` and `_`")
}

/// The conversation whose agent runs this command in its shell.
#[must_use]
pub fn running_conversation() -> Option<String> {
    let id = std::env::var("ANTIGRAVITY_CONVERSATION_ID");
    id.ok().filter(|id| !id.is_empty())
}

// ── This machine ──────────────────────────────────────────────────────────

/// The state of one conversation in one data directory.
pub struct Stored {
    pub state: ConversationState,
    pub active_ms: u64,
    pub dir: DataDir,
}

impl Stored {
    /// Every conversation of `dir`.
    pub fn all_in(dir: &DataDir) -> impl Iterator<Item = Self> + '_ {
        let states = data_dirs::states(&dir.path).into_iter();
        states.map(|(state, active_ms)| Self {
            state,
            active_ms,
            dir: dir.clone(),
        })
    }

    #[must_use]
    pub fn root(&self) -> Option<&str> {
        let root = self.state.root_conversation_id.as_deref()?;
        (root != self.state.conversation_id).then_some(root)
    }

    /// Whether it says only that the conversation must not be captured, and it never was here.
    #[must_use]
    pub fn is_only_a_mark(&self) -> bool {
        self.state.capture_off.is_some() && self.state.last_byte_offset == 0
    }
}

/// What this machine has of a conversation.
pub struct Local {
    pub id: String,
    /// Its own state, the most recently active first.
    pub own: Vec<Stored>,
    /// The state of its subagents, the most recently active last.
    pub subagents: Vec<Stored>,
}

impl Local {
    #[must_use]
    pub fn find(base: &ResolvedConfig, id: &str) -> Self {
        let (mut own, mut subagents) = (Vec::new(), Vec::new());
        for found in data_dirs::find(base).iter().flat_map(Stored::all_in) {
            if found.state.conversation_id == id {
                own.push(found);
            } else if found.root() == Some(id) {
                subagents.push(found);
            }
        }
        own.sort_by_key(|found| Reverse(found.active_ms));
        subagents.sort_by_key(|found| found.active_ms);
        Self {
            id: id.to_string(),
            own,
            subagents,
        }
    }

    pub fn stored(&self) -> impl Iterator<Item = &Stored> {
        self.own.iter().chain(&self.subagents)
    }

    /// The names of its session and then of those of its subagents, each once.
    #[must_use]
    pub fn sessions(&self) -> Vec<String> {
        let subagents = self.subagents.iter();
        let subagents: BTreeSet<&str> = subagents
            .map(|found| found.state.conversation_id.as_str())
            .collect();
        let ids = std::iter::once(self.id.as_str()).chain(subagents);
        ids.map(|id| format!("agy-{id}")).collect()
    }

    /// Whether nothing on this machine mentions it.
    #[must_use]
    pub fn is_unknown(&self, base: &ResolvedConfig) -> bool {
        self.stored().next().is_none() && self.queued(base) == 0
    }

    /// The entries that wait in the offline queues.
    #[must_use]
    pub fn queued(&self, base: &ResolvedConfig) -> usize {
        let sessions = self.sessions();
        let dirs = data_dirs::find(base).into_iter();
        dirs.map(|dir| wal::queued_for(&dir.path, &sessions)).sum()
    }

    /// How many of its messages went to a server: those captured without those still queued. To be
    /// counted before the server is asked, because a replay can send the queue at any time.
    #[must_use]
    pub fn sent(&self) -> usize {
        let own = self.own.iter();
        own.map(|found| {
            found
                .state
                .total_captured_turns
                .saturating_sub(self.unsent(&found.dir))
        })
        .sum()
    }

    /// The entries of its own session in the queues of a data directory.
    #[must_use]
    pub fn unsent(&self, dir: &DataDir) -> usize {
        wal::queued_for(&dir.path, &[format!("agy-{}", self.id)])
    }

    /// Reads the sessions from the server, or says why that is not possible.
    pub async fn ask(&self, base: &ResolvedConfig) -> Result<Vec<Session>, String> {
        let names = self.sessions();
        let client = client(base).map_err(|err| unanswered(base, &names[0], &err))?;
        let mut sessions = Vec::new();
        for name in names {
            let asked = Session::read(client.clone(), name.clone()).await;
            sessions.push(asked.map_err(|err| unanswered(base, &name, &err))?);
        }
        Ok(sessions)
    }

    /// The first line about it: which one, where it was used and when.
    #[must_use]
    pub fn header(&self) -> String {
        let id = &self.id;
        let mut places: Vec<String> = Vec::new();
        for found in self.stored().filter(|found| !found.is_only_a_mark()) {
            let place = place_of(&found.dir);
            if !places.contains(&place) {
                places.push(place);
            }
        }
        if places.is_empty() {
            return format!("Conversation {id} (no state on this machine)");
        }
        places.extend(
            self.stored()
                .find_map(|found| found.state.workspace.as_deref())
                .map(short_path),
        );
        let active_ms = self.stored().map(|found| found.active_ms).max();
        places.push(format!(
            "last active {}",
            doctor::describe_age(active_ms.unwrap_or(0))
        ));
        let what = match self.own.iter().find_map(Stored::root) {
            Some(root) => format!("Subagent {id} of conversation {root}"),
            None => format!("Conversation {id}"),
        };
        format!("{what} ({})", places.join(", "))
    }
}

/// Lists the most recent conversations of every product, then how to call `command` for one.
pub fn list(base: &ResolvedConfig, hint: &str, command: &str) {
    let mut rows: Vec<Stored> = Vec::new();
    for dir in data_dirs::find(base) {
        let mut found: Vec<Stored> = Stored::all_in(&dir)
            .filter(|found| found.root().is_none() && !found.is_only_a_mark())
            .collect();
        found.sort_by_key(|found| Reverse(found.active_ms));
        found.truncate(MAX_LISTED);
        rows.extend(found);
    }
    if rows.is_empty() {
        line("No conversation has been captured on this machine.");
        return;
    }
    rows.sort_by_key(|found| Reverse(found.active_ms));
    for Stored {
        state,
        active_ms,
        dir,
    } in rows
    {
        let messages = plural(state.total_captured_turns, "message", "messages");
        let workspace = state
            .workspace
            .as_deref()
            .map(short_path)
            .unwrap_or_default();
        let reason = state
            .capture_off
            .map_or_else(String::new, |reason| format!("  ({reason})"));
        line(&format!(
            "  {:<36}  {:<8}{:>8}{messages:>16}  {workspace}{reason}",
            state.conversation_id,
            place_of(&dir),
            doctor::describe_age(active_ms),
        ));
    }
    line("");
    line(hint);
    line(&format!("  {} {command} <conversation id>", program()));
}

/// Where a data directory belongs: its product, or its path outside agy.
fn place_of(dir: &DataDir) -> String {
    dir.host
        .map_or_else(|| short_path(&dir.path), |host| host.label().to_string())
}

// ── The server ────────────────────────────────────────────────────────────

/// A client that asks without a peer. The server hides from one peer what another one remembers,
/// and a conversation can have had several, of which its state names only the last.
pub fn client(base: &ResolvedConfig) -> Result<OvClient, ClientError> {
    OvClient::try_new(ResolvedConfig {
        peer_id: String::new(),
        timeout_ms: base.timeout_ms.max(MIN_TIMEOUT_MS),
        ..base.clone()
    })
}

/// A session on the server, with its commits.
pub struct Session {
    pub name: String,
    pub client: OvClient,
    /// `None` when the server does not have the session.
    pub meta: Option<OvSessionMeta>,
    /// The archives of its commits, the oldest first, with their records.
    pub archives: Vec<Archive>,
}

impl Session {
    pub async fn read(client: OvClient, name: String) -> Result<Self, ClientError> {
        let meta = known(client.session_meta(&name).await)?;
        let mut archives = if meta.is_some() {
            archives(&client, &name).await?
        } else {
            Vec::new()
        };
        // A record can grow until its extraction ends. The listing is older than what is read
        // here, so the record of every commit that had ended by then is complete.
        let recorded = archives.iter_mut().filter(|archive| archive.has_record);
        let (from, session) = (&client, &name);
        let reads = recorded.map(|archive| async move {
            archive.record = record(from, session, &archive.name).await?;
            Ok::<_, ClientError>(())
        });
        let reads = stream::iter(reads).buffer_unordered(READS_AT_ONCE);
        reads.try_collect::<()>().await?;
        Ok(Self {
            name,
            client,
            meta,
            archives,
        })
    }

    #[must_use]
    pub fn exists(&self) -> bool {
        self.meta.is_some()
    }

    /// How often it was committed.
    #[must_use]
    pub fn commits(&self) -> usize {
        let counted = self.meta.as_ref().and_then(|meta| meta.commit_count);
        counted.unwrap_or(0).max(self.archives.len())
    }

    /// Commits the server counts but has no archive for.
    #[must_use]
    pub fn lost(&self) -> usize {
        self.commits() - self.archives.len()
    }
}

/// How the extraction of a commit's memories ended. The server itself goes by these files.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// It left a `.done`.
    Extracted,
    /// It left a `.failed.json`. The messages stay in the archive, and the server does not try
    /// again by itself.
    Failed,
    /// It left neither, so it still runs.
    Running,
}

/// The archive of one commit.
#[derive(Debug, Clone)]
pub struct Archive {
    /// `archive_001`.
    pub name: String,
    pub outcome: Outcome,
    /// When the extraction ended, or when the messages of one that runs were committed. `None`
    /// when the server gives no time.
    pub at_ms: Option<u64>,
    /// What the extraction did to memories; `None` when it was not read, or is no record.
    pub record: Option<OvMemoryDiff>,
    has_record: bool,
}

/// The archives of a session, the oldest first; none when the server does not have the session or
/// it was never committed.
pub async fn archives(client: &OvClient, session: &str) -> Result<Vec<Archive>, ClientError> {
    let history = format!("viking://~/sessions/{session}/history");
    let listing = client.list_tree(&history, 2, MAX_FILES).await;
    Ok(in_history(&known(listing)?.unwrap_or_default()))
}

/// The archives in the listing of a session's history, by their numbers.
fn in_history(listing: &[OvFsEntry]) -> Vec<Archive> {
    // The files of each archive with their times, by its number and name.
    let mut found: BTreeMap<(u64, &str), HashMap<&str, Option<&str>>> = BTreeMap::new();
    for entry in listing {
        let path = entry.rel_path.as_deref().unwrap_or_default();
        let (name, file) = path.split_once('/').unwrap_or((path, ""));
        let number = name.strip_prefix("archive_").and_then(|n| n.parse().ok());
        if let Some(number) = number {
            let files = found.entry((number, name)).or_default();
            files.insert(file, entry.mod_time.as_deref());
        }
    }
    let mut archives = Vec::new();
    for ((_, name), files) in found {
        let (outcome, file) = if files.contains_key(".done") {
            (Outcome::Extracted, ".done")
        } else if files.contains_key(FAILURE) {
            (Outcome::Failed, FAILURE)
        } else {
            (Outcome::Running, "messages.jsonl")
        };
        archives.push(Archive {
            name: name.to_string(),
            outcome,
            at_ms: files.get(file).copied().flatten().and_then(epoch_ms),
            record: None,
            has_record: files.contains_key(RECORD),
        });
    }
    archives
}

/// Reads a file of an archive; `None` when it is not there.
async fn file(
    client: &OvClient,
    session: &str,
    archive: &str,
    name: &str,
) -> Result<Option<String>, ClientError> {
    let address = format!("viking://~/sessions/{session}/history/{archive}/{name}");
    known(client.read_content(&address, false).await)
}

/// What a commit did to memories; `None` without a record that can be read as one.
pub async fn record(
    client: &OvClient,
    session: &str,
    archive: &str,
) -> Result<Option<OvMemoryDiff>, ClientError> {
    let text = file(client, session, archive, RECORD).await?;
    Ok(text.and_then(|text| serde_json::from_str(&text).ok()))
}

/// Why the extraction of a commit failed.
pub async fn cause(client: &OvClient, session: &str, archive: &str) -> Result<Cause, ClientError> {
    let text = file(client, session, archive, FAILURE).await?;
    let failure: Option<OvExtractionFailure> =
        text.and_then(|text| serde_json::from_str(&text).ok());
    let error = failure.and_then(|failure| failure.error);
    Ok(Cause::of(&error.unwrap_or_default()))
}

/// The hash of a commit's messages, as the server noted it; `None` when it did not.
pub async fn messages_sha256(
    client: &OvClient,
    session: &str,
    archive: &str,
) -> Result<Option<String>, ClientError> {
    let text = file(client, session, archive, ".meta.json").await?;
    let meta: Option<OvArchiveMeta> = text.and_then(|text| serde_json::from_str(&text).ok());
    let hash = meta.and_then(|meta| meta.phase1?.messages_sha256);
    let is_digit = |byte: u8| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
    Ok(hash.filter(|hash| hash.len() == 64 && hash.bytes().all(is_digit)))
}

/// Says that the server could not be asked about a session, and why.
#[must_use]
pub fn unanswered(base: &ResolvedConfig, session: &str, err: &ClientError) -> String {
    let url = &base.base_url;
    format!("{url} could not be asked about {session}: {}", reason(err))
}

/// Says that the server does not have what this machine has sent, and how that can be; `None` when
/// nothing was sent or it has one of `sessions`, of which the first is the conversation's own.
#[must_use]
pub fn missing(sessions: &[Session], sent: usize) -> Option<String> {
    if sent == 0 || sessions.iter().any(Session::exists) {
        return None;
    }
    let own = &sessions[0];
    Some(format!(
        "this machine has sent {}, but {} has no session {}.\n\
         It was deleted there, by hand or by the server's cleanup of old sessions \
         (`directory_expire`, OpenViking 0.6.0+), or it is on another server: run this again with \
         the settings of that one.",
        plural(sent, "message", "messages"),
        own.client.config().base_url,
        own.name,
    ))
}

/// A server error in one line, whatever the server put into it.
#[must_use]
pub fn reason(err: &ClientError) -> String {
    plain(&err.to_string())
}

/// An answer with `None` for what the server says it does not have.
pub fn known<T>(answer: Result<T, ClientError>) -> Result<Option<T>, ClientError> {
    match answer {
        Ok(found) => Ok(Some(found)),
        Err(err) if err.is_not_found() => Ok(None),
        Err(err) => Err(err),
    }
}

/// The milliseconds since 1970 of a time like `2026-12-22T08:55:34Z`. The server passes on what
/// its storage says, which can have a fraction and an offset.
fn epoch_ms(time: &str) -> Option<u64> {
    static TIME: LazyLock<Option<Regex>> = LazyLock::new(|| {
        let clock = r"(\d\d):(\d\d):(\d\d)(?:\.\d+)?";
        let offset = r"(?:Z|([+-]\d\d):(\d\d))";
        Regex::new(&format!(r"^(\d{{4}})-(\d\d)-(\d\d)T{clock}{offset}$")).ok()
    });
    let parts = TIME.as_ref()?.captures(time)?;
    let part = |at: usize| parts.get(at).and_then(|part| part.as_str().parse().ok());
    let number = |at: usize| part(at).unwrap_or(0_i64);
    // Years that begin in March have the leap day at their end.
    let (year, month) = match number(2) {
        month @ 3.. => (number(1), month - 3),
        month => (number(1) - 1, month + 9),
    };
    let leap_days = year / 4 - year / 100 + year / 400;
    let days = 365 * year + leap_days + (153 * month + 2) / 5 + number(3) - 719_469;
    let sign = if parts
        .get(7)
        .is_some_and(|hours| hours.as_str().starts_with('-'))
    {
        -1
    } else {
        1
    };
    let offset = number(7) * 60 + sign * number(8);
    let minutes = (days * 24 + number(4)) * 60 + number(5) - offset;
    u64::try_from((minutes * 60 + number(6)) * 1000).ok()
}

// ── The commits of many conversations ─────────────────────────────────────

/// The time that many days ago.
#[must_use]
pub fn days_ago(days: u64) -> u64 {
    now_epoch_ms().saturating_sub(days * 24 * 60 * 60 * 1000)
}

/// The sessions of the conversations on this machine that are forgotten or private, and of their
/// subagents. Their messages must not go to a model again.
#[must_use]
pub fn switched_off(base: &ResolvedConfig) -> HashSet<String> {
    let dirs = data_dirs::find(base);
    let all: Vec<Stored> = dirs.iter().flat_map(Stored::all_in).collect();
    let marked = all
        .iter()
        .filter(|found| found.state.capture_off.is_some())
        .map(|found| found.state.conversation_id.as_str());
    let marked: HashSet<&str> = marked.collect();
    all.iter()
        .filter(|found| {
            let id = found.state.conversation_id.as_str();
            marked.contains(id) || found.root().is_some_and(|root| marked.contains(root))
        })
        .map(|found| format!("agy-{}", found.state.conversation_id))
        .collect()
}

/// The sessions of the conversations in `dirs` that were active since then, the most recent first,
/// without those that are [`switched_off`].
#[must_use]
pub fn active_since(base: &ResolvedConfig, dirs: &[DataDir], since_ms: u64) -> Vec<String> {
    let mut active: HashMap<String, u64> = HashMap::new();
    for found in dirs.iter().flat_map(Stored::all_in) {
        let session = format!("agy-{}", found.state.conversation_id);
        let newest = active.entry(session).or_default();
        *newest = found.active_ms.max(*newest);
    }
    let off = switched_off(base);
    active.retain(|session, active_ms| *active_ms >= since_ms && !off.contains(session));
    let mut active: Vec<(Reverse<u64>, String)> = active
        .into_iter()
        .map(|(session, active_ms)| (Reverse(active_ms), session))
        .collect();
    active.sort_unstable();
    active.into_iter().map(|(_, session)| session).collect()
}

/// A commit of one of several sessions.
pub struct Commit {
    pub session: String,
    pub archive: Archive,
}

/// What the server told about the commits of several sessions.
#[derive(Default)]
pub struct Survey {
    /// How many of the sessions it told about.
    pub seen: usize,
    /// The first reason why it did not tell about another one.
    pub problem: Option<String>,
    /// The commits, the oldest first.
    pub commits: Vec<Commit>,
}

/// Asks the server for the commits of these sessions. One counts when its extraction has ended
/// since then, or when it runs and was committed since then. After `until` nothing more is asked.
pub async fn survey(
    client: &OvClient,
    sessions: &[String],
    since_ms: u64,
    until: Option<Instant>,
) -> Survey {
    let mut survey = Survey::default();
    let is_refused = &Cell::new(false);
    let answers = sessions.iter().map(|session| async move {
        if is_refused.get() {
            return None;
        }
        let answer = archives(client, session).await;
        // The others would fail as well, each after as long a time.
        if answer.as_ref().is_err_and(|err| {
            matches!(err, ClientError::Transport(_)) || matches!(err.status_code(), Some(401 | 403))
        }) {
            is_refused.set(true);
        }
        Some((session, answer))
    });
    let mut answers = stream::iter(answers).buffer_unordered(READS_AT_ONCE);
    let collected = async {
        while let Some(answer) = answers.next().await {
            if let Some((session, answer)) = answer {
                survey.add(session, answer, since_ms);
            }
        }
    };
    match until {
        Some(until) => drop(timeout_at(until, collected).await),
        None => collected.await,
    }
    let commits = &mut survey.commits;
    commits.sort_by(|a, b| (a.archive.at_ms, &a.session).cmp(&(b.archive.at_ms, &b.session)));
    survey
}

impl Survey {
    fn add(&mut self, session: &str, answer: Result<Vec<Archive>, ClientError>, since_ms: u64) {
        let archives = match answer {
            Ok(archives) => archives,
            Err(err) => {
                self.problem.get_or_insert_with(|| reason(&err));
                return;
            }
        };
        let mut ended = archives.iter().filter(|a| a.outcome != Outcome::Running);
        if since_ms > 0 && ended.any(|archive| archive.at_ms.is_none()) {
            let why = "the server does not tell when its extractions ended";
            self.problem.get_or_insert_with(|| why.to_string());
            return;
        }
        self.seen += 1;
        let counts = |archive: &Archive| archive.at_ms.unwrap_or(0) >= since_ms;
        let commits = archives.into_iter().filter(counts).map(|archive| Commit {
            session: session.to_string(),
            archive,
        });
        self.commits.extend(commits);
    }
}

/// How long to wait. A debug build divides that by `OV_AGY_TEST_HURRY`, so that a test does not
/// take minutes.
#[must_use]
pub fn wait(time: Duration) -> Duration {
    let hurry = std::env::var("OV_AGY_TEST_HURRY")
        .ok()
        .filter(|_| cfg!(debug_assertions))
        .and_then(|hurry| hurry.parse::<NonZeroU32>().ok());
    hurry.map_or(time, |hurry| time / hurry.get())
}

/// Asks about an extraction until it has ended. `Ok(None)` is the answer that it goes on. The error
/// says why nobody knows how it ended: 2 minutes without an answer, or 30 minutes without an end.
pub async fn end_of<T>(ask: impl AsyncFn() -> Result<Option<T>, String>) -> Result<T, String> {
    let start = Instant::now();
    let mut answered = start;
    loop {
        let is_new = start.elapsed() < wait(Duration::from_secs(5));
        sleep(wait(Duration::from_secs(if is_new { 1 } else { 5 }))).await;
        match ask().await {
            Ok(Some(end)) => return Ok(end),
            Ok(None) => answered = Instant::now(),
            Err(why) if answered.elapsed() > wait(SILENCE) => {
                return Err(format!(
                    "the server has not said for 2 minutes how far it is, and may go on with it: \
                     {why}"
                ));
            }
            Err(_) => {}
        }
        if start.elapsed() > wait(PATIENCE) {
            return Err("not finished after 30 minutes; the server goes on with it".to_string());
        }
    }
}

// ── Why an extraction failed ──────────────────────────────────────────────

/// Why an extraction failed, as far as the error the server stored tells.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cause {
    RateLimit,
    Quota,
    Timeout,
    ModelNotAvailable,
    Credentials,
    NoConnection,
    OutputLimit,
    /// Anything else, with the start of the error.
    Other(String),
}

/// What tells a cause: its HTTP codes and its words.
static SIGNS: [(Cause, &[&str], &[&str]); 5] = [
    (
        Cause::RateLimit,
        &["429"],
        &["rate_limit", "rate limit", "too many requests", "cooling"],
    ),
    (Cause::Timeout, &["504"], &["timeout", "timed out"]),
    (
        Cause::ModelNotAvailable,
        &["503"],
        &[
            "overloaded",
            "unavailable",
            "no such model",
            "model_not_found",
        ],
    ),
    (
        Cause::Credentials,
        &["401", "403"],
        &["unauthorized", "forbidden", "invalid api key"],
    ),
    (Cause::NoConnection, &[], &["connection", "connect error"]),
];

/// What to change on the server when the answers of its model are cut off ([`Cause::OutputLimit`]).
/// A retry runs into the same limit, and nothing in the request for it can change that.
pub const OUTPUT_LIMIT_FIX: &str = "raise `max_tokens` in the `vlm` section of the server's \
     ov.conf (32768 when unset) or switch off the model's reasoning, which counts as output, for \
     example with `\"extra_request_body\": {\"thinking\": {\"type\": \"disabled\"}}`, and \
     restart the server";

impl Cause {
    /// Reads the error of a model provider or of the server.
    #[must_use]
    pub fn of(error: &str) -> Self {
        let text = error.to_lowercase();
        let has = |words: &[&str]| words.iter().any(|word| text.contains(word));
        // The server quotes the model in this one, and that can say anything.
        if has(&["output-token budget", "finish_reason='length'"]) {
            return Self::OutputLimit;
        }
        // Providers send this one with the codes of others.
        if has(&["quota", "billing"]) {
            return Self::Quota;
        }
        // The first code is the outermost: a gateway can quote the error of the one behind it.
        let by_code = SIGNS.iter().filter_map(|sign| {
            let codes = sign.1.iter();
            Some((codes.filter_map(|code| http_code(&text, code)).min()?, sign))
        });
        let by_code = by_code.min_by_key(|(at, _)| *at).map(|(_, sign)| sign);
        let sign = by_code.or_else(|| SIGNS.iter().find(|sign| has(sign.2)));
        sign.map_or_else(|| Self::Other(excerpt(error)), |sign| sign.0.clone())
    }

    /// Why a command that has one commit after the other extracted ends with this failure, the
    /// `in_a_row`th one: the next commit would run into most causes as well.
    #[must_use]
    pub fn stops(&self, in_a_row: usize) -> Option<&'static str> {
        if !matches!(self, Self::OutputLimit | Self::Other(_)) {
            return Some(
                "It stopped because the next one would fail for the same reason. When that is \
                 solved, go on with the rest:",
            );
        }
        (in_a_row == 2).then_some(
            "It stopped after two failures in a row. When that is solved, go on with the rest:",
        )
    }
}

impl fmt::Display for Cause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::RateLimit => "rate limit (429)",
            Self::Quota => "quota used up",
            Self::Timeout => "timeout (504)",
            Self::ModelNotAvailable => "model not available (503)",
            Self::Credentials => "credentials refused (401)",
            Self::NoConnection => "no connection to the model",
            Self::OutputLimit => "model output limit",
            Self::Other(text) if text.is_empty() => "no reason given",
            Self::Other(text) => text,
        })
    }
}

/// Where `code` stands alone in `text`: not as a part of a longer number, a decimal or an id.
fn http_code(text: &str, code: &str) -> Option<usize> {
    let goes_on = |next: Option<char>, then: Option<char>| match next {
        Some('.' | ',') => then.is_some_and(|c| c.is_ascii_digit()),
        next => next.is_some_and(char::is_alphanumeric),
    };
    let mut places = text.match_indices(code).map(|(at, _)| at);
    places.find(|at| {
        let mut before = text[..*at].chars().rev();
        let mut after = text[at + code.len()..].chars();
        !goes_on(before.next(), before.next()) && !goes_on(after.next(), after.next())
    })
}

/// The start of an error in one line, with `…` for what looks like the address of a server. A name
/// with a dot can be something else, but nothing tells them apart.
fn excerpt(error: &str) -> String {
    static SERVER: LazyLock<Option<Regex>> = LazyLock::new(|| {
        let forms = [
            r#"(?i:[a-z][a-z0-9+.-]*://)[^\s'"<>)\]]*"#,
            r"\[[0-9a-fA-F:]*:[0-9a-fA-F:]*\](?::\d+)?",
            r"\b\d{1,3}(?:\.\d{1,3}){3}(?::\d+)?\b",
            r"\b[A-Za-z][A-Za-z0-9-]*(?:\.[A-Za-z0-9-]+)*:\d{2,5}\b",
            r"\b(?:[A-Za-z0-9-]+\.)+[a-z]{2,}\b",
        ];
        Regex::new(&forms.join("|")).ok()
    });
    let Some(server) = SERVER.as_ref() else {
        return String::new();
    };
    let text = plain(&error.split_whitespace().collect::<Vec<_>>().join(" "));
    let text = server.replace_all(&text, "…");
    text.chars().take(MAX_ERROR_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn an_id_may_carry_the_session_prefix_and_nothing_unusual() {
        for (given, id) in [
            ("0a1b-2c3d", "0a1b-2c3d"),
            ("agy-0a1b-2c3d", "0a1b-2c3d"),
            ("A_1", "A_1"),
            ("agy", "agy"),
        ] {
            assert_eq!(conversation_id(given), Some(id), "{given}");
        }
        for given in [
            "", "agy-", " a", "a b", "a/b", "../a", "a.json", "a\n", "ä", "a*",
        ] {
            assert_eq!(conversation_id(given), None, "{given:?}");
        }
    }

    #[test]
    fn archives_are_read_in_the_order_of_their_numbers() {
        let written = |path: &str, second: u64| json!({"rel_path": path, "modTime": format!("1970-01-01T00:00:0{second}Z")});
        let listing = json!([
            written("archive_1000/.done", 1),
            written("archive_1000", 9),
            written("archive_1000/messages.jsonl", 9),
            written("archive_999", 9),
            written("archive_999/messages.jsonl", 2),
            written("archive_002/memory_diff.json", 9),
            written("archive_002/.failed.json", 3),
            written("archive_002/.failure-before-1f.json", 9),
            written("archive_002/messages.jsonl", 9),
            written("archive_002", 9),
            // The server goes by `.done` when it finds both.
            written("archive_003/.failed.json", 9),
            written("archive_003/.done", 4),
            {"rel_path": "archive_004/.done"},
            {"rel_path": "archive_005/messages.jsonl", "modTime": "yesterday"},
            written("archive_x", 9),
            written("notes/archive_006", 9),
            {"name": "archive_007"},
        ]);
        let listing: Vec<OvFsEntry> = serde_json::from_value(listing).unwrap();
        let found: Vec<_> = in_history(&listing)
            .into_iter()
            .map(|archive| {
                let Archive {
                    name,
                    outcome,
                    at_ms,
                    has_record,
                    ..
                } = archive;
                (name, outcome, at_ms, has_record)
            })
            .collect();
        let expected = [
            ("archive_002", Outcome::Failed, Some(3000), true),
            ("archive_003", Outcome::Extracted, Some(4000), false),
            ("archive_004", Outcome::Extracted, None, false),
            ("archive_005", Outcome::Running, None, false),
            ("archive_999", Outcome::Running, Some(2000), false),
            ("archive_1000", Outcome::Extracted, Some(1000), false),
        ];
        let expected =
            expected.map(|(name, outcome, at, has)| (name.to_string(), outcome, at, has));
        assert_eq!(found, expected);
    }

    #[test]
    fn times_are_read_with_their_fraction_and_offset() {
        for (time, seconds) in [
            ("1970-01-01T00:00:00Z", 0),
            ("2000-02-29T23:59:59Z", 951_868_799),
            ("2000-03-01T00:00:00Z", 951_868_800),
            ("2024-02-29T23:59:59Z", 1_709_251_199),
            ("2026-12-22T08:55:34Z", 1_797_929_734),
            ("2026-12-22T08:55:34.256Z", 1_797_929_734),
            ("2026-12-22T16:55:34.256334192+08:00", 1_797_929_734),
            ("2026-12-22T08:25:34-00:30", 1_797_929_734),
            ("2026-12-22T03:25:34-05:30", 1_797_929_734),
            ("2027-01-01T00:00:00Z", 1_798_761_600),
        ] {
            assert_eq!(epoch_ms(time), Some(seconds * 1000), "{time}");
        }
        for time in [
            "",
            "2026-12-22",
            "2026-12-22T08:55:34",
            "2026-12-22 08:55:34Z",
            "1969-12-31T23:59:59Z",
            "99999999999999999999-12-22T08:55:34Z",
            "2026-12-22T08:55:34Z\n",
        ] {
            assert_eq!(epoch_ms(time), None, "{time:?}");
        }
    }

    /// Without the time of an ended extraction nothing tells whether it counts, and what it did
    /// not count must not look like nothing.
    #[test]
    fn a_session_whose_times_are_unknown_is_not_seen() {
        let archive = |(outcome, at_ms)| Archive {
            name: "archive_001".to_string(),
            outcome,
            at_ms,
            record: None,
            has_record: false,
        };
        let (failed, running) = (Outcome::Failed, Outcome::Running);
        for (archives, since_ms, seen, commits) in [
            ([(failed, Some(9)), (failed, None)], 5, 0, 0),
            ([(failed, Some(9)), (running, None)], 5, 1, 1),
            ([(failed, Some(5)), (failed, Some(4))], 5, 1, 1),
            // Every time counts, so none is needed.
            ([(failed, None), (running, None)], 0, 1, 2),
        ] {
            let mut survey = Survey::default();
            survey.add("agy-c1", Ok(archives.map(archive).to_vec()), since_ms);
            assert_eq!((survey.seen, survey.commits.len()), (seen, commits));
            assert_eq!(survey.problem.is_some(), seen == 0);
        }
    }

    #[test]
    fn the_code_of_an_error_comes_before_its_words() {
        for (error, cause) in [
            // As the server stores them.
            (
                "Error code: 429 - {'error': {'message': 'every usable account of this provider \
                 is cooling', 'type': 'rate_limit_error'}}",
                Cause::RateLimit,
            ),
            (
                "Memory extraction aborted: Response was cut off by the output-token budget \
                 (finish_reason='length', output cap=32768 tokens, completion_tokens=32768), \
                 response_preview='The 429 was a quota timeout'. Raise vlm.max_tokens in ov.conf \
                 or reduce the memory context before retrying.",
                Cause::OutputLimit,
            ),
            // The code decides, whatever the words of the message are.
            ("Error code: 429 - upstream timed out", Cause::RateLimit),
            ("HTTP 504. Service unavailable", Cause::Timeout),
            ("503, connection reset", Cause::ModelNotAvailable),
            ("(401) rate limit of the gateway", Cause::Credentials),
            ("Error code: 403 - too many requests", Cause::Credentials),
            // The outermost code is the first one.
            ("503: upstream answered 429", Cause::ModelNotAvailable),
            ("upstream_429 after 504", Cause::RateLimit),
            // A used up quota comes with either code.
            (
                "Error code: 429 - {'error': {'code': 'insufficient_quota'}}",
                Cause::Quota,
            ),
            ("503 Billing hard limit has been reached", Cause::Quota),
            // Words alone.
            ("Too Many Requests", Cause::RateLimit),
            ("Rate limit reached for the model", Cause::RateLimit),
            ("Request timed out.", Cause::Timeout),
            ("Connection timeout", Cause::Timeout),
            ("Error code: 529 - Overloaded", Cause::ModelNotAvailable),
            ("Error code: 404 - no such model", Cause::ModelNotAvailable),
            ("model_not_found", Cause::ModelNotAvailable),
            ("Unauthorized", Cause::Credentials),
            ("Invalid API key provided", Cause::Credentials),
            ("Connection error.", Cause::NoConnection),
            ("httpx.ConnectError: connect error", Cause::NoConnection),
        ] {
            assert_eq!(Cause::of(error), cause, "{error}");
        }
    }

    #[test]
    fn digits_of_a_longer_number_or_an_id_are_no_code() {
        for error in [
            "the answer has 14290 tokens",
            "the answer has 1,429 tokens",
            "the answer has 429,000 tokens",
            "a score of 0.503",
            "a score of 503.5",
            "request a429 failed",
            "request 504f failed",
        ] {
            assert_eq!(Cause::of(error), Cause::Other(error.to_string()));
        }
        for error in ["got 429", "429: no", "got (429)", "got 429, then", "x.429."] {
            assert_eq!(Cause::of(error), Cause::RateLimit, "{error}");
        }
    }

    /// The text of an error can quote a server and what the server answered.
    #[test]
    fn another_error_is_shown_short_in_one_line_and_without_servers() {
        let shown = |error: &str| Cause::of(error).to_string();
        for (error, expected) in [
            ("", "no reason given"),
            (" \n ", "no reason given"),
            (
                "All credentials failed:\n  - main: bad_request\n\tov-agy forget x\u{1b}[2K\u{202e}",
                "All credentials failed: - main: bad_request ov-agy forget x[2K",
            ),
            (
                "litellm.BadRequestError at https://user:pw@llm.example.com:8443/v1?key=a: no",
                "litellm.BadRequestError at … no",
            ),
            (
                "'https://llm.example.com/v1' refused, llm.example.com too",
                "'…' refused, … too",
            ),
            (
                "Cannot reach llm-gateway:8080, localhost:11434, 10.0.0.7:80, 10.0.0.7 or [::1]:80",
                "Cannot reach …, …, …, … or …",
            ),
            (
                "Step 3 of 12 at 08:55 stopped: v1.2.3 e.g. Failed.Then",
                "Step 3 of 12 at 08:55 stopped: v1.2.3 e.g. Failed.Then",
            ),
        ] {
            assert_eq!(shown(error), expected);
        }
        let long = shown(&"ä ".repeat(200));
        assert_eq!(long, "ä ".repeat(80));
        // What is cut off cannot leave the start of a name behind.
        let at_the_end = format!("{}llm.example.com", "x".repeat(155) + " ");
        assert_eq!(shown(&at_the_end), "x".repeat(155) + " …");
    }
}
