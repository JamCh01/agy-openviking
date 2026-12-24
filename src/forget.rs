//! `ov-agy forget`: what `OpenViking` and this machine keep of one conversation, and with `--yes`
//! its deletion. A second run can pick up after any step, because of their order: the marks first,
//! so that nothing new is captured, then the offline queue, the memories, and last the sessions,
//! which hold the list of the memories.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::Result;
use futures_util::stream::{self, StreamExt, TryStreamExt};

use crate::cli::ForgetArgs;
use crate::client::{ClientError, OvClient};
use crate::config::{self, ResolvedConfig};
use crate::data_dirs::{self, DataDir};
use crate::doctor;
use crate::hooks::post_invocation::plural;
use crate::wal;
use crate::wire::{
    ConversationState, OvFsEntry, OvMemoryChange, OvMemoryDiff, OvMemoryFields, OvSessionMeta,
};

/// The reason it writes into `ConversationState::capture_off`.
const REASON: &str = "forgotten";

/// How long it waits for each lock, as long as one worker waits for another.
const LOCK_WAIT: Duration = Duration::from_mins(1);

/// Deleting a session with its archives can take longer than the request timeout that suits
/// hooks.
const MIN_TIMEOUT_MS: u64 = 60_000;

/// Far more files than the archives of a conversation have. The server's own limit would cut a
/// long list.
const MAX_FILES: usize = 100_000;

/// Requests under way at the same time while it only reads.
const READS_AT_ONCE: usize = 8;

/// What a commit did to memories, in its archive.
const RECORD: &str = "memory_diff.json";

/// Conversations listed per data directory.
const MAX_LISTED: usize = 10;

/// Addresses shown of a group that stays; the rest is counted.
const MAX_ADDRESSES: usize = 20;

/// The exit code for a wrong id, as for a command-line usage error.
const EXIT_USAGE: i32 = 2;

/// Previews what would be deleted, or with `--yes` deletes it. Returns 0 when every step worked,
/// 1 when one failed or nothing was found, and 2 for a missing or wrong id.
pub async fn run(args: ForgetArgs) -> i32 {
    if args.yes && args.conversation_id.is_none() {
        return usage("--yes needs the id of the conversation on the command line");
    }
    let base = ResolvedConfig::load(None);
    let here = std::env::var("ANTIGRAVITY_CONVERSATION_ID");
    let here = here.ok().filter(|id| !id.is_empty());
    let Some(given) = args.conversation_id.or(here) else {
        list(&base);
        return 0;
    };
    let Some(id) = conversation_id(&given) else {
        return usage(&format!(
            "`{given}` is not a conversation id: those have only letters, digits, `-` and `_`"
        ));
    };

    let local = Local::find(&base, id);
    if local.is_unknown(&base) {
        match local.ask(&base).await {
            Ok(sessions) if sessions.iter().any(Session::exists) => {}
            Ok(_) => {
                return failed(&format!(
                    "nothing was found for {id}: no state on this machine and no session agy-{id} \
                     at {}",
                    base.base_url
                ))
            }
            Err(reason) => return failed(&reason),
        }
    }
    line(&local.header());
    if args.yes {
        delete(&base, &local, args.memories).await
    } else {
        preview(&base, &local, args.memories).await
    }
}

/// The conversation id in what the user gave, which can also be the session id `agy-<id>`.
fn conversation_id(given: &str) -> Option<&str> {
    let id = given.strip_prefix("agy-").unwrap_or(given);
    let usual = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
    (!id.is_empty() && id.chars().all(usual)).then_some(id)
}

// ── This machine ──────────────────────────────────────────────────────────

/// The state of one conversation in one data directory.
struct Stored {
    state: ConversationState,
    active_ms: u64,
    dir: DataDir,
}

impl Stored {
    /// Every conversation of `dir`.
    fn all_in(dir: &DataDir) -> impl Iterator<Item = Self> + '_ {
        let states = data_dirs::states(&dir.path).into_iter();
        states.map(|(state, active_ms)| Self {
            state,
            active_ms,
            dir: dir.clone(),
        })
    }

    fn root(&self) -> Option<&str> {
        let root = self.state.root_conversation_id.as_deref()?;
        (root != self.state.conversation_id).then_some(root)
    }

    /// Whether it says only that the conversation must not be captured, and it never was here.
    fn is_only_a_mark(&self) -> bool {
        self.state.capture_off.is_some() && self.state.last_byte_offset == 0
    }
}

/// What this machine has of a conversation.
struct Local {
    id: String,
    /// Its own state, the most recently active first.
    own: Vec<Stored>,
    /// The state of its subagents, the most recently active last.
    subagents: Vec<Stored>,
}

