//! `ov-agy import`: the conversations of agy that the plugin never captured, such as those from
//! before it was installed, and with `--yes` their capture, the oldest first. The extraction of
//! each costs several calls of the server's model. So the next one is sent only when the server is
//! done with the one before, and it stops when that would only fail as well.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::NonZeroUsize;
use std::ops::AddAssign;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::agy_index::{self, Summary};
use crate::archives::{self, reason, Archive, Cause, Outcome};
use crate::cli::{ImportArgs, WorkerArgs};
use crate::client::{ClientError, OvClient};
use crate::config::{self, ResolvedConfig};
use crate::data_dirs;
use crate::doctor;
use crate::hooks::transcript;
use crate::learned;
use crate::output::{self, line, plain, plural, program, shell_quoted, short_path};
use crate::worker;

/// A conversation whose transcript changed this recently can still be running. Its own hooks
/// capture it when it goes on.
const IN_USE: Duration = Duration::from_mins(30);

/// Far more than one user has sessions; the server's own limit would cut the list.
const MAX_SESSIONS: usize = 1_000_000;

/// How many conversations one run imports when it is not told.
const LIMIT: usize = 5;

/// Shows what could be imported, or with `--yes` imports it. Returns 0 when it showed that, or when
/// the server has extracted memories from everything it sent; 1 when something failed or was not
/// finished, or when it could not look at everything; and 2 for a wrong id or folder.
pub async fn run(args: ImportArgs) -> i32 {
    let base = ResolvedConfig::load(None);
    if !base.enabled {
        return failed(&format!("the plugin is off: {}", base.enabled_reason));
    }
    let mut machine = Machine::look(&base);
    if let Err(reason) = machine.only(&args) {
        return output::usage("import", &reason);
    }
    let client = match archives::client(&base) {
        Ok(client) => client,
        Err(err) => return failed(&reason(&err)),
    };
    let on_server = match sessions(&client).await {
        Ok(names) => names,
        Err(err) => {
            let server = &base.base_url;
            return failed(&format!(
                "{server} could not be asked which conversations it has: {err}"
            ));
        }
    };
    let found = Sorted::new(machine.never_captured, &on_server);
    let limit = if args.conversation_ids.is_empty() {
        args.limit.map_or(LIMIT, NonZeroUsize::get)
    } else {
        usize::MAX
    };
    let chosen = limit.min(found.can.len());
    let exit_code = if args.yes && chosen > 0 {
        show_not_counted(&machine.not_counted);
        import(&base, &client, &args, &found.can, chosen).await
    } else {
        found.show(&machine.not_counted);
        if chosen > 0 {
            preview(&base, &args, &found.can[..chosen]);
        }
        0
    };
    exit_code.max(i32::from(!machine.unread.is_empty()))
}

// ── This machine ──────────────────────────────────────────────────────────

/// A conversation of agy that the plugin has no state for.
struct Conversation {
    id: String,
    transcript: PathBuf,
    /// When agy last wrote to it.
    changed: SystemTime,
    /// The data directory of its agy product.
    data_dir: PathBuf,
    /// `None` when agy's index does not have it.
    summary: Option<Summary>,
}

/// The conversations of agy on this machine.
#[derive(Default)]
struct Machine {
    never_captured: Vec<Conversation>,
    /// The ids of those the plugin has state for.
    known: HashSet<String>,
    /// Products of agy whose conversations it cannot import, and why.
    not_counted: Vec<String>,
    /// Products whose index could not be read.
    unread: Vec<PathBuf>,
}

impl Machine {
    fn look(base: &ResolvedConfig) -> Self {
        let mut machine = Self::default();
        let data_dirs = data_dirs::find(base);
        for (product, data_dir) in data_dirs::with_conversations(base) {
            let name = short_path(&product);
            let Some(data_dir) = data_dir else {
                machine
                    .not_counted
                    .push(format!("those in {name}, where the plugin has not run yet"));
                continue;
            };
            let mut index = match agy_index::read(&product) {
                Ok(index) => index,
                Err(err) => {
                    machine
                        .not_counted
                        .push(format!("those in {name}: {err:#}"));
                    machine.unread.push(product);
                    continue;
                }
            };
            for (id, transcript, changed) in transcripts(&product) {
                if data_dirs.iter().any(|dir| has_state(base, &dir.path, &id)) {
                    machine.known.insert(id);
                    continue;
                }
                machine.never_captured.push(Conversation {
                    summary: index.remove(&id),
                    id,
                    transcript,
                    changed,
                    data_dir: data_dir.clone(),
                });
            }
        }
        machine
    }

