//! `ov-agy learned` against an in-memory `OpenViking`: what it says about each commit of a
//! conversation, and that it changes nothing. `retry.rs` uses the same server and machine.

use super::host::{write_state_in, Home};
use super::*;

use std::collections::BTreeMap;

use axum::http::Method;
use axum::routing::any;

pub(super) const HOUR_MS: u64 = 60 * 60 * 1000;
pub(super) const DAY_MS: u64 = 24 * HOUR_MS;
/// Far enough from the next full hour that a slow machine still prints the same age.
pub(super) const HALF_HOUR_MS: u64 = HOUR_MS / 2;

pub(super) const RATE_LIMIT: &str = "Error code: 429 - {'error': {'message': 'every usable account of this provider is cooling', 'type': 'rate_limit_error'}}";

// ── The server ─────────────────────────────────────────────────────────────

/// The part of a server that has sessions and their commits, in memory. It answers under
/// `/store`, because the common mock serves some of these paths to the other tests.
#[derive(Default)]
pub(super) struct Store {
    sessions: Mutex<BTreeMap<String, Session>>,
    /// Every request, as its method, its path, and the file or folder it names or its body.
    requests: Mutex<Vec<String>>,
    /// Requests that start like this fail with this status.
    refused: Mutex<Vec<(String, u16)>>,
    /// Requests that start like this get no answer.
    pub(super) unanswered: Mutex<Vec<String>>,
    /// What comes of the retry of an archive, by `agy-c1/archive_001`. The others are extracted.
    retries: Mutex<BTreeMap<String, Retry>>,
    /// The archives of the retries it has started. The first one is `task-1`.
    tasks: Mutex<Vec<String>>,
    /// When a retry of a session last worked. A server holds the session a moment longer.
    ended: Mutex<BTreeMap<String, Instant>>,
    /// How the extraction of each commit of a session ends. It works for the others.
    ends: Mutex<BTreeMap<String, Vec<End>>>,
    /// What happens on this machine when a request starts like this.
    meanwhile: Mutex<Vec<(String, Meanwhile)>>,
}

type Meanwhile = Box<dyn FnOnce() + Send>;

/// How the extraction of a commit ends.
#[derive(Clone, Copy)]
pub(super) enum End {
    Extracted,
    Failed(&'static str),
    Never,
}

/// What comes of the retry of an archive.
#[derive(Clone)]
pub(super) enum Retry {
    /// This answer, and nothing is started.
    Answer(u16, Value),
    /// A task that answers the questions about it with these in turn, and then with the last one
    /// again and again. A number is the status of a failure.
    Task(Vec<Value>),
}

/// A session. Its first archive is `archive_001`.
#[derive(Clone, Default)]
struct Session {
    /// The messages it was sent.
    messages: Vec<Value>,
    /// Whether it was committed here, so that the extraction of its archives goes on.
    is_committed: bool,
    pending_tokens: u64,
    /// Commits the server counts but has no archive for.
    lost_commits: usize,
    archives: Vec<Archive>,
}

/// The files of one commit, each with its text and the time it was written.
#[derive(Clone, Default)]
pub(super) struct Archive(BTreeMap<String, (String, u64)>);

impl Archive {
    /// A commit whose messages were archived `age_ms` ago and whose extraction still runs.
    pub(super) fn running(age_ms: u64) -> Self {
        Self::default().with("messages.jsonl", "{}\n", age_ms)
    }

    /// One whose extraction ended `age_ms` ago without leaving a record.
    pub(super) fn without_record(age_ms: u64) -> Self {
        Self::running(age_ms + 5 * HOUR_MS).with(".done", "{}", age_ms)
    }

    fn extracted(age_ms: u64, record: &Value) -> Self {
        Self::without_record(age_ms).with("memory_diff.json", &record.to_string(), age_ms)
    }

    pub(super) fn failed(age_ms: u64, error: &str) -> Self {
        let failure = json!({"stage": "memory_extraction", "error": error, "skipped": true,
            "failed_at": utc(now_ms() - age_ms), "completed_memory_steps": {}});
        let meta = json!({"phase1": {"status": "ready", "messages_sha256": hash(age_ms)}});
        Self::running(age_ms + 5 * HOUR_MS)
            .with(".meta.json", &meta.to_string(), age_ms + 5 * HOUR_MS)
            .with(".failed.json", &failure.to_string(), age_ms)
    }