impl Local {
    fn find(base: &ResolvedConfig, id: &str) -> Self {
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

    fn stored(&self) -> impl Iterator<Item = &Stored> {
        self.own.iter().chain(&self.subagents)
    }

    /// The names of its session and then of those of its subagents, each once.
    fn sessions(&self) -> Vec<String> {
        let subagents = self.subagents.iter();
        let subagents: BTreeSet<&str> = subagents
            .map(|found| found.state.conversation_id.as_str())
            .collect();
        let ids = std::iter::once(self.id.as_str()).chain(subagents);
        ids.map(|id| format!("agy-{id}")).collect()
    }

    /// Whether it was never captured on this machine, which then knows no subagents of it either.
    fn is_from_elsewhere(&self) -> bool {
        self.own.iter().all(Stored::is_only_a_mark)
    }

    /// Whether nothing on this machine mentions it.
    fn is_unknown(&self, base: &ResolvedConfig) -> bool {
        self.stored().next().is_none() && self.queued(base) == 0
    }

    /// The entries that wait in the offline queues.
    fn queued(&self, base: &ResolvedConfig) -> usize {
        let sessions = self.sessions();
        let dirs = data_dirs::find(base).into_iter();
        dirs.map(|dir| wal::queued_for(&dir.path, &sessions)).sum()
    }

    /// How many of its messages went to a server: those captured without those still queued.
    fn sent(&self) -> usize {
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
    fn unsent(&self, dir: &DataDir) -> usize {
        wal::queued_for(&dir.path, &[format!("agy-{}", self.id)])
    }

    /// Whether all of it is marked already.
    fn is_forgotten(&self) -> bool {
        !self.own.is_empty() && self.stored().all(|found| found.state.capture_off.is_some())
    }

    /// Switches the capture off for the conversation and its subagents, and returns what this
    /// machine has afterwards.
    fn mark(&self, base: &ResolvedConfig) -> Result<Self> {
        let mark = |dir: &Path, id: &str| {
            config::mark_capture_off(&with_data_dir(base, dir), id, REASON, LOCK_WAIT)
        };
        // Every directory, because the conversation can continue in another agy product. The one it
        // was used in last comes last, because `status` looks for the newest state.
        let mut dirs = data_dirs::find(base);
        dirs.sort_by_cached_key(|dir| {
            let own = self.own.iter().find(|found| found.dir == *dir);
            let newest = data_dirs::conversations(&dir.path).1;
            (own.map(|found| found.active_ms), newest)
        });
        for dir in dirs.iter().filter(|dir| dir.path.is_dir()) {
            mark(&dir.path, &self.id)?;
        }
        // The worker of a subagent writes down which conversation it belongs to before it looks for
        // the mark above, so whichever this look does not find has seen the mark.
        for subagent in &Self::find(base, &self.id).subagents {
            mark(&subagent.dir.path, &subagent.state.conversation_id)?;
        }
        // The workers this waited for have saved their state.
        Ok(Self::find(base, &self.id))
    }

    /// What the marks cover.
    fn capture(&self) -> String {
        if self.own.is_empty() {
            return "no data directory on this machine to mark".to_string();
        }
        let is_subagent = self.own.iter().any(|found| found.root().is_some());
        let kind = if is_subagent {
            "subagent"
        } else {
            "conversation"
        };
        match self.sessions().len() - 1 {
            0 => format!("off for this {kind}"),
            n => format!(
                "off for this {kind} and {}",
                plural(n, "subagent", "subagents")
            ),
        }
    }

    /// Removes what waits in the offline queues and returns the number of entries.
    fn purge(&self, base: &ResolvedConfig) -> Result<usize> {
        let sessions = self.sessions();
        let mut removed = 0;
        for dir in data_dirs::find(base) {
            let unsent = self.unsent(&dir);
            removed += wal::purge_sessions(&with_data_dir(base, &dir.path), &sessions, LOCK_WAIT)?;
            self.uncount(base, &dir, unsent)?;
        }
        Ok(removed)
    }

    /// Takes messages out of the number captured, so that a later run does not look for them on the
    /// server.
    fn uncount(&self, base: &ResolvedConfig, dir: &DataDir, messages: usize) -> Result<()> {
        let mut own = self.own.iter();
        let counted = own.any(|found| found.dir == *dir && found.state.total_captured_turns > 0);
        if messages > 0 && counted {
            let cfg = with_data_dir(base, &dir.path);
            config::update_conversation_state(&cfg, &self.id, |state| {
                state.total_captured_turns = state.total_captured_turns.saturating_sub(messages);
            })?;
        }
        Ok(())
    }

    /// Reads the sessions from the server, or says why that is not possible.
    async fn ask(&self, base: &ResolvedConfig) -> Result<Vec<Session>, String> {
        let why = |name: &str, err: &ClientError| {
            let url = &base.base_url;
            format!("{url} could not be asked about {name}: {}", reason(err))
        };
        let names = self.sessions();
        let client = client(base).map_err(|err| why(&names[0], &err))?;
        let mut sessions = Vec::new();
        for name in names {
            let asked = Session::read(client.clone(), name.clone()).await;
            sessions.push(asked.map_err(|err| why(&name, &err))?);
        }
        Ok(sessions)
    }

    fn header(&self) -> String {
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

/// `base` for another data directory of this machine.
fn with_data_dir(base: &ResolvedConfig, dir: &Path) -> ResolvedConfig {
    ResolvedConfig {
        state_dir: dir.to_path_buf(),
        ..base.clone()
    }
}

/// A client that asks without a peer. The server hides from one peer what another one remembers,
/// and a conversation can have had several, of which its state names only the last.
fn client(base: &ResolvedConfig) -> Result<OvClient, ClientError> {
    OvClient::try_new(ResolvedConfig {
        peer_id: String::new(),
        timeout_ms: base.timeout_ms.max(MIN_TIMEOUT_MS),
        ..base.clone()
    })
}

// ── The server ────────────────────────────────────────────────────────────

/// A session on the server, with the records of what its commits did to memories.
struct Session {
    name: String,
    client: OvClient,
    /// `None` when the server does not have the session.
    meta: Option<OvSessionMeta>,
    commits: usize,
    records: Vec<OvMemoryDiff>,
    /// Commits that have ended without a record.
    unrecorded: usize,
    /// The commit whose extraction has not ended.
    running: Option<String>,
}

impl Session {
    async fn read(client: OvClient, name: String) -> Result<Self, ClientError> {
        let mut session = Self {
            meta: known(client.session_meta(&name).await)?,
            name,
            client,
            commits: 0,
            records: Vec::new(),
            unrecorded: 0,
            running: None,
        };
        let Some(meta) = &session.meta else {
            return Ok(session);
        };
        let history = session.history();
        let listing = session.client.list_tree(&history, 2, MAX_FILES).await;
        let listing = known(listing)?.unwrap_or_default();
        let archives = archives(&listing);
        session.commits = meta.commit_count.unwrap_or(0).max(archives.len());
        session.unrecorded = session.commits - archives.len();

        // A record can grow until its extraction ends. The listing is older than what is read
        // here, so the record of every commit that had ended by then is complete.
        let reads = archives.values().map(|(archive, files)| {
            let (session, listed) = (&session, files.contains(RECORD));
            async move {
                if listed {
                    session.record(archive).await
                } else {
                    Ok(None)
                }
            }
        });
        let reads = stream::iter(reads).buffered(READS_AT_ONCE);
        let records: Vec<Option<OvMemoryDiff>> = reads.try_collect().await?;
        for ((archive, files), record) in archives.values().zip(records) {
            // The server itself tells by these two files whether an extraction has ended.
            if !files.contains(".done") && !files.contains(".failed.json") {
                session.running = Some((*archive).to_string());
            } else if record.is_none() {
                session.unrecorded += 1;
            }
            session.records.extend(record);
        }
        Ok(session)
    }

    fn exists(&self) -> bool {
        self.meta.is_some()
    }

    fn history(&self) -> String {
        format!("viking://~/sessions/{}/history", self.name)
    }

    /// What a commit did to memories; `None` without a record that can be read as one.
    async fn record(&self, archive: &str) -> Result<Option<OvMemoryDiff>, ClientError> {
        let address = format!("{}/{archive}/{RECORD}", self.history());
        let text = known(self.client.read_content(&address, false).await)?;
        Ok(text.and_then(|text| serde_json::from_str(&text).ok()))
    }

    /// Deletes the session and returns why it is still there, or `None` once the server agrees that
    /// it is gone. The server can have committed it by itself since it was read. It stays then: the
    /// extraction would go on without it, and nothing would list the memories it writes.
    async fn delete(&self) -> Result<Option<&'static str>, ClientError> {
        let meta = known(self.client.session_meta(&self.name).await)?;
        if meta.and_then(|meta| meta.commit_count).unwrap_or(0) > self.commits {
            return Ok(Some(
                "was committed in the meantime, and the server may still extract memories from it",
            ));
        }
        known(self.client.delete_session(&self.name).await)?;
        let left = known(self.client.session_meta(&self.name).await)?;
        Ok(left.map(|_| "is still there after its deletion"))
    }
}

/// A server error in one line, whatever the server put into it.
fn reason(err: &ClientError) -> String {
    plain(&err.to_string())
}

/// An answer with `None` for what the server says it does not have.
fn known<T>(answer: Result<T, ClientError>) -> Result<Option<T>, ClientError> {
    match answer {
        Ok(found) => Ok(Some(found)),
        Err(err) if err.is_not_found() => Ok(None),
        Err(err) => Err(err),
    }
}

/// The archives in the listing of a session's history, by number and so the oldest first, each
/// with its name and its files.
fn archives(history: &[OvFsEntry]) -> BTreeMap<u64, (&str, BTreeSet<&str>)> {
    let mut archives = BTreeMap::new();
    for path in history.iter().filter_map(|entry| entry.rel_path.as_deref()) {
        let (name, file) = path.split_once('/').unwrap_or((path, ""));
        let number = name.strip_prefix("archive_").and_then(|n| n.parse().ok());
        if let Some(number) = number {
            let (_, files) = archives
                .entry(number)
                .or_insert_with(|| (name, BTreeSet::new()));
            files.insert(file);
        }
    }
    archives
}

// ── Memories ──────────────────────────────────────────────────────────────

/// What becomes of a memory the conversation wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Fate {
    /// Created by the conversation and unchanged since. Only these are ever deleted.
    Created,
    /// Created, and changed by somebody else.
    Changed,
    /// Created, but it may hold what other conversations contributed.
    Shared,
    /// It was there before.
    Updated,
    /// Created, and not there any more.
    Gone,
}

/// What the records of a conversation say about a memory it wrote.
#[derive(Debug, Default, PartialEq, Eq)]
struct Origin {
    /// How often the records have it as new; 0 for a memory that was there before.
    created: usize,
    /// Every text the conversation left there. That of an update without the text it replaced is
    /// not one of them, because somebody else can have written a part of it.
    texts: BTreeSet<String>,
    /// How often the conversation wrote it.
    writes: usize,
    /// What the records already settle.
    fate: Option<Fate>,
}

/// Reads the records of the conversation and of its subagents as one. Which session wrote a memory
/// first is not in them.
fn origins<'a>(records: impl IntoIterator<Item = &'a OvMemoryDiff>) -> BTreeMap<String, Origin> {
    let mut origins: BTreeMap<String, Origin> = BTreeMap::new();
    let mut updates: Vec<&OvMemoryChange> = Vec::new();
    let mut moved = false;
    for record in records {
        moved |= may_move(record);
        for add in &record.operations.adds {
            let origin = origins.entry(add.uri.clone()).or_default();
            origin.created += 1;
            origin.writes += 1;
            origin.texts.insert(add.after.trim().to_string());
        }
        for update in &record.operations.updates {
            let origin = origins.entry(update.uri.clone()).or_default();
            origin.writes += 1;
            if !update.before.trim().is_empty() {
                origin.texts.insert(update.after.trim().to_string());
            }
            updates.push(update);
        }
    }
    for (uri, origin) in &mut origins {
        let blended = moved
            // The second time it was there already, and what somebody made of it is not recorded.
            || origin.created > 1
            || origin.texts.contains("")
            // The server builds each of these from several conversations.
            || uri.contains("/memories/experiences/")
            || !is_memory_file(uri);
        origin.fate = if origin.created == 0 {
            Some(Fate::Updated)
        } else {
            blended.then_some(Fate::Shared)
        };
    }
    for update in updates {
        let origin = origins.entry(update.uri.clone()).or_default();
        let (before, after) = (update.before.trim(), update.after.trim());
        if origin.created == 0 {
            continue;
        }
        if before.is_empty() {
            // New links in a memory are an update as well, with the same text and none before.
            if !origin.texts.contains(after) {
                origin.fate = Some(Fate::Shared);
            }
        } else if !origin.texts.contains(before) {
            origin.fate = Some(Fate::Changed);
        }
    }
    origins
}

/// Whether a commit may have moved facts from one memory to another: it deleted one or took a line
/// out of one. The server writes them anew where it puts them, or drops them because it has found
/// them in another memory, so nothing tells where they are now.
fn may_move(record: &OvMemoryDiff) -> bool {
    let cut = |update: &OvMemoryChange| {
        let left: BTreeSet<&str> = update.after.lines().map(str::trim).collect();
        let mut lines = update.before.lines().map(str::trim);
        lines.any(|line| !line.is_empty() && !left.contains(line))
    };
    let operations = &record.operations;
    !operations.deletes.is_empty() || operations.updates.iter().any(cut)
}

/// Whether `uri` is a file below a `memories/` folder, the only thing the command deletes outside
/// the sessions.
fn is_memory_file(uri: &str) -> bool {
    let Some(path) = uri.strip_prefix("viking://") else {
        return false;
    };
    let mut segments: Vec<&str> = path.split('/').collect();
    let name = segments.pop().unwrap_or_default();
    let is_markdown = Path::new(name).extension().is_some_and(|ext| ext == "md");
    is_markdown
        && segments.contains(&"memories")
        && segments
            .iter()
            .chain([&name])
            .all(|part| !part.is_empty() && !part.starts_with('.'))
}

/// The memories the conversation wrote, by what becomes of them.
#[derive(Default)]
struct Memories {
    by_fate: BTreeMap<Fate, Vec<String>>,
    /// Those that could not be read or deleted, each with the reason.
    failed: Vec<String>,
}

/// The memories the records of `sessions` name.
fn recorded(sessions: &[Session]) -> BTreeMap<String, Origin> {
    origins(sessions.iter().flat_map(|session| &session.records))
}

/// Compares every memory the conversation created with what it wrote there. With `delete` those
/// that are unchanged are deleted, each right after its comparison.
async fn check_memories(sessions: &[Session], delete: bool) -> Memories {
    let client = &sessions[0].client;
    let unreachable = &OnceLock::new();
    let check = |(uri, origin): (String, Origin)| async move {
        let checked = match unreachable.get() {
            _ if origin.created == 0 => Ok(Fate::Updated),
            // Every further request would take as long to fail.
            Some(why) => Err(String::clone(why)),
            None => {
                let checked = check_memory(client, &uri, &origin, delete).await;
                checked.map_err(|err| {
                    let why = reason(&err);
                    if matches!(err, ClientError::Transport(_)) {
                        let _ = unreachable.set(why.clone());
                    }
                    why
                })
            }
        };
        (uri, checked)
    };
    // The server locks and summarizes folders for each delete, so those go one after the other.
    let at_once = if delete { 1 } else { READS_AT_ONCE };
    let mut checks = stream::iter(recorded(sessions).into_iter().map(check)).buffered(at_once);
    let mut memories = Memories::default();
    while let Some((uri, checked)) = checks.next().await {
        match checked {
            Ok(fate) => memories.by_fate.entry(fate).or_default().push(uri),
            Err(why) => memories.failed.push(format!("{uri} ({why})")),
        }
    }
    memories
}

/// What becomes of a memory the conversation created. With `delete` it is deleted when it is as the
/// conversation left it.
async fn check_memory(
    client: &OvClient,
    uri: &str,
    origin: &Origin,
    delete: bool,
) -> Result<Fate, ClientError> {
    // The text comes last, so that the comparison sees every change up to the delete.
    let Some(stored) = known(client.read_content(uri, true).await)? else {
        return Ok(Fate::Gone);
    };
    if let Some(fate) = origin.fate {
        return Ok(fate);
    }
    let Some(text) = known(client.read_content(uri, false).await)? else {
        return Ok(Fate::Gone);
    };
    if !origin.texts.contains(text.trim()) {
        return Ok(Fate::Changed);
    }
    if !is_accounted_for(&stored, origin.writes) {
        return Ok(Fate::Shared);
    }
    if delete {
        known(client.delete_file(uri).await)?;
    }
    Ok(Fate::Created)
}

/// Whether the stored form of a memory shows no other write than the `writes` in the records. Such
/// a write can be older than the record that has the memory as new: when the server gives a new
/// memory the address of an existing one, it writes into that one. Two events of one day with the
/// same name are an example.
fn is_accounted_for(stored: &str, writes: usize) -> bool {
    let fields = stored
        .rsplit_once("<!-- MEMORY_FIELDS")
        .and_then(|(_, fields)| fields.trim_end().strip_suffix("-->"))
        .and_then(|fields| serde_json::from_str::<OvMemoryFields>(fields).ok());
    fields.is_some_and(|fields| fields.version <= writes && fields.source_extraction_ids.is_empty())
}

impl Memories {
    fn with(&self, fate: Fate) -> &[String] {
        self.by_fate.get(&fate).map_or(&[], Vec::as_slice)
    }