    /// Keeps what the arguments name. The error is for a name that fits nothing.
    fn only(&mut self, args: &ImportArgs) -> Result<(), String> {
        let ids = args.conversation_ids.iter();
        let ids: HashSet<&str> = ids
            .map(|given| given.strip_prefix("agy-").unwrap_or(given))
            .collect();
        for id in &ids {
            if self.known.contains(*id) {
                return Err(format!("the plugin has already seen {id}"));
            }
            if !self.never_captured.iter().any(|found| found.id == *id) {
                return Err(format!("agy has no conversation {id} on this machine"));
            }
        }
        if !ids.is_empty() {
            self.never_captured
                .retain(|found| ids.contains(found.id.as_str()));
        }
        if let Some(folder) = &args.folder {
            let below = folder
                .canonicalize()
                .map_err(|err| format!("--folder {}: {err}", folder.display()))?;
            self.never_captured.retain(|found| {
                let own = found.summary.as_ref().and_then(|s| s.folder.as_deref());
                own.and_then(|own| own.canonicalize().ok())
                    .is_some_and(|own| own.starts_with(&below))
            });
        }
        Ok(())
    }
}

/// The transcript of every conversation of an agy product, with its id and last change.
fn transcripts(product: &Path) -> impl Iterator<Item = (String, PathBuf, SystemTime)> {
    let brain = std::fs::read_dir(product.join("brain"));
    brain.into_iter().flatten().filter_map(|entry| {
        let entry = entry.ok()?;
        let logs = entry.path().join(".system_generated/logs");
        let transcript = transcript::preferred_transcript(&logs.join("transcript.jsonl"));
        let changed = std::fs::metadata(&transcript).ok()?.modified().ok()?;
        Some((entry.file_name().into_string().ok()?, transcript, changed))
    })
}

fn has_state(base: &ResolvedConfig, data_dir: &Path, id: &str) -> bool {
    let of_dir = ResolvedConfig {
        state_dir: data_dir.to_path_buf(),
        ..base.clone()
    };
    of_dir.state_file_path(id).is_file()
}

// ── What can be imported ──────────────────────────────────────────────────

/// Why a conversation is not imported, in the order of the listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum LeftOut {
    FolderGone,
    NoFolder,
    Subagent,
    InUse,
    CaptureOff,
    OnServer,
    Empty,
    Unreadable,
}

impl LeftOut {
    /// The end of `<n> …`.
    fn why(self) -> &'static str {
        match self {
            Self::FolderGone => "ran in a folder that does not exist any more",
            Self::NoFolder => "ran in no folder that agy knows of",
            Self::Subagent => "of a subagent",
            Self::InUse => "changed in the last 30 minutes",
            Self::CaptureOff => "ran where the plugin captures nothing",
            Self::OnServer => "already on the server",
            Self::Empty => "with nothing to capture",
            Self::Unreadable => "with a transcript that cannot be read",
        }
    }
}

/// How much would be sent.
#[derive(Debug, Clone, Copy, Default)]
struct Size {
    messages: usize,
    bytes: usize,
}

impl AddAssign for Size {
    fn add_assign(&mut self, other: Self) {
        self.messages += other.messages;
        self.bytes += other.bytes;
    }
}

/// A conversation that can be imported.
struct Candidate {
    conversation: Conversation,
    folder: PathBuf,
    /// What its hooks would have used.
    cfg: ResolvedConfig,
    size: Size,
}

struct Sorted {
    /// The oldest first.
    can: Vec<Candidate>,
    left_out: BTreeMap<LeftOut, usize>,
}

impl Sorted {
    fn new(mut found: Vec<Conversation>, on_server: &HashSet<String>) -> Self {
        found.sort_by(|a, b| (a.changed, &a.id).cmp(&(b.changed, &b.id)));
        let mut configs = HashMap::new();
        let (mut can, mut left_out) = (Vec::new(), BTreeMap::new());
        for conversation in found {
            match sort_out(conversation, on_server, &mut configs) {
                Ok(candidate) => can.push(candidate),
                Err(why) => *left_out.entry(why).or_default() += 1,
            }
        }
        Self { can, left_out }
    }