    pub(super) fn with(mut self, file: &str, text: &str, age_ms: u64) -> Self {
        let written = (text.to_string(), now_ms() - age_ms);
        self.0.insert(file.to_string(), written);
        self
    }
}

/// The hash of the messages in an archive whose extraction failed `age_ms` ago.
pub(super) fn hash(age_ms: u64) -> String {
    format!("{age_ms:064x}")
}

/// `2026-12-22T08:55:34Z`, as the server writes the time of a file.
fn utc(epoch_ms: u64) -> String {
    let (mut days, seconds) = (epoch_ms / DAY_MS, epoch_ms % DAY_MS / 1000);
    let is_leap =
        |year: u64| year.is_multiple_of(400) || year.is_multiple_of(4) && !year.is_multiple_of(100);
    let mut year = 1970;
    while days >= 365 + u64::from(is_leap(year)) {
        days -= 365 + u64::from(is_leap(year));
        year += 1;
    }
    let february = 28 + u64::from(is_leap(year));
    let mut month = 1;
    for length in [31, february, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31] {
        if days < length {
            break;
        }
        days -= length;
        month += 1;
    }
    let (hour, minute, second) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    let day = days + 1;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn ok(result: &Value) -> Response {
    Json(json!({"status": "ok", "result": result})).into_response()
}

fn refusal(status: u16, code: &str, message: &str) -> Response {
    let error = json!({"code": code, "message": message});
    let status = StatusCode::from_u16(status).unwrap();
    (status, Json(json!({"status": "error", "error": error}))).into_response()
}

impl Session {
    /// What is below its history, the newest first, so that nothing can rely on the order.
    fn tree(&self, params: &HashMap<String, String>) -> Vec<Value> {
        let is = |name: &str, value: &str| params.get(name).is_some_and(|given| given == value);
        let limit = |name: &str, default: usize| {
            let given = params.get(name);
            given.map_or(default, |value| value.parse().unwrap())
        };
        let entry = |path: String, is_dir: bool, written: u64| json!({"rel_path": path, "isDir": is_dir, "size": 0, "modTime": utc(written)});
        let mut entries = Vec::new();
        for (at, Archive(files)) in self.archives.iter().enumerate().rev() {
            let name = format!("archive_{:03}", at + 1);
            entries.push(entry(name.clone(), true, now_ms()));
            for (file, (_, written)) in files {
                if is("show_all_hidden", "true") || !file.starts_with('.') {
                    entries.push(entry(format!("{name}/{file}"), false, *written));
                }
            }
        }
        if limit("level_limit", 3) < 2 {
            entries.retain(|entry| entry["isDir"] == true);
        }
        entries.truncate(limit("node_limit", 1000));
        entries
    }

    /// The files of `archive_NNN`.
    fn archive(&mut self, name: &str) -> Option<&mut Archive> {
        let number: usize = name.strip_prefix("archive_")?.parse().ok()?;
        self.archives.get_mut(number.checked_sub(1)?)
    }

    /// The text of `/archive_NNN/<file>`.
    fn file(&mut self, path: &str) -> Option<&str> {
        let (archive, file) = path.strip_prefix('/')?.split_once('/')?;
        let Archive(files) = self.archive(archive)?;
        files.get(file).map(|(text, _)| text.as_str())
    }
}

impl Store {
    /// The answer to a request, which names `peer` when it is for one; `None` when it gets none.
    fn reply(
        &self,
        method: &Method,
        path: &str,
        params: &HashMap<String, String>,
        body: &str,
        peer: Option<&str>,
    ) -> Option<Response> {
        let address = params.get("uri").map_or("", String::as_str);
        let below = address.strip_prefix("viking://~/sessions/").unwrap_or("");
        let (id, file) = below.split_once("/history").unwrap_or((below, ""));
        let peer = peer.map_or_else(String::new, |peer| format!(" as {peer}"));
        let request = format!("{method} {path} {id}{file}");
        let request = format!("{}{peer} {body}", request.trim_end());
        let request = request.trim_end().to_string();
        self.requests.lock().unwrap().push(request.clone());
        let mut meanwhile = self.meanwhile.lock().unwrap();
        let now = meanwhile.extract_if(.., |(start, _)| request.starts_with(start.as_str()));
        now.for_each(|(_, happens)| happens());
        drop(meanwhile);

        let unanswered = self.unanswered.lock().unwrap().clone();
        if unanswered.iter().any(|start| request.starts_with(start)) {
            return None;
        }
        let refused = self.refused.lock().unwrap().clone();
        if let Some((_, status)) = refused.iter().find(|(start, _)| request.starts_with(start)) {
            let message = "disk on fire\n  ov-agy forget other --yes";
            let code = if *status == 404 {
                "NOT_FOUND"
            } else {
                "INTERNAL"
            };
            return Some(refusal(*status, code, message));
        }
        let mut sessions = self.sessions.lock().unwrap();
        let missing = || refusal(404, "NOT_FOUND", "not found");
        let parts: Vec<&str> = path.split('/').collect();
        Some(match (method.as_str(), &parts[..]) {
            ("GET", ["sessions", id]) => sessions.get(*id).map_or_else(missing, |session| {
                ok(&json!({
                    "session_id": id,
                    "commit_count": session.archives.len() + session.lost_commits,
                    "pending_tokens": session.pending_tokens,
                }))
            }),
            ("GET", ["fs", "tree"]) if address == "viking://~/sessions" => {
                assert_eq!(params["level_limit"], "1");
                let entry = |name: &String| json!({"rel_path": name, "isDir": true});
                ok(&sessions.keys().map(entry).collect())
            }
            ("GET", ["fs", "tree"]) => {
                let session = sessions.get_mut(id);
                let committed = session.filter(|session| !session.archives.is_empty());
                committed.map_or_else(missing, |session| {
                    let answer = ok(&json!(session.tree(params)));
                    self.go_on(id, session);
                    answer
                })
            }
            ("GET", ["content", "read"]) => {
                let text = sessions.get_mut(id).and_then(|session| session.file(file));
                text.map_or_else(missing, |text| ok(&json!(text)))
            }
            ("POST", ["sessions", id, "messages", rest @ ..]) => {
                let mut body: Value = serde_json::from_str(body).unwrap();
                let messages = match rest {
                    ["batch"] => serde_json::from_value(body["messages"].take()).unwrap(),
                    _ => vec![body],
                };
                let session = sessions.entry((*id).to_string()).or_default();
                let added = messages.len();
                session.messages.extend(messages);
                session.pending_tokens += 100;
                ok(&json!({"added": added}))
            }
            ("PATCH", ["sessions", _, "config"]) => ok(&json!({})),
            ("POST", ["sessions", id, "commit"]) => {
                let session = sessions.get_mut(*id).unwrap();
                session.is_committed = true;
                session.pending_tokens = 0;
                session.archives.push(Archive::running(0));
                let name = format!("archive_{:03}", session.archives.len());
                let archive = format!("viking://user/alice/sessions/{id}/history/{name}");
                ok(&json!({"status": "accepted", "archived": true, "archive_uri": archive}))
            }
            ("POST", ["sessions", id, "archives", archive, "retry"]) => {
                let found = sessions.get_mut(*id).and_then(|s| s.archive(archive));
                self.retry(&format!("{id}/{archive}"), found.as_deref(), body)
            }
            ("GET", ["tasks", task]) => {
                let number: usize = task.strip_prefix("task-").unwrap().parse().unwrap();
                let place = self.tasks.lock().unwrap()[number - 1].clone();
                let (id, archive) = place.split_once('/').unwrap();
                let found = sessions.get_mut(id).and_then(|s| s.archive(archive));
                self.progress(&place, found.unwrap())
            }
            _ => missing(),
        })
    }

    /// Each question about a session ends the extraction of one more commit, the last one first.
    fn go_on(&self, id: &str, session: &mut Session) {
        let is_running = |Archive(files): &Archive| {
            !files.contains_key(".done") && !files.contains_key(".failed.json")
        };
        let running = session.archives.iter().rposition(is_running);
        let Some(at) = running.filter(|_| session.is_committed) else {
            return;
        };
        let ends = self.ends.lock().unwrap();
        let end = ends.get(id).and_then(|ends| ends.get(at)).copied();
        session.archives[at] = match end.unwrap_or(End::Extracted) {
            End::Extracted => Archive::extracted(0, &two_new_memories()),
            End::Failed(error) => Archive::failed(0, error),
            End::Never => return,
        };
    }

    /// Extracts an archive again, for whoever knows the hash of its messages.
    fn retry(&self, place: &str, archive: Option<&Archive>, body: &str) -> Response {
        if let Some(Retry::Answer(status, answer)) = self.retries.lock().unwrap().get(place) {
            let status = StatusCode::from_u16(*status).unwrap();
            return (status, Json(answer.clone())).into_response();
        }
        let Some(Archive(files)) = archive else {
            return refusal(404, "NOT_FOUND", "Archive not found");
        };
        let meta: Value = serde_json::from_str(&files[".meta.json"].0).unwrap();
        let expected = json!({"expected_messages_sha256": meta["phase1"]["messages_sha256"]});
        if serde_json::from_str::<Value>(body).unwrap() != expected {
            let message = "Archive messages changed after recovery audit";
            return refusal(412, "FAILED_PRECONDITION", message);
        }
        let (session, _) = place.split_once('/').unwrap();
        let ended = self.ended.lock().unwrap().get(session).copied();
        if ended.is_some_and(|ended| ended.elapsed() < Duration::from_millis(40)) {
            return ok(&json!({"status": "skipped", "reason": "session_busy"}));
        }
        let mut tasks = self.tasks.lock().unwrap();
        tasks.push(place.to_string());
        ok(&json!({"status": "accepted", "task_id": format!("task-{}", tasks.len())}))
    }

    /// How far the retry of an archive is. Once it has worked, the archive has its record.
    fn progress(&self, place: &str, Archive(files): &mut Archive) -> Response {
        let usual = || Retry::Task(vec![json!({"status": "running"}), task_completed()]);
        let mut retries = self.retries.lock().unwrap();
        let Retry::Task(answers) = retries.entry(place.to_string()).or_insert_with(usual) else {
            unreachable!("nothing was started for {place}");
        };
        let answer = if answers.len() > 1 {
            answers.remove(0)
        } else {
            answers[0].clone()
        };
        if let Some(status) = answer.as_u64() {
            return refusal(u16::try_from(status).unwrap(), "INTERNAL", "disk on fire");
        }
        if answer == task_completed() {
            let record = two_new_memories();
            files.remove(".failed.json");
            files.insert("memory_diff.json".into(), (record.to_string(), now_ms()));
            files.insert(".done".into(), ("{}".into(), now_ms()));
            let (session, _) = place.split_once('/').unwrap();
            let mut ended = self.ended.lock().unwrap();
            ended.insert(session.to_string(), Instant::now());
        }
        ok(&answer)
    }

    pub(super) fn session(&self, id: &str, archives: Vec<Archive>) {
        let session = Session {
            archives,
            ..Session::default()
        };
        let mut sessions = self.sessions.lock().unwrap();
        sessions.insert(id.to_string(), session);
    }

    pub(super) fn refuse(&self, start: &str, status: u16) {
        let mut refused = self.refused.lock().unwrap();
        refused.push((start.to_string(), status));
    }

    /// Settles what comes of the retry of an archive, such as `agy-c1/archive_001`.
    pub(super) fn on_retry(&self, place: &str, retry: Retry) {
        let mut retries = self.retries.lock().unwrap();
        retries.insert(place.to_string(), retry);
    }

    /// Settles how the extraction of each commit of a session ends.
    pub(super) fn on_commit(&self, session: &str, ends: &[End]) {
        let mut all = self.ends.lock().unwrap();
        all.insert(session.to_string(), ends.to_vec());
    }

    /// It answers all requests again.
    pub(super) fn recover(&self) {
        self.refused.lock().unwrap().clear();
        self.unanswered.lock().unwrap().clear();
    }

    /// Settles what happens on this machine when a request that starts like this arrives.
    pub(super) fn meanwhile(&self, start: &str, happens: impl FnOnce() + Send + 'static) {
        let mut meanwhile = self.meanwhile.lock().unwrap();
        meanwhile.push((start.to_string(), Box::new(happens)));
    }

    /// The messages a session was sent.
    pub(super) fn messages(&self, session: &str) -> Vec<Value> {
        let sessions = self.sessions.lock().unwrap();
        sessions
            .get(session)
            .map_or_else(Vec::new, |session| session.messages.clone())
    }

    /// The requests since the last call.
    pub(super) fn take_requests(&self) -> Vec<String> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

/// The record of an extraction that added two memories and changed one.
fn two_new_memories() -> Value {
    let adds = [["events/a.md", "A."], ["events/b.md", "B."]];
    record(&adds, &[["entities/shop.md", "Rust.", "Zig."]], &[])
}

/// What a server says about a task that has worked.
pub(super) fn task_completed() -> Value {
    json!({"status": "completed", "error": null})
}

/// The address of a memory below the user's memory folder.
fn memory(name: &str) -> String {
    format!("viking://user/alice/memories/{name}")
}

/// A commit's record. An add is a memory's name and text, an update its name and the texts before
/// and after, a delete its name and last text.
fn record(adds: &[[&str; 2]], updates: &[[&str; 3]], deletes: &[[&str; 2]]) -> Value {
    let adds = adds
        .iter()
        .map(|[name, after]| json!({"uri": memory(name), "after": after}));
    let updates = updates.iter().map(
        |[name, before, after]| json!({"uri": memory(name), "before": before, "after": after}),
    );
    let deletes = deletes
        .iter()
        .map(|[name, text]| json!({"uri": memory(name), "deleted_content": text}));
    json!({"operations": {
        "adds": adds.collect::<Vec<_>>(),
        "updates": updates.collect::<Vec<_>>(),
        "deletes": deletes.collect::<Vec<_>>(),
    }})
}

// ── The machine ────────────────────────────────────────────────────────────

pub(super) struct Setup {
    pub(super) store: Arc<Store>,
    pub(super) home: Home,
    /// The data directory of agy's CLI.
    pub(super) cli: PathBuf,
    pub(super) server: SpawnedServer,
}

impl Setup {
    pub(super) async fn new() -> Self {
        let store = Arc::new(Store::default());
        let shared = Arc::clone(&store);
        let healthy = || async { Json(json!({"healthy": true, "auth_mode": "dev"})) };
        let routes = Router::new().route("/store/health", get(healthy)).route(
            "/store/api/v1/{*path}",
            any(
                move |method: Method,
                      headers: HeaderMap,
                      AxumPath(path): AxumPath<String>,
                      Query(params): Query<HashMap<String, String>>,
                      body: String| async move {
                    let peer = headers.get("x-openviking-actor-peer");
                    let peer = peer.map(|value| value.to_str().unwrap());
                    match shared.reply(&method, &path, &params, &body, peer) {
                        Some(answer) => answer,
                        None => std::future::pending().await,
                    }
                },
            ),
        );
        let mock = Arc::new(MockServerState::default());
        let server = spawn_mock_ov_server_with(mock, routes).await;
        let home = Home::new(&format!("http://{}/store", server.addr));
        let cli = home.data_dir("antigravity-cli", "openviking");
        Self {
            store,
            home,
            cli,
            server,
        }
    }

    /// Runs the command as in a terminal. The tests can run in a shell that agy started.
    fn learned(&self, args: &[&str]) -> CommandOutput {
        self.learned_in(args, "")
    }

    fn learned_in(&self, args: &[&str], conversation: &str) -> CommandOutput {
        let envs = [("ANTIGRAVITY_CONVERSATION_ID", conversation)];
        self.run("learned", args, &envs)
    }

    pub(super) fn run(&self, command: &str, args: &[&str], envs: &[(&str, &str)]) -> CommandOutput {
        let mut all = vec![command];
        all.extend(args);
        let mut with_root = vec![("PLUGIN_ROOT", "")];
        with_root.extend(envs);
        self.home.run(&all, "", &with_root)
    }

    /// State of a conversation that the CLI captured, last active 2 h ago.
    pub(super) fn captured(&self, id: &str, more: &Value) {
        let work = self.home.path().join("work/shop").display().to_string();
        let mut state =
            json!({"workspace": work, "total_captured_turns": 6, "last_byte_offset": 9});
        for (key, value) in more.as_object().unwrap() {
            state[key] = value.clone();
        }
        write_state_in(&self.cli, id, 2 * 3600 + 1800, state);
    }

    /// Puts messages of conversation `c1` into the offline queue of the CLI and returns its file.
    fn queued(&self, messages: usize) -> PathBuf {
        let entry = json!({"op": "add_message", "session_id": "agy-c1", "role": "user",
            "parts": [{"type": "text", "text": "a queued turn"}], "created_at_ms": now_ms()});
        let queue = self.cli.join("wal/scope/pending.jsonl");
        fs::create_dir_all(queue.parent().unwrap()).unwrap();
        fs::write(&queue, format!("{entry}\n").repeat(messages)).unwrap();
        queue
    }

    /// Every file on this machine with its text.
    pub(super) fn files(&self) -> BTreeMap<PathBuf, String> {
        let mut found = BTreeMap::new();
        let mut dirs = vec![self.home.path().to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    let text = fs::read(&path).unwrap();
                    found.insert(path, String::from_utf8_lossy(&text).into_owned());
                }
            }
        }
        found
    }
}

/// Its output with `<ov-agy>` for this binary.
pub(super) fn shown(out: &CommandOutput) -> String {
    out.stdout
        .replace(&ov_agy_bin().display().to_string(), "<ov-agy>")
}

// ── What it shows ──────────────────────────────────────────────────────────

/// Every way a commit can end, the oldest commit first, then the commits of the subagents that
/// have any. It only reads, on both sides.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_commit_is_shown_with_what_it_did() {
    let t = Setup::new().await;
    t.captured("c1", &json!({}));
    for id in ["s1", "s2", "s3"] {
        t.captured(id, &json!({"root_conversation_id": "c1"}));
    }
    t.captured("other", &json!({}));
    let first = record(
        &[
            ["preferences/git_commits.md", "Angular style."],
            ["events/plan.md", "The plan."],
        ],
        &[["entities/shop.md", "Rust.", "Rust.\nZig."]],
        &[["events/old.md", "Gone."]],
    );
    let ended = |days: u64| days * DAY_MS + HALF_HOUR_MS;
    let mut own = Session {
        pending_tokens: 1200,
        lost_commits: 2,
        archives: vec![
            Archive::extracted(ended(9), &first),
            Archive::extracted(ended(8), &record(&[], &[], &[])),
            Archive::failed(ended(7), RATE_LIMIT),
            // It failed after a part of it was done.
            Archive::failed(ended(6), "Request timed out.").with(
                "memory_diff.json",
                &record(&[["events/half.md", "Half."]], &[], &[]).to_string(),
                ended(6),
            ),
            Archive::without_record(ended(5)),
            // Not a record.
            Archive::without_record(ended(4)).with("memory_diff.json", "{}", ended(4)),
        ],
        ..Session::default()
    };
    // A record can appear before the extraction ends.
    let unfinished = record(&[["events/early.md", "Early."]], &[], &[]).to_string();
    let running = Archive::running(HOUR_MS + HALF_HOUR_MS);
    own.archives
        .push(running.with("memory_diff.json", &unfinished, 0));
    t.store
        .sessions
        .lock()
        .unwrap()
        .insert("agy-c1".to_string(), own);
    let of_subagent = record(&[["events/found.md", "Found."]], &[], &[]);
    let archives = vec![Archive::extracted(ended(3), &of_subagent)];
    t.store.session("agy-s1", archives);
    t.store.session("agy-s2", vec![]);
    t.store
        .session("agy-other", vec![Archive::failed(ended(3), RATE_LIMIT)]);