    /// Prints what stays, and why.
    fn show_others(&self, tried: &str) {
        let mut label = "kept";
        for (fate, one, many) in [
            (
                Fate::Changed,
                "memory it created was changed later",
                "memories it created were changed later",
            ),
            (
                Fate::Shared,
                "memory it created may hold facts from other conversations",
                "memories it created may hold facts from other conversations",
            ),
            (
                Fate::Updated,
                "memory it only updated",
                "memories it only updated",
            ),
        ] {
            let group = self.with(fate);
            if !group.is_empty() {
                item(label, &plural(group.len(), one, many));
                addresses(group, MAX_ADDRESSES);
                label = "";
            }
        }
        let gone = self.with(Fate::Gone).len();
        if gone > 0 {
            let gone = plural(gone, "memory it created", "memories it created");
            item("gone", &format!("{gone}: deleted or moved since"));
        }
        if !self.failed.is_empty() {
            let failed = plural(self.failed.len(), "memory", "memories");
            item("failed", &format!("{failed} could not be {tried}: kept"));
            addresses(&self.failed, MAX_ADDRESSES);
        }
    }
}

// ── Showing and deleting ──────────────────────────────────────────────────

async fn preview(base: &ResolvedConfig, local: &Local, with_memories: bool) -> i32 {
    let queued = local.queued(base);
    let show_queue = || {
        if queued > 0 {
            let entries = plural(queued, "entry waits", "entries wait");
            item("queue", &format!("{entries} in the offline queue"));
        }
    };
    let sessions = match local.ask(base).await {
        Ok(sessions) => sessions,
        Err(reason) => {
            show_queue();
            return failed(&format!(
                "{reason}\nNothing has been deleted. Look again when the server answers."
            ));
        }
    };
    show_sessions(&sessions);
    show_queue();
    if let Some(reason) = missing(&sessions, local.sent()) {
        return failed(&reason);
    }
    let memories = check_memories(&sessions, false).await;
    let unchanged = memories.with(Fate::Created);
    let created = plural(unchanged.len(), "memory", "memories");
    if !unchanged.is_empty() {
        let fate = if with_memories {
            ": to be deleted"
        } else {
            "; kept unless --memories is given"
        };
        item("created", &format!("{created}, unchanged since{fate}"));
        addresses(unchanged, usize::MAX);
    }
    memories.show_others("read");
    if local.is_from_elsewhere() {
        let why =
            "sessions of subagents: only the state of the conversation's own machine names them";
        item("unlisted", why);
    }
    show_unlisted(&sessions, with_memories);
    if let Some(running) = running(&sessions) {
        item(
            "running",
            &format!("{running}: nothing can be deleted before that has ended"),
        );
    }

    line("");
    if queued == 0 && !sessions.iter().any(Session::exists) && local.is_forgotten() {
        line("Nothing is left to delete, and the conversation is not captured any more.");
        return 0;
    }
    line("Nothing has been deleted. agy's own copy of the conversation stays on this machine.");
    if with_memories && !unchanged.is_empty() {
        line(&format!(
            "Delete the sessions, the queued entries and the {created}, and stop capturing this \
             conversation:"
        ));
        line(&command(&local.id, true));
        return 0;
    }
    line("Delete the sessions and queued entries, and stop capturing this conversation:");
    line(&command(&local.id, false));
    if !unchanged.is_empty() {
        line(&format!(
            "Delete the {created} as well, which is not possible once the sessions are gone:"
        ));
        line(&command(&local.id, true));
    }
    0
}

async fn delete(base: &ResolvedConfig, local: &Local, with_memories: bool) -> i32 {
    let unfinished = |reason: &str, left: &[String]| {
        failed(&format!(
            "{reason}\nWhat is done so far stays done. Not deleted on the server: {}.\n\
             Run it again to finish:\n{}",
            listed(left),
            command(&local.id, with_memories)
        ))
    };

    let marked = match local.mark(base) {
        Ok(marked) => marked,
        Err(err) => {
            let reason = format!("the capture could not be switched off: {err:#}");
            return unfinished(&reason, &local.sessions());
        }
    };
    item("capture", &marked.capture());
    let names = marked.sessions();
    let sent = marked.sent();
    let queued = match marked.purge(base) {
        Ok(entries) => entries,
        Err(err) => {
            let reason = format!("the offline queue could not be cleaned: {err:#}");
            return unfinished(&reason, &names);
        }
    };
    if queued > 0 {
        let entries = plural(queued, "entry", "entries");
        item("queue", &format!("{entries} deleted"));
    }

    let sessions = match marked.ask(base).await {
        Ok(sessions) => sessions,
        Err(reason) => return unfinished(&reason, &names),
    };
    if let Some(reason) = missing(&sessions, sent) {
        return failed(&reason);
    }
    let there = sessions.iter().filter(|session| session.exists());
    let names: Vec<String> = there.clone().map(|session| session.name.clone()).collect();
    if let Some(running) = running(&sessions) {
        return unfinished(&running, &names);
    }
    if with_memories {
        let memories = check_memories(&sessions, true).await;
        let created = memories.with(Fate::Created);
        if !created.is_empty() {
            item("deleted", &plural(created.len(), "memory", "memories"));
            addresses(created, usize::MAX);
        }
        memories.show_others("read or deleted");
        show_unlisted(&sessions, true);
        if !memories.failed.is_empty() {
            let reason = "a memory could not be read or deleted, and the sessions hold the list \
                          for the next try. Without --memories only the sessions are deleted.";
            return unfinished(reason, &names);
        }
    } else if !recorded(&sessions).is_empty() {
        item(
            "kept",
            "the memories it wrote; without the sessions they can no longer be listed",
        );
    }

    let (mut deleted, mut left, mut reasons) = (Vec::new(), Vec::new(), Vec::new());
    let mut unreachable = false;
    for session in there {
        let name = session.name.clone();
        if unreachable {
            left.push(name);
            continue;
        }
        match session.delete().await {
            Ok(None) => deleted.push(name),
            Ok(Some(why)) => {
                reasons.push(format!("{name} {why}"));
                left.push(name);
            }
            Err(err) => {
                unreachable = matches!(err, ClientError::Transport(_));
                reasons.push(format!("{name}: {}", reason(&err)));
                left.push(name);
            }
        }
    }
    let mut settled = Ok(());
    if !deleted.is_empty() {
        let count = plural(deleted.len(), "session", "sessions");
        item("server", &format!("{count} deleted: {}", listed(&deleted)));
        if deleted.contains(&sessions[0].name) {
            let mut dirs = marked.own.iter().rev().map(|found| &found.dir);
            settled = dirs.try_for_each(|dir| marked.uncount(base, dir, usize::MAX));
        }
    }
    if !left.is_empty() {
        return unfinished(&reasons.join("\n"), &left);
    }
    if let Err(err) = settled {
        return failed(&format!(
            "everything is deleted, but the state could not be written: {err:#}"
        ));
    }
    if deleted.is_empty() {
        show_sessions(&sessions);
    }
    line("");
    line(if local.is_from_elsewhere() {
        "Forgotten. If the conversation is on another machine, run the command there too: that one \
         still captures it, and only its state names the sessions of subagents."
    } else {
        "Forgotten. agy's own copy of the conversation stays on this machine."
    });
    line(
        "What the model stored with the MCP `remember` tool stays as well: OpenViking does not \
         know which conversation that came from.",
    );
    0
}

/// Says that the server does not have what this machine has sent. Another one can have it.
fn missing(sessions: &[Session], sent: usize) -> Option<String> {
    if sent == 0 || sessions.iter().any(Session::exists) {
        return None;
    }
    let own = &sessions[0];
    Some(format!(
        "this machine has sent {}, but {} has no session {}.\n\
         It was deleted there, or it is on another server: run this again with the settings of \
         that one.",
        plural(sent, "message", "messages"),
        own.client.config().base_url,
        own.name,
    ))
}

/// Lists the most recent conversations of every product.
fn list(base: &ResolvedConfig) {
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
    line("See what is kept of one of them:");
    line(&format!("  {} forget <conversation id>", program()));
}

// ── Output ────────────────────────────────────────────────────────────────

/// The sessions the server has.
fn show_sessions(sessions: &[Session]) {
    let Some((own, subagents)) = sessions.split_first() else {
        return;
    };
    let text = match &own.meta {
        Some(meta) => {
            let messages = meta.total_message_count.map_or_else(String::new, |count| {
                format!("{}, ", plural(count, "message", "messages"))
            });
            let commits = plural(own.commits, "commit", "commits");
            format!("session {}: {messages}{commits}", own.name)
        }
        None => format!(
            "no session {} at {}",
            own.name,
            own.client.config().base_url
        ),
    };
    item("server", &text);
    let subagents: Vec<String> = subagents
        .iter()
        .filter(|session| session.exists())
        .map(|session| session.name.clone())
        .collect();
    if !subagents.is_empty() {
        let count = plural(subagents.len(), "more session", "more sessions");
        item("subagents", &format!("{count}: {}", listed(&subagents)));
    }
}

/// Memories that the lists cannot contain.
fn show_unlisted(sessions: &[Session], with_memories: bool) {
    let unrecorded: usize = sessions.iter().map(|session| session.unrecorded).sum();
    if unrecorded > 0 {
        let commits = plural(unrecorded, "commit that left", "commits that left");
        item("unlisted", &format!("any memories of {commits} no record"));
    }
    if let Some(own) = sessions
        .first()
        .filter(|own| with_memories && !own.exists())
    {
        item(
            "unlisted",
            &format!("memories of {}: that session is gone", own.name),
        );
    }
}

/// The commits whose extraction has not ended.
fn running(sessions: &[Session]) -> Option<String> {
    let commits: Vec<String> = sessions
        .iter()
        .filter_map(|session| Some(format!("{} of {}", session.running.as_ref()?, session.name)))
        .collect();
    (!commits.is_empty()).then(|| {
        format!(
            "the server still extracts memories from {}",
            listed(&commits)
        )
    })
}

fn item(label: &str, text: &str) {
    line(&format!("  {label:<11}{text}"));
}

/// The first `most` addresses, and the number of the others.
fn addresses(addresses: &[String], most: usize) {
    for address in addresses.iter().take(most) {
        line(&format!("{:15}{address}", ""));
    }
    if addresses.len() > most {
        line(&format!("{:15}… and {} more", "", addresses.len() - most));
    }
}

/// Some names in one line, a long list with the number left out.
fn listed(names: &[String]) -> String {
    let shown = names[..names.len().min(MAX_ADDRESSES)].join(", ");
    match names.len().saturating_sub(MAX_ADDRESSES) {
        0 => shown,
        more => format!("{shown} … and {more} more"),
    }
}

/// Where a data directory belongs: its product, or its path outside agy.
fn place_of(dir: &DataDir) -> String {
    dir.host
        .map_or_else(|| short_path(&dir.path), |host| host.label().to_string())
}

/// A path with `~` for the home directory.
fn short_path(path: impl AsRef<Path>) -> String {
    let path = path.as_ref();
    let below_home = dirs::home_dir().and_then(|home| path.strip_prefix(home).ok());
    below_home.map_or_else(
        || path.display().to_string(),
        |rest| Path::new("~").join(rest).display().to_string(),
    )
}

/// The indented command that deletes the conversation.
fn command(id: &str, with_memories: bool) -> String {
    let memories = if with_memories { " --memories" } else { "" };
    format!("  {} forget {id} --yes{memories}", program())
}

/// This program for a shell: the launcher of the installed plugin, which outlives an update, or the
/// file that runs.
fn program() -> String {
    let launcher = doctor::plugin_root().map(|root| root.join("scripts/ov-agy"));
    let path = launcher
        .filter(|path| path.is_file())
        .or_else(|| std::env::current_exe().ok());
    path.map_or_else(
        || "ov-agy".to_string(),
        |path| shell_quoted(&path.display().to_string()),
    )
}

fn shell_quoted(text: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-');
    if !text.is_empty() && text.chars().all(safe) {
        return text.to_string();
    }
    format!("'{}'", text.replace('\'', r"'\''"))
}

fn usage(message: &str) -> i32 {
    say(message);
    EXIT_USAGE
}

fn failed(message: &str) -> i32 {
    say(message);
    1
}

fn say(message: &str) {
    let mut stderr = io::stderr().lock();
    for (at, text) in message.lines().enumerate() {
        let start = if at == 0 { "ov-agy forget: " } else { "" };
        let _ = writeln!(stderr, "{start}{}", plain(text));
    }
}

fn line(text: &str) {
    crate::write_stdout_raw_line(&plain(text));
}

/// `text` without control characters and those that change the direction of writing. Addresses and
/// error messages come from the server, and none of them may start a line of its own or look like
/// something else.
fn plain(text: &str) -> String {
    let turns = [
        '\u{61c}'..='\u{61c}',
        '\u{200e}'..='\u{200f}',
        '\u{202a}'..='\u{202e}',
        '\u{2066}'..='\u{2069}',
    ];
    text.chars()
        .filter(|c| !c.is_control() && !turns.iter().any(|range| range.contains(c)))
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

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

    /// The records of one session. A change is an address below `memories/` and the texts it
    /// carries: that of an add, or those before and after an update.
    fn records(commits: &[&Value]) -> Vec<OvMemoryDiff> {
        let record = |commit: &Value| {
            let list = |key: &str, texts: &[&str]| -> Vec<Value> {
                let changes = commit[key].as_array().cloned().unwrap_or_default();
                let full = |change: Value| {
                    let name = change[0].as_str().unwrap();
                    let mut entry = json!({"uri": format!("viking://user/a/memories/{name}")});
                    for (at, text) in texts.iter().enumerate() {
                        entry[*text] = change[at + 1].clone();
                    }
                    entry
                };
                changes.into_iter().map(full).collect()
            };
            json!({"operations": {
                "adds": list("adds", &["after"]),
                "updates": list("updates", &["before", "after"]),
                "deletes": list("deletes", &["deleted_content"]),
            }})
        };
        commits
            .iter()
            .map(|commit| serde_json::from_value(record(commit)).unwrap())
            .collect()
    }

    fn origin_of(name: &str, commits: &[&Value]) -> Option<Origin> {
        origins(&records(commits)).remove(&format!("viking://user/a/memories/{name}"))
    }

    /// What the records settle about `entities/x.md`; `None` when only its text can tell.
    fn fate_of_x(commits: &[&Value]) -> Option<Fate> {
        let origin = origin_of("entities/x.md", commits);
        origin.expect("the conversation wrote it").fate
    }

    #[test]
    fn a_memory_counts_as_created_while_only_the_conversation_wrote_it() {
        let add = json!({"adds": [["entities/x.md", "one\n"]]});
        let update = json!({"updates": [["entities/x.md", " one", "one\ntwo"]]});
        let created = |texts: &[&str], writes| {
            let texts = texts.iter().map(ToString::to_string).collect();
            Some(Origin {
                created: 1,
                texts,
                writes,
                fate: None,
            })
        };
        let origin = |commits: &[&Value]| origin_of("entities/x.md", commits);
        assert_eq!(origin(&[&add]), created(&["one"], 1));
        let twice = created(&["one", "one\ntwo"], 2);
        assert_eq!(origin(&[&add, &update]), twice);
        // A subagent continues the text of its conversation, and its records can come first.
        assert_eq!(origin(&[&update, &add]), twice);
        let both = json!({"adds": add["adds"], "updates": update["updates"]});
        assert_eq!(origin(&[&both]), twice);

        assert_eq!(fate_of_x(&[&update]), Some(Fate::Updated));
        let foreign = json!({"updates": [["entities/x.md", "one\nmore", "one\nmore\ntwo"]]});
        assert_eq!(fate_of_x(&[&add, &foreign]), Some(Fate::Changed));
        assert_eq!(origin(&[]), None);
    }

    /// The server words facts anew where it puts them, and deletes a memory when it finds the same
    /// in another one, which it need not write for that. So neither the texts nor the order tell
    /// which memory has them now.
    #[test]
    fn a_commit_that_took_something_out_makes_every_created_memory_a_shared_one() {
        let add = json!({"adds": [["entities/x.md", "Nightly backups."]]});
        for (what, took_out) in [
            (
                "a memory",
                json!({"deletes": [["preferences/y.md", "Backups run at 02:00."]]}),
            ),
            (
                "a line",
                json!({"updates": [["events/y.md", "- At 02:00.\n- More.", "- More."]]}),
            ),
            (
                "a word",
                json!({"updates": [["events/y.md", "At 02:00.", "At night."]]}),
            ),
            (
                "all",
                json!({"updates": [["events/y.md", "At 02:00.", ""]]}),
            ),
        ] {
            for commits in [[&add, &took_out], [&took_out, &add]] {
                assert_eq!(fate_of_x(&commits), Some(Fate::Shared), "{what}");
            }
        }
        for (what, kept_all) in [
            (
                "a line more",
                json!({"updates": [["events/y.md", "- one", "# Y\n- one \n- two"]]}),
            ),
            (
                "new links",
                json!({"updates": [["events/y.md", "", "- one"]]}),
            ),
        ] {
            assert_eq!(fate_of_x(&[&add, &kept_all]), None, "{what}");
        }
    }

    #[test]
    fn what_the_records_leave_open_makes_a_memory_a_shared_one() {
        let shared = Some(Fate::Shared);
        let add = json!({"adds": [["entities/x.md", "one"]]});
        // The second time it was there already, with what others may have put into it.
        assert_eq!(fate_of_x(&[&add, &add]), shared);
        // A text the server could not tell is empty.
        let untold = json!({"adds": [["entities/x.md", " "]]});
        assert_eq!(fate_of_x(&[&untold]), shared);
        let untold = json!({"updates": [["entities/x.md", "", "one\ntwo"]]});
        assert_eq!(fate_of_x(&[&add, &untold]), shared);
        // New links to other memories are an update without the text before it.
        let links = json!({"updates": [["entities/x.md", "", "one"]]});
        let origin = origin_of("entities/x.md", &[&add, &links]).unwrap();
        assert_eq!((origin.fate, origin.writes), (None, 2));

        // The server builds an experience from several conversations.
        let experience = json!({"adds": [["experiences/x.md", "one"]]});
        let origin = origin_of("experiences/x.md", &[&experience]).unwrap();
        assert_eq!(origin.fate, shared);
    }

    /// The server gives an event the address of another one of that day with the same name, writes
    /// into that one and records it as new. Only the number of writes it keeps tells.
    #[test]
    fn a_write_that_is_in_no_record_shows_in_the_stored_form() {
        let stored = |fields: &str| format!("One.\n\n<!-- MEMORY_FIELDS\n{fields}\n-->");
        for (fields, writes) in [
            (r#"{"version": 1, "source_extraction_id": "1f"}"#, 1),
            (r#"{"version": 2}"#, 2),
            (r#"{"version": 1}"#, 2),
        ] {
            assert!(is_accounted_for(&stored(fields), writes), "{fields}");
        }
        for (fields, writes) in [
            (r#"{"version": 2}"#, 1),
            (r#"{"version": 3}"#, 2),
            (
                r#"{"version": 1, "source_extraction_ids": ["1f", "2e"]}"#,
                1,
            ),
            (r#"{"source_extraction_id": "1f"}"#, 1),
            ("", 1),
        ] {
            assert!(!is_accounted_for(&stored(fields), writes), "{fields}");
        }
        assert!(!is_accounted_for("One.", 1));
        // A memory can be about such a comment. The server's own is the last one.
        let quoted = stored(r#"{"version": 1}"#) + &stored(r#"{"version": 2}"#);
        assert!(!is_accounted_for(&quoted, 1));
        assert!(is_accounted_for(&quoted, 2));
    }

    /// An address to delete is a memory file and nothing else, whatever a record says.
    #[test]
    fn only_files_in_a_memory_folder_are_deleted() {
        for uri in [
            "viking://user/alice/memories/profile.md",
            "viking://user/alice/memories/entities/projects/x.md",
            "viking://user/alice/peers/github.com-org-repo/memories/events/a b.md",
        ] {
            assert!(is_memory_file(uri), "{uri}");
        }
        for uri in [
            "",
            "viking://user/alice/memories",
            "viking://user/alice/memories/",
            "viking://user/alice/memories/entities",
            "viking://user/alice/memories/entities/",
            "viking://user/alice/memories/x.txt",
            "viking://user/alice/memories/.overview.md",
            "viking://user/alice/memories/../skills/x.md",
            "viking://user/alice/memories//x.md",
            "viking://user/alice/memories.md",
            "viking://user/alice/skills/x.md",
            "viking://memories.md",
            "/user/alice/memories/x.md",
        ] {
            assert!(!is_memory_file(uri), "{uri}");
        }
        let elsewhere = json!({"operations": {"updates": [], "deletes": [],
            "adds": [{"uri": "viking://user/a/skills/x.md", "after": "one"}]}});
        let elsewhere: Vec<OvMemoryDiff> = vec![serde_json::from_value(elsewhere).unwrap()];
        let fates = origins(&elsewhere).into_values().map(|origin| origin.fate);
        assert_eq!(fates.collect::<Vec<_>>(), [Some(Fate::Shared)]);
    }

    #[test]
    fn archives_are_read_in_the_order_of_their_numbers() {
        let listing = [
            "archive_1000/.done",
            "archive_1000",
            "archive_999",
            "archive_002/memory_diff.json",
            "archive_002/.failed.json",
            "archive_002",
            "archive_x",
            "notes/archive_003",
        ];
        let listing = json!(listing.map(|path| json!({"rel_path": path})));
        let listing: Vec<OvFsEntry> = serde_json::from_value(listing).unwrap();
        let found: Vec<(&str, Vec<&str>)> = archives(&listing)
            .into_values()
            .map(|(name, files)| {
                (
                    name,
                    files.into_iter().filter(|file| !file.is_empty()).collect(),
                )
            })
            .collect();
        let expected = [
            ("archive_002", vec![".failed.json", "memory_diff.json"]),
            ("archive_999", vec![]),
            ("archive_1000", vec![".done"]),
        ];
        assert_eq!(found, expected);
    }

    /// An address must not add a line that reads like a command to run, or show as another one.
    #[test]
    fn text_from_the_server_stays_in_its_line() {
        assert_eq!(
            plain("viking://m/a.md\n  ov-agy\r\u{1b}[2K\u{9b}1m б\u{202e}dm.\u{2066}\u{200f}md"),
            "viking://m/a.md  ov-agy[2K1m бdm.md"
        );
    }

    #[test]
    fn a_printed_path_survives_the_shell() {
        for (path, quoted) in [
            ("/opt/ov-agy_1.2/bin", "/opt/ov-agy_1.2/bin"),
            ("/My Apps/ov-agy", "'/My Apps/ov-agy'"),
            ("/it's/$HOME/`x`", r"'/it'\''s/$HOME/`x`'"),
            ("", "''"),
        ] {
            assert_eq!(shell_quoted(path), quoted);
        }
    }
}