    fn show(&self, not_counted: &[String]) {
        let all = self.can.len() + self.left_out.values().sum::<usize>();
        let were = if all == 1 { "was" } else { "were" };
        line(&format!(
            "{} of agy on this machine {were} never captured.",
            plural(all, "conversation", "conversations")
        ));
        show_not_counted(not_counted);
        let mut folders: BTreeMap<&Path, (usize, Size)> = BTreeMap::new();
        for candidate in &self.can {
            let (n, size) = folders.entry(&candidate.folder).or_default();
            *n += 1;
            *size += candidate.size;
        }
        if !folders.is_empty() {
            line("");
            line("Can be imported:");
        }
        for (folder, (n, size)) in folders {
            line(&format!("{n:>7}  {}, {}", short_path(folder), size.text()));
        }
        if !self.left_out.is_empty() {
            line("");
            line("Left out:");
        }
        for (why, n) in &self.left_out {
            line(&format!("{n:>7}  {}", why.why()));
        }
    }
}

impl Size {
    fn text(self) -> String {
        let messages = plural(self.messages, "message", "messages");
        format!("{messages}, {} KB", self.bytes.div_ceil(1024))
    }
}

/// What a conversation would be captured with, or why it is left out.
fn sort_out(
    conversation: Conversation,
    on_server: &HashSet<String>,
    configs: &mut HashMap<PathBuf, ResolvedConfig>,
) -> Result<Candidate, LeftOut> {
    let id = &conversation.id;
    let summary = conversation.summary.as_ref().ok_or(LeftOut::NoFolder)?;
    if summary.parent.is_some() {
        return Err(LeftOut::Subagent);
    }
    let folder = summary.folder.clone().ok_or(LeftOut::NoFolder)?;
    if !folder.is_dir() {
        return Err(LeftOut::FolderGone);
    }
    let age = SystemTime::now().duration_since(conversation.changed);
    if age.is_ok_and(|age| age < IN_USE) {
        return Err(LeftOut::InUse);
    }
    let cfg = configs
        .entry(folder.clone())
        .or_insert_with(|| ResolvedConfig::load(Some(&folder)));
    if !cfg.enabled || !cfg.auto_capture || cfg.is_bypassed(Some(id), folder.to_str()) {
        return Err(LeftOut::CaptureOff);
    }
    // The official plugin for agy names its sessions `ag-<id>`.
    let names = [format!("agy-{id}"), format!("ag-{id}")];
    if names.iter().any(|name| on_server.contains(name)) {
        return Err(LeftOut::OnServer);
    }
    let messages = worker::first_capture(cfg, &conversation.transcript);
    let messages = messages.map_err(|_| LeftOut::Unreadable)?;
    if messages.is_empty() {
        return Err(LeftOut::Empty);
    }
    let cfg = ResolvedConfig {
        state_dir: conversation.data_dir.clone(),
        // Nothing is added to it any more, so a last step that never got its results is sent too.
        idle_commit_ms: 0,
        event_tags: cfg.event_tags_without_branch.clone(),
        ..cfg.clone()
    };
    Ok(Candidate {
        size: Size {
            messages: messages.len(),
            bytes: messages.iter().map(worker::payload_bytes).sum(),
        },
        conversation,
        folder,
        cfg,
    })
}

/// The names of all sessions of this user.
async fn sessions(client: &OvClient) -> Result<HashSet<String>, ClientError> {
    let all = client.list_tree("viking://~/sessions", 1, MAX_SESSIONS);
    match all.await {
        Ok(entries) => Ok(entries.into_iter().filter_map(|e| e.rel_path).collect()),
        Err(err) if err.is_not_found() => Ok(HashSet::new()),
        Err(err) => Err(err),
    }
}

fn show_not_counted(not_counted: &[String]) {
    for what in not_counted {
        line(&format!("Not counted: {what}."));
    }
}

/// Shows what `--yes` would import.
fn preview(base: &ResolvedConfig, args: &ImportArgs, next: &[Candidate]) {
    line("");
    line("Next, the oldest first:");
    for candidate in next {
        let conversation = &candidate.conversation;
        let changed = conversation.changed.duration_since(UNIX_EPOCH);
        let changed = changed.map_or(0, |since| u64::try_from(since.as_millis()).unwrap_or(0));
        let title = conversation.summary.as_ref().map(|s| s.title.as_str());
        line(&format!(
            "  {:<36}{:>9}  {:<24}{}",
            conversation.id,
            doctor::describe_age(changed),
            candidate.size.text(),
            title.unwrap_or_default(),
        ));
    }
    line("");
    warn_of_credentials(base);
    line(
        "Nothing was sent. With --yes they are sent one after the other, and the server extracts \
         memories from each. That takes several calls of its model, and some minutes.",
    );
    line(&command(args, &args.conversation_ids));
}

fn warn_of_credentials(base: &ResolvedConfig) {
    if !base.redact_secrets {
        line("redactSecrets is off: keys and passwords in them are sent as they are.");
    }
}