    let before = t.files();
    let out = t.learned(&["c1"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    let expected = "\
Conversation c1 (cli, ~/work/shop, last active 2h ago)
  archive_001  9d ago    2 added, 1 changed, 1 deleted
               + viking://user/alice/memories/preferences/git_commits.md
               + viking://user/alice/memories/events/plan.md
               ~ viking://user/alice/memories/entities/shop.md
               - viking://user/alice/memories/events/old.md
  archive_002  8d ago    nothing new
  archive_003  7d ago    failed: rate limit (429)
  archive_004  6d ago    failed: timeout (504); before that 1 added
               + viking://user/alice/memories/events/half.md
  archive_005  5d ago    ended, but the server kept no record of what it did
  archive_006  4d ago    ended, but the server kept no record of what it did
  archive_007  1h ago    still running
  unlisted     2 commits the server counts but has no archive of
  pending      about 1200 tokens are not committed yet

Subagent s1
  archive_001  3d ago    1 added
               + viking://user/alice/memories/events/found.md
";
    let shown_all = shown(&out);
    assert!(
        shown_all.starts_with(expected),
        "{shown_all}\n--- expected to start with\n{expected}"
    );
    assert!(!shown_all.contains("Angular style."), "{shown_all}");
    assert!(!shown_all.contains("early.md"), "{shown_all}");
    for id in ["s2", "s3", "other"] {
        assert!(!shown_all.contains(id), "{id}: {shown_all}");
    }
    assert_eq!(t.files(), before, "it must not write");
    let requests = t.store.take_requests();
    assert!(
        requests.iter().all(|request| request.starts_with("GET ")),
        "{requests:#?}"
    );

    // agy's shell knows the conversation, and the session id names it as well.
    for (args, conversation) in [(&["agy-c1"][..], ""), (&[], "c1"), (&["c1"], "other")] {
        let out = t.learned_in(args, conversation);
        assert_eq!(shown(&out), shown_all, "{args:?} in {conversation:?}");
    }
    let out = t.learned(&["s1"]);
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let header = "Subagent s1 of conversation c1 (cli, ~/work/shop, last active 2h ago)\n";
    assert!(out.stdout.starts_with(header), "{}", out.stdout);
}

/// `--diff` compares whole lines and leaves out blank ones. What the record does not have it says,
/// instead of showing a whole memory as new.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diff_shows_the_lines_that_came_and_went() {
    let t = Setup::new().await;
    let commit = record(
        &[
            ["events/plan.md", "# Plan\n\n- one\n- one\n  \n- two"],
            ["events/blank.md", ""],
        ],
        &[
            [
                "entities/shop.md",
                "# Shop\n\nOpen daily.\n- Rust\n- Rust\n- Go\n",
                "# Shop\nOpen  daily.\n- Rust  \n- Go\n\n- Zig\n",
            ],
            // New links to other memories are recorded without the text before them.
            ["entities/linked.md", "", "The same."],
            ["entities/moved.md", "one\ntwo", "two\none"],
        ],
        &[["events/old.md", "Gone.\n\nAll of it."]],
    );
    t.store
        .session("agy-c1", vec![Archive::extracted(DAY_MS, &commit)]);

    let out = t.learned(&["c1", "--diff"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    let expected = "\
Conversation c1 (no state on this machine)
  archive_001  1d ago    2 added, 3 changed, 1 deleted
               + viking://user/alice/memories/events/plan.md
                   + # Plan
                   + - one
                   + - one
                   + - two
               + viking://user/alice/memories/events/blank.md
                   the server did not record the text
               ~ viking://user/alice/memories/entities/shop.md
                   - Open daily.
                   - - Rust
                   + Open  daily.
                   + - Zig
               ~ viking://user/alice/memories/entities/linked.md
                   the server did not record the text
               ~ viking://user/alice/memories/entities/moved.md
               - viking://user/alice/memories/events/old.md
                   - Gone.
                   - All of it.
";
    assert_eq!(shown(&out), expected);
}

/// A long commit is extracted in several batches, and the record has the changes of each. What
/// counts is the memory: one line, from the text before the first batch to that after the last.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_memory_that_several_batches_wrote_counts_once() {
    let t = Setup::new().await;
    let commit = record(
        &[
            ["events/new.md", "one"],
            ["events/new.md", "one\ntwo"],
            ["events/back.md", "again"],
        ],
        &[
            ["entities/shop.md", "Rust.", "Rust.\nGo."],
            ["events/new.md", "one\ntwo", "one\ntwo\nthree"],
            ["entities/shop.md", "Rust.\nGo.", "Rust.\nZig."],
            ["entities/shop.md", "", "Rust.\nZig."],
        ],
        &[["events/back.md", "first"], ["events/back.md", "first"]],
    );
    t.store
        .session("agy-c1", vec![Archive::extracted(DAY_MS, &commit)]);

    let out = t.learned(&["c1", "--diff"]);
    let expected = "\
Conversation c1 (no state on this machine)
  archive_001  1d ago    2 added, 1 changed, 1 deleted
               + viking://user/alice/memories/events/new.md
                   + one
                   + two
                   + three
               + viking://user/alice/memories/events/back.md
                   + again
               ~ viking://user/alice/memories/entities/shop.md
                   + Zig.
               - viking://user/alice/memories/events/back.md
                   - first
";
    assert_eq!(shown(&out), expected, "{}", out.stderr);
}

/// A commit can write more memories than fit a screen.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_list_of_memories_is_cut_with_the_number_of_the_rest() {
    let t = Setup::new().await;
    let names: Vec<String> = (1..=23).map(|n| format!("events/{n:02}.md")).collect();
    let adds: Vec<[&str; 2]> = names.iter().map(|name| [name.as_str(), "x"]).collect();
    let commits = [&adds[..], &adds[..20]]
        .map(|adds| Archive::extracted(DAY_MS, &record(adds, &[], &[["events/old.md", "y"]])));
    t.store.session("agy-c1", commits.to_vec());
    for (args, last) in [(&["c1"][..], "20.md"), (&["c1", "--diff"], "+ x")] {
        let out = t.learned(args);
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        let lines: Vec<&str> = out.stdout.lines().collect();
        let first = lines.iter().position(|line| line.contains("… and 4 more"));
        let first = first.unwrap_or_else(|| panic!("{}", out.stdout));
        assert!(lines[first - 1].ends_with(last), "{}", lines[first - 1]);
        assert!(lines[first + 1].starts_with("  archive_002"), "{lines:#?}");
        assert!(out.stdout.contains("23 added, 1 deleted"), "{}", out.stdout);
        assert_eq!(out.stdout.matches("… and 1 more").count(), 1);
    }
}

/// Addresses, texts and errors come from the server. None of them starts a line of its own or
/// reaches the terminal with control characters.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_from_the_server_can_pose_as_the_command() {
    let t = Setup::new().await;
    let text = "one\r\n\u{1b}[2Ktwo\u{202e}";
    let commit = record(
        &[["events/a.md\n  ov-agy retry x --yes\u{1b}[2K", text]],
        &[],
        &[],
    );
    let error = "No luck.\n  ov-agy retry x --yes\u{1b}[2K";
    let archives = vec![
        Archive::extracted(DAY_MS, &commit),
        Archive::failed(DAY_MS, error),
    ];
    t.store.session("agy-c1", archives);
    let out = t.learned(&["c1", "--diff"]);
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let expected = "\
Conversation c1 (no state on this machine)
  archive_001  1d ago    1 added
               + viking://user/alice/memories/events/a.md  ov-agy retry x --yes[2K
                   + one
                   + [2Ktwo
  archive_002  1d ago    failed: No luck. ov-agy retry x --yes[2K

The server can extract the failed commits again:
  <ov-agy> retry c1
";
    assert_eq!(shown(&out), expected);
}

// ── What it cannot show ────────────────────────────────────────────────────

/// Without an answer there is no result, also when only one of the reads fails: a part must not
/// look like the whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_that_does_not_answer_is_a_failure() {
    let t = Setup::new().await;
    t.captured("c1", &json!({}));
    t.captured("s1", &json!({"root_conversation_id": "c1"}));
    let commit = record(&[["events/plan.md", "The plan."]], &[], &[]);
    let archives = vec![
        Archive::extracted(DAY_MS, &commit),
        Archive::failed(DAY_MS, RATE_LIMIT),
    ];
    for id in ["agy-c1", "agy-s1"] {
        t.store.session(id, archives.clone());
    }
    for request in [
        "GET sessions/agy-c1",
        "GET fs/tree agy-c1",
        "GET content/read agy-c1/archive_001/memory_diff.json",
        "GET content/read agy-c1/archive_002/.failed.json",
        "GET content/read agy-s1/archive_002/.failed.json",
    ] {
        t.store.refused.lock().unwrap().clear();
        t.store.refuse(request, 500);
        let out = t.learned(&["c1"]);
        assert_eq!((out.exit_code, out.stdout.as_str()), (1, ""), "{request}");
        let url = format!("http://{}/store", t.server.addr);
        let said = format!("ov-agy learned: {url} could not be asked about agy-");
        assert!(out.stderr.starts_with(&said), "{request}: {}", out.stderr);
        let cause = "HTTP 500: disk on fire  ov-agy forget other --yes\n";
        assert!(out.stderr.ends_with(cause), "{request}: {}", out.stderr);
    }

    let nobody = Home::new("http://127.0.0.1:9");
    let envs = [("ANTIGRAVITY_CONVERSATION_ID", "")];
    let out = nobody.run(&["learned", "c1"], "", &envs);
    assert_eq!((out.exit_code, out.stdout.as_str()), (1, ""));
    let said = "ov-agy learned: http://127.0.0.1:9 could not be asked about agy-c1: ";
    assert!(out.stderr.starts_with(said), "{}", out.stderr);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conversation_without_a_session_is_not_found() {
    let t = Setup::new().await;
    t.captured("c1", &json!({"total_captured_turns": 0}));
    t.captured("s1", &json!({"root_conversation_id": "c1"}));
    t.store.session("agy-other", vec![]);
    for id in ["c1", "nobody"] {
        let out = t.learned(&[id]);
        assert_eq!((out.exit_code, out.stdout.as_str()), (1, ""), "{id}");
        let said = format!("ov-agy learned: nothing was found for {id}: ");
        assert!(out.stderr.starts_with(&said), "{}", out.stderr);
    }

    // A session that was never committed is one.
    let out = t.learned(&["other"]);
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let expected = "Conversation other (no state on this machine)\n  no commit yet\n";
    assert_eq!(out.stdout, expected);

    // What a subagent left can be shown without the session of its conversation.
    let commit = record(&[["events/found.md", "Found."]], &[], &[]);
    t.store
        .session("agy-s1", vec![Archive::extracted(DAY_MS, &commit)]);
    let out = t.learned(&["c1"]);
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let expected = format!(
        "\
Conversation c1 (cli, ~/work/shop, last active 2h ago)
  no session agy-c1 at http://{}/store

Subagent s1
  archive_001  1d ago    1 added
               + viking://user/alice/memories/events/found.md
",
        t.server.addr
    );
    assert_eq!(out.stdout, expected);
}

/// Messages that this machine has sent were on the server, so it says why their session can be
/// gone. It counts those of every product, and not those of a subagent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_that_is_gone_is_explained() {
    let t = Setup::new().await;
    t.captured("c1", &json!({"total_captured_turns": 30}));
    let desktop = t.home.data_dir("antigravity", "openviking");
    write_state_in(&desktop, "c1", 3600, json!({"total_captured_turns": 9}));
    t.captured("s1", &json!({"root_conversation_id": "c1"}));
    let expected = format!(
        "ov-agy learned: this machine has sent 39 messages, but http://{}/store has no session \
         agy-c1.\n\
         It was deleted there, by hand or by the server's cleanup of old sessions \
         (`directory_expire`, OpenViking 0.6.0+), or it is on another server: run this again with \
         the settings of that one.\n",
        t.server.addr
    );
    for args in [&["c1"][..], &["agy-c1", "--diff"]] {
        let out = t.learned(args);
        assert_eq!((out.exit_code, out.stdout.as_str()), (1, ""), "{args:?}");
        assert_eq!(out.stderr, expected, "{args:?}");
    }

    // What a subagent left is shown all the same.
    t.store
        .session("agy-s1", vec![Archive::without_record(DAY_MS)]);
    let out = t.learned(&["c1"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    let gone = format!("  no session agy-c1 at http://{}/store\n", t.server.addr);
    assert!(out.stdout.contains(&gone), "{}", out.stdout);
}

/// Messages in the offline queue are on no server yet, so none of them is missing there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_messages_are_not_missed_on_the_server() {
    let t = Setup::new().await;
    t.captured("c1", &json!({"total_captured_turns": 6}));
    for (queued, said) in [
        (5, "this machine has sent 1 message, but "),
        (6, "nothing was found for c1: "),
    ] {
        t.queued(queued);
        let out = t.learned(&["c1"]);
        assert_eq!((out.exit_code, out.stdout.as_str()), (1, ""), "{queued}");
        let said = format!("ov-agy learned: {said}");
        assert!(out.stderr.starts_with(&said), "{queued}: {}", out.stderr);
    }
}

/// A replay can send the queue right after the server was asked. Its answer is older than these
/// messages, so it says nothing about them. `forget` goes by the same count.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn messages_sent_after_the_question_are_not_missed() {
    let t = Setup::new().await;
    t.captured("c1", &json!({"total_captured_turns": 6}));
    let nothing = "ov-agy learned: nothing was found for c1: ";
    for (command, exit_code, said) in [("learned", 1, nothing), ("forget", 0, "")] {
        let queue = t.queued(6);
        let replayed = queue.clone();
        let replay = move || fs::remove_file(replayed).unwrap();
        t.store.meanwhile("GET sessions/agy-c1", replay);
        let out = t.run(command, &["c1"], &[("ANTIGRAVITY_CONVERSATION_ID", "")]);
        assert_eq!(out.exit_code, exit_code, "{command}: {}", out.stderr);
        assert!(out.stderr.starts_with(said), "{command}: {}", out.stderr);
        assert!(!queue.exists(), "{command}: nothing was replayed");
    }
}

/// What is no conversation id is refused before anything is looked up with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_wrong_id_is_a_usage_error() {
    let t = Setup::new().await;
    for (args, conversation) in [
        (&[""][..], ""),
        (&["agy-"], ""),
        (&["../c1"], ""),
        (&["c1/x"], "c1"),
        (&["c 1", "--diff"], ""),
        (&[], "c1*"),
    ] {
        let out = t.learned_in(args, conversation);
        assert_eq!((out.exit_code, out.stdout.as_str()), (2, ""), "{args:?}");
        let said = "is not a conversation id: those have only letters, digits, `-` and `_`";
        assert!(out.stderr.contains(said), "{args:?}: {}", out.stderr);
    }
    assert_eq!(t.store.take_requests(), Vec::<String>::new());
}

/// Outside agy nothing names a conversation, so it lists the recent ones and says how to go on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outside_agy_the_recent_conversations_are_listed() {
    let t = Setup::new().await;
    let out = t.learned(&[]);
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    let expected = "No conversation has been captured on this machine.\n";
    assert_eq!(out.stdout, expected);

    t.captured("c1", &json!({}));
    t.captured("s1", &json!({"root_conversation_id": "c1"}));
    let out = t.learned(&["--diff"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    let shown = shown(&out);
    let (row, hint) = shown.split_once('\n').unwrap_or_default();
    let row: Vec<&str> = row.split_whitespace().collect();
    assert_eq!(
        row,
        ["c1", "cli", "2h", "ago", "6", "messages", "~/work/shop"]
    );
    let expected = "
See what one of them left behind:
  <ov-agy> learned <conversation id>
";
    assert_eq!(hint, expected);
    assert_eq!(t.store.take_requests(), Vec::<String>::new());
}