/// The indented command that imports the same conversations, or of those on the command line only
/// `ids`.
fn command(args: &ImportArgs, ids: &[String]) -> String {
    let mut command = format!("  {} import", program());
    for id in ids {
        command = format!("{command} {}", shell_quoted(id));
    }
    if let Some(folder) = &args.folder {
        let folder = shell_quoted(&folder.display().to_string());
        command = format!("{command} --folder {folder}");
    }
    if args.conversation_ids.is_empty() {
        let limit = args.limit.map_or(LIMIT, NonZeroUsize::get);
        command = format!("{command} --limit {limit}");
    }
    command + " --yes"
}

fn failed(message: &str) -> i32 {
    output::failed("import", message)
}

// ── The import ────────────────────────────────────────────────────────────

/// Imports the first `chosen` of them, each only when the server is done with the one before.
async fn import(
    base: &ResolvedConfig,
    client: &OvClient,
    args: &ImportArgs,
    all: &[Candidate],
    chosen: usize,
) -> i32 {
    let count = plural(all.len(), "conversation", "conversations");
    let what = if chosen < all.len() {
        format!("{chosen} of {count}")
    } else {
        count
    };
    let order = if chosen > 1 { ", the oldest first" } else { "" };
    line(&format!("Importing {what}{order}:"));
    warn_of_credentials(base);

    let mut tally = Tally::default();
    let mut in_a_row = 0;
    let mut stopped = None;
    for candidate in &all[..chosen] {
        let id = &candidate.conversation.id;
        match attempt(base, client, candidate).await {
            Attempt::Ended { commits, is_whole } => {
                tally.is_refused |= !is_whole;
                for (archive, cause) in &commits {
                    let what = learned::ending(archive, cause.as_ref());
                    row(id, &format!("{:<13}{what}", archive.name));
                    in_a_row = cause.as_ref().map_or(0, |_| in_a_row + 1);
                    stopped = stopped.or(cause.as_ref().and_then(|cause| cause.stops(in_a_row)));
                }
                if commits.iter().any(|(_, cause)| cause.is_some()) {
                    tally.failed += 1;
                } else {
                    tally.extracted += 1;
                }
            }
            Attempt::Unfinished(why) => {
                row(id, &why);
                tally.unfinished += 1;
                stopped = Some("When that has ended, go on with the rest:");
            }
            Attempt::Skipped(why) => {
                row(id, &format!("skipped: {why}"));
                tally.skipped += 1;
            }
            Attempt::Refused(why) => {
                failed(&why);
                tally.is_refused = true;
                stopped = Some("When that is solved, go on with the rest:");
            }
        }
        if stopped.is_some() {
            break;
        }
    }

    let left = &all[tally.done()..];
    line("");
    if left.is_empty() {
        line(&tally.counts(0));
    } else {
        let go_on = stopped.unwrap_or("Go on with the rest:");
        line(&format!("{} {go_on}", tally.counts(left.len())));
        let ids = left
            .iter()
            .map(|candidate| candidate.conversation.id.clone());
        let ids = ids.filter(|_| !args.conversation_ids.is_empty());
        line(&command(args, &ids.collect::<Vec<_>>()));
    }
    if tally.failed > 0 {
        line("The server can extract the failed ones again:");
        line(&format!("  {} retry", program()));
    }
    i32::from(tally.failed + tally.unfinished > 0 || tally.is_refused)
}

/// What came of the conversations so far.
#[derive(Default)]
struct Tally {
    extracted: usize,
    failed: usize,
    unfinished: usize,
    skipped: usize,
    /// The server refused a conversation or a message of one.
    is_refused: bool,
}

impl Tally {
    /// How many of them are out of this command's hands.
    fn done(&self) -> usize {
        self.extracted + self.failed + self.unfinished + self.skipped
    }

    /// `2 extracted, 1 left.`
    fn counts(&self, left: usize) -> String {
        output::counts(&[
            (self.extracted, "extracted"),
            (self.failed, "failed"),
            (self.unfinished, "not finished"),
            (self.skipped, "skipped"),
            (left, "left"),
        ])
    }
}

/// One row: the conversation, and what there is to say about it.
fn row(id: &str, text: &str) {
    line(&format!("  {id:<36}  {text}"));
}

/// What came of one conversation.
enum Attempt {
    /// The server has it, and this is how the extraction of each commit ended.
    Ended {
        commits: Vec<(Archive, Option<Cause>)>,
        /// Whether it took every message.
        is_whole: bool,
    },
    /// It is on its way, and how it ends is not known.
    Unfinished(String),
    /// Nothing was sent, because something else takes care of it.
    Skipped(&'static str),
    /// The server took nothing of it.
    Refused(String),
}

/// Sends a conversation as its hooks would have done, and waits until the server has extracted
/// memories from it.
async fn attempt(base: &ResolvedConfig, client: &OvClient, candidate: &Candidate) -> Attempt {
    let Candidate {
        conversation, cfg, ..
    } = candidate;
    let id = conversation.id.as_str();
    // The ones before it can have taken an hour.
    let changed = std::fs::metadata(&conversation.transcript).and_then(|file| file.modified());
    if changed.ok() != Some(conversation.changed) {
        return Attempt::Skipped("it goes on in agy");
    }
    let has_state = |dir: &data_dirs::DataDir| has_state(base, &dir.path, id);
    if data_dirs::find(base).iter().any(has_state) {
        return Attempt::Skipped("the plugin has captured it meanwhile");
    }

    if let Err(err) = remember(candidate) {
        return Attempt::Refused(format!("{id} could not be sent: {err:#}"));
    }
    let args = WorkerArgs {
        conversation_id: conversation.id.clone(),
        transcript_path: Some(conversation.transcript.clone()),
        cwd: Some(candidate.folder.clone()),
        finalize: true,
        from_sweep: false,
        root_conversation_id: None,
        with_summary: false,
    };
    let sent = match worker::capture(cfg.clone(), args).await {
        Ok(Some(sent)) => sent,
        Ok(None) => return Attempt::Skipped("another process of the plugin is working on it"),
        Err(err) => {
            let err = plain(&format!("{err:#}"));
            return Attempt::Unfinished(format!("the plugin tries it again later: {err}"));
        }
    };

    let messages = |n: usize| plural(n, "message", "messages");
    let error = sent.error.map(|error| format!(": {}", plain(&error)));
    let error = error.unwrap_or_default();
    if sent.turns_captured + sent.turns_queued == 0 {
        // Without a state a later import can try it again.
        let _ = std::fs::remove_file(cfg.state_file_path(id));
        return Attempt::Refused(format!("{} took nothing of {id}{error}", base.base_url));
    }
    if sent.commit == "queued" {
        return Attempt::Unfinished(format!(
            "sent {}; the rest waits in the offline queue and goes out by itself{error}",
            messages(sent.turns_captured)
        ));
    }
    let mut what = format!("sent {}", messages(sent.turns_captured));
    if sent.turns_failed > 0 {
        what = format!(
            "{what}; the server refused {} more{error}",
            sent.turns_failed
        );
    }
    row(id, &what);
    if sent.commit != "committed" {
        let why = "the server did not take the commit; the plugin tries that again later";
        return Attempt::Unfinished(why.to_string());
    }
    match extraction(client, &sent.ov_session_id).await {
        Ok(commits) => Attempt::Ended {
            commits,
            is_whole: sent.turns_failed == 0,
        },
        Err(why) => Attempt::Unfinished(why),
    }
}

/// Writes the state of a conversation before anything is sent. When this command is interrupted,
/// the sweep finds it there and sends the rest.
fn remember(candidate: &Candidate) -> anyhow::Result<()> {
    let Candidate {
        conversation,
        folder,
        cfg,
        ..
    } = candidate;
    config::update_conversation_state(cfg, &conversation.id, |state| {
        state.transcript_path = Some(conversation.transcript.display().to_string());
        state.workspace = Some(folder.display().to_string());
        state.updated_at_ms = Some(config::now_epoch_ms());
    })
    .map(drop)
}

/// How the extraction of each commit of a session ended, once all have. The error says why that is
/// not known.
async fn extraction(
    client: &OvClient,
    session: &str,
) -> Result<Vec<(Archive, Option<Cause>)>, String> {
    let ended = archives::end_of(async || {
        let commits = archives::archives(client, session).await;
        let commits = commits.map_err(|err| reason(&err))?;
        if commits.is_empty() {
            return Err(format!("there is no commit of {session}"));
        }
        let is_running = |archive: &Archive| archive.outcome == Outcome::Running;
        Ok((!commits.iter().any(is_running)).then_some(commits))
    });
    let mut commits = Vec::new();
    for mut archive in ended.await? {
        let record = archives::record(client, session, &archive.name).await;
        archive.record = record.unwrap_or_default();
        let cause = if archive.outcome == Outcome::Failed {
            let cause = archives::cause(client, session, &archive.name).await;
            Some(cause.unwrap_or_else(|err| Cause::Other(reason(&err))))
        } else {
            None
        };
        commits.push((archive, cause));
    }
    Ok(commits)
}
