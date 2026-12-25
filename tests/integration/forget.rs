//! `ov-agy forget` against an in-memory `OpenViking`: what it shows, what it deletes and what it
//! keeps, in which order, and what a second run finds after a step failed.
//! The commands it prints are run by `/bin/sh`.
#![cfg(unix)]

use super::*;

use std::collections::BTreeMap;

use axum::http::Method;
use axum::routing::any;

const HOUR_MS: u64 = 60 * 60 * 1000;

// ── The server ─────────────────────────────────────────────────────────────

/// The part of a server that `forget` and the worker use, in memory. It answers under `/store`,
/// because the common mock serves some of these paths to the other tests.
#[derive(Default)]
struct Store {
    sessions: Mutex<BTreeMap<String, Session>>,
    /// The text of each memory by its address.
    memories: Mutex<BTreeMap<String, String>>,
    /// What it keeps at the end of a stored memory, unless that was written once and for one commit.
    fields: Mutex<BTreeMap<String, Value>>,
    /// Every request, as `METHOD path address`, with the options that are on.
    requests: Mutex<Vec<String>>,
    /// Requests that start like this get this status and body.
    refused: Mutex<Vec<(String, u16, &'static str)>>,
    /// Session deletes are acknowledged but not carried out.
    keep_sessions: AtomicBool,
    /// The next delete of a memory comes together with a commit of `agy-c1`.
    commits_itself: AtomicBool,
    /// Message writes that arrived, and whether they wait before they are answered.
    writes: AtomicUsize,
    hold_writes: AtomicBool,
    /// Requests that are being answered, the most there were at the same time, and whether each
    /// takes long enough to meet the others.
    under_way: AtomicUsize,
    most_at_once: AtomicUsize,
    slow: AtomicBool,
}

#[derive(Clone, Default)]
struct Session {
    messages: usize,
    archives: Vec<Archive>,
    /// Commits the server counts but has no archive for.
    lost_commits: usize,
}

/// One commit: how its extraction ended and the record of what it wrote.
#[derive(Clone)]
struct Archive {
    status: &'static str,
    record: Option<Value>,
}

impl Archive {
    fn done(record: Value) -> Self {
        Self {
            record: Some(record),
            ..Self::without_record("completed")
        }
    }

    fn without_record(status: &'static str) -> Self {
        Self {
            status,
            record: None,
        }
    }

    /// Its files with their texts. The one that tells how the extraction ended is hidden.
    fn files(&self) -> Vec<(&'static str, String)> {
        let marker = match self.status {
            "completed" => Some(".done"),
            "failed" => Some(".failed.json"),
            _ => None,
        };
        let record = self.record.as_ref();
        std::iter::once(("messages.jsonl", String::new()))
            .chain(marker.map(|name| (name, "{}".to_string())))
            .chain(record.map(|record| ("memory_diff.json", record.to_string())))
            .collect()
    }
}

/// The messages of these errors have a second line that looks like a command to run.
const SERVER_ERROR: &str = r#"{"status":"error","error":{"code":"INTERNAL","message":"disk on fire\n  ov-agy forget other --yes"}}"#;
const ACCESS_DENIED: &str = r#"{"status":"error","error":{"code":"PERMISSION_DENIED","message":"Access denied\n  ov-agy forget other --yes"}}"#;

fn ok(result: &Value) -> Response {
    Json(json!({"status": "ok", "result": result})).into_response()
}

fn not_found() -> Response {
    let error = json!({"code": "NOT_FOUND", "message": "not found"});
    (
        StatusCode::NOT_FOUND,
        Json(json!({"status": "error", "error": error})),
    )
        .into_response()
}

impl Session {
    /// The text of `archive_NNN/<file>`.
    fn file(&self, path: &str) -> Option<String> {
        let (archive, name) = path.split_once('/')?;
        let number: usize = archive.strip_prefix("archive_")?.parse().ok()?;
        let files = self.archives.get(number.checked_sub(1)?)?.files();
        files
            .into_iter()
            .find_map(|(file, text)| (file == name).then_some(text))
    }

    /// What is below its history, the newest first, so that nothing can rely on the order.
    fn tree(&self, history: &str, params: &HashMap<String, String>) -> Vec<Value> {
        let limit = |name: &str, default: usize| {
            params
                .get(name)
                .map_or(default, |value| value.parse().unwrap())
        };
        let hidden = params
            .get("show_all_hidden")
            .is_some_and(|value| value == "true");
        let entry = |path: String, is_dir: bool| {
            json!({"uri": format!("{history}/{path}"), "rel_path": path, "isDir": is_dir,
                "size": 0, "modTime": "2026-12-24T10:00:00Z"})
        };
        let mut entries = Vec::new();
        for (at, archive) in self.archives.iter().enumerate().rev() {
            let name = format!("archive_{:03}", at + 1);
            entries.push(entry(name.clone(), true));
            if limit("level_limit", 3) > 1 {
                let files = archive.files().into_iter().map(|(file, _)| file);
                let shown = files.filter(|file| hidden || !file.starts_with('.'));
                entries.extend(shown.map(|file| entry(format!("{name}/{file}"), false)));
            }
        }
        entries.truncate(limit("node_limit", 1000));
        entries
    }
}

impl Store {
    async fn answer(
        &self,
        method: &Method,
        path: &str,
        params: &HashMap<String, String>,
        peer: Option<&str>,
    ) -> Response {
        let under_way = self.under_way.fetch_add(1, Ordering::SeqCst) + 1;
        self.most_at_once.fetch_max(under_way, Ordering::SeqCst);
        if self.slow.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let reply = self.reply(method, path, params, peer).await;
        self.under_way.fetch_sub(1, Ordering::SeqCst);
        reply
    }

    async fn reply(
        &self,
        method: &Method,
        path: &str,
        params: &HashMap<String, String>,
        peer: Option<&str>,
    ) -> Response {
        let address = params
            .get("uri")
            .map(|uri| uri.replacen("viking://~/", "viking://user/alice/", 1))
            .unwrap_or_default();
        let mut line = format!("{method} {path} {address}").trim_end().to_string();
        for option in ["recursive", "raw"] {
            if params.get(option).is_some_and(|value| value == "true") {
                line = format!("{line} {option}");
            }
        }
        self.requests.lock().unwrap().push(line.clone());

        let parts: Vec<&str> = path.split('/').collect();
        if method == Method::POST && matches!(parts[..], ["sessions", _, "messages", ..]) {
            self.writes.fetch_add(1, Ordering::SeqCst);
            while self.hold_writes.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        let refused = self.refused.lock().unwrap().clone();
        if let Some((_, status, body)) = refused.iter().find(|(start, ..)| line.starts_with(start))
        {
            return (StatusCode::from_u16(*status).unwrap(), *body).into_response();
        }
        // The server hides from one peer what another one remembers.
        let owner = address
            .split_once("/peers/")
            .and_then(|(_, rest)| rest.split('/').next());
        if owner.is_some() && peer.is_some() && peer != owner {
            return (StatusCode::FORBIDDEN, ACCESS_DENIED).into_response();
        }
        let mut sessions = self.sessions.lock().unwrap();
        let mut memories = self.memories.lock().unwrap();
        match (method.as_str(), &parts[..]) {
            ("GET", ["sessions", id]) => sessions.get(*id).map_or_else(not_found, |session| {
                ok(&json!({
                    "session_id": id,
                    "message_count": 0,
                    "total_message_count": session.messages,
                    "commit_count": session.archives.len() + session.lost_commits,
                    "pending_tokens": 0,
                }))
            }),
            ("DELETE", ["sessions", id]) => {
                if !sessions.contains_key(*id) {
                    return not_found();
                }
                if !self.keep_sessions.load(Ordering::SeqCst) {
                    sessions.remove(*id);
                }
                ok(&json!({"session_id": id}))
            }
            ("POST", ["sessions", id, "messages", ..]) => {
                sessions.entry((*id).to_string()).or_default().messages += 1;
                ok(&json!({"session_id": id}))
            }
            ("POST", ["sessions", id, "commit"]) | ("PATCH", ["sessions", id, "config"]) => {
                ok(&json!({"session_id": id}))
            }
            ("GET", ["fs", "tree"]) => {
                let session = address
                    .strip_prefix("viking://user/alice/sessions/")
                    .and_then(|rest| rest.strip_suffix("/history"))
                    .and_then(|id| sessions.get(id))
                    .filter(|session| !session.archives.is_empty());
                session.map_or_else(not_found, |session| {
                    ok(&json!(session.tree(&address, params)))
                })
            }
            ("GET", ["content", "read"]) => {
                let of_session = address
                    .strip_prefix("viking://user/alice/sessions/")
                    .and_then(|rest| rest.split_once("/history/"))
                    .and_then(|(id, file)| sessions.get(id)?.file(file));
                let of_memory = || {
                    let text = memories.get(&address)?;
                    if params.get("raw").is_none_or(|raw| raw != "true") {
                        return Some(text.clone());
                    }
                    let fields = self.fields.lock().unwrap().get(&address).cloned();
                    let once = || json!({"source_extraction_id": "1f", "version": 1});
                    let fields = fields.unwrap_or_else(once);
                    Some(format!("{text}\n\n<!-- MEMORY_FIELDS\n{fields:#}\n-->"))
                };
                of_session
                    .or_else(of_memory)
                    .map_or_else(not_found, |text| ok(&json!(text)))
            }
            ("DELETE", ["fs"]) => {
                memories.remove(&address);
                if self.commits_itself.swap(false, Ordering::SeqCst) {
                    let archives = &mut sessions.get_mut("agy-c1").unwrap().archives;
                    archives.push(Archive::without_record("pending"));
                }
                ok(&json!({"uri": address, "semantic_status": "queued"}))
            }
            _ => not_found(),
        }
    }

    fn session(&self, id: &str, messages: usize, archives: Vec<Archive>) {
        let session = Session {
            messages,
            archives,
            lost_commits: 0,
        };
        let mut sessions = self.sessions.lock().unwrap();
        sessions.insert(id.to_string(), session);
    }

    fn memory(&self, name: &str, text: &str) {
        let mut memories = self.memories.lock().unwrap();
        memories.insert(memory(name), text.to_string());
    }

    fn refuse(&self, start: &str, status: u16, body: &'static str) {
        let mut refused = self.refused.lock().unwrap();
        refused.push((start.to_string(), status, body));
    }

    fn accept_everything(&self) {
        self.refused.lock().unwrap().clear();
    }

    fn session_ids(&self) -> Vec<String> {
        self.sessions.lock().unwrap().keys().cloned().collect()
    }

    fn memory_names(&self) -> Vec<String> {
        let memories = self.memories.lock().unwrap();
        memories
            .keys()
            .map(|uri| uri.replacen(&memory(""), "", 1))
            .collect()
    }

    /// The requests since the last call.
    fn take_requests(&self) -> Vec<String> {
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

/// The address of a memory below the user's memory folder.
fn memory(name: &str) -> String {
    format!("viking://user/alice/memories/{name}")
}

/// A commit's record. An add is a memory's name and text, an update its name and the texts before
/// and after, a delete its name and last text. The first folder is the memory's type.
fn record(adds: &[[&str; 2]], updates: &[[&str; 3]], deletes: &[[&str; 2]]) -> Value {
    let change = |name: &str, texts: Value| {
        let mut change = json!({"uri": memory(name), "memory_type": name.split('/').next()});
        let fields = change.as_object_mut().unwrap();
        fields.extend(texts.as_object().unwrap().clone());
        change
    };
    let adds = adds
        .iter()
        .map(|[name, after]| change(name, json!({"after": after})));
    let updates = updates
        .iter()
        .map(|[name, before, after]| change(name, json!({"before": before, "after": after})));
    let deletes = deletes
        .iter()
        .map(|[name, text]| change(name, json!({"deleted_content": text})));
    json!({
        "archive_uri": "viking://user/alice/sessions/x",
        "extracted_at": "2026-12-24T10:00:00+00:00",
        "operations": {
            "adds": adds.collect::<Vec<_>>(),
            "updates": updates.collect::<Vec<_>>(),
            "deletes": deletes.collect::<Vec<_>>(),
        },
        "skipped_operations": [],
    })
}

// ── The machine ────────────────────────────────────────────────────────────

struct Setup {
    store: Arc<Store>,
    temp: TempDir,
    paths: TestConfigPaths,
    envs: Vec<(String, String)>,
    server: SpawnedServer,
}

impl Setup {
    async fn new() -> Self {
        let store = Arc::new(Store::default());
        let shared = Arc::clone(&store);
        let routes = Router::new().route(
            "/store/api/v1/{*path}",
            any(
                move |method: Method,
                      headers: HeaderMap,
                      AxumPath(path): AxumPath<String>,
                      Query(params): Query<HashMap<String, String>>| {
                    let store = Arc::clone(&shared);
                    async move {
                        let peer = headers.get("x-openviking-actor-peer");
                        let peer = peer.and_then(|value| value.to_str().ok());
                        store.answer(&method, &path, &params, peer).await
                    }
                },
            ),
        );
        let mock = Arc::new(MockServerState::default());
        let server = spawn_mock_ov_server_with(mock, routes).await;
        let temp = TempDir::new().unwrap();
        fs::create_dir_all(temp.path().join("work/app")).unwrap();
        let url = format!("http://{}/store", server.addr);
        let paths = setup_test_ovcli(temp.path(), &url, "key");
        let mut envs = worker_envs(temp.path(), &paths);
        for (key, value) in [
            // The tests can run in a shell that agy started.
            ("ANTIGRAVITY_CONVERSATION_ID", ""),
            ("PLUGIN_ROOT", ""),
            // A test that holds a request must not lose it to a slow machine.
            ("OPENVIKING_TIMEOUT_MS", "120000"),
        ] {
            envs.push((key.to_string(), value.to_string()));
        }
        Self {
            store,
            temp,
            paths,
            envs,
            server,
        }
    }

    fn data(&self) -> &Path {
        &self.paths.plugin_data
    }

    /// The data directory of an agy product in which the plugin has captured something.
    fn product_data(&self, product: &str) -> PathBuf {
        let plugin_data = Path::new(".gemini").join(product).join("plugin_data");
        let dir = self.temp.path().join(plugin_data).join("openviking");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("last-capture.json"), "{}").unwrap();
        dir
    }

    fn envs_with(&self, more: &[(&str, &str)]) -> Vec<(String, String)> {
        let more = more.iter().map(|(k, v)| (k.to_string(), v.to_string()));
        self.envs.iter().cloned().chain(more).collect()
    }

    fn forget(&self, args: &[&str]) -> CommandOutput {
        self.forget_with(args, &[])
    }

    fn forget_with(&self, args: &[&str], more: &[(&str, &str)]) -> CommandOutput {
        let args: Vec<&str> = std::iter::once("forget")
            .chain(args.iter().copied())
            .collect();
        run_with(&args, &self.envs_with(more))
    }

    /// Runs `ov-agy` next to the test.
    fn start(&self, args: &[&str]) -> JoinHandle<CommandOutput> {
        let args: Vec<String> = args.iter().map(ToString::to_string).collect();
        let envs = self.envs.clone();
        task::spawn_blocking(move || {
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            run_with(&args, &envs)
        })
    }

    /// Runs a command that was printed, the way a user pastes it into a shell.
    fn paste(&self, command: &str) -> CommandOutput {
        let output = Command::new("/bin/sh")
            .args(["-c", command])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .envs(self.envs.iter().cloned())
            .stdin(Stdio::null())
            .output()
            .unwrap();
        CommandOutput {
            exit_code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        }
    }

    /// The arguments of a worker that captures one finished turn.
    fn worker_args(&self, id: &str, root: Option<&str>) -> Vec<String> {
        let transcript = self.temp.path().join(format!("{id}.jsonl"));
        write_transcript(
            &transcript,
            &[
                json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"Where do the backups live?"}),
            ],
        );
        let mut args = vec![
            "worker".to_string(),
            "--conversation-id".to_string(),
            id.to_string(),
            "--transcript-path".to_string(),
            transcript.display().to_string(),
            "--cwd".to_string(),
            self.temp.path().display().to_string(),
        ];
        if let Some(root) = root {
            args.extend(["--root-conversation-id".to_string(), root.to_string()]);
        }
        args
    }

    fn capture(&self, id: &str, root: Option<&str>) {
        let args = self.worker_args(id, root);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let out = run_with(&args, &self.envs);
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
    }

    /// Every file on this machine with its bytes, and every directory.
    fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut found = BTreeMap::new();
        let mut dirs = vec![self.temp.path().to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    found.insert(path.clone(), Vec::new());
                    dirs.push(path);
                } else {
                    let bytes = fs::read(&path).unwrap();
                    found.insert(path, bytes);
                }
            }
        }
        found
    }

    /// The whole situation of the main tests: conversation `c1` with two subagents, three commits,
    /// memories in every condition, and entries in the offline queue.
    fn populate(&self) {
        let work = self.temp.path().join("work/app").display().to_string();
        let mine = json!({"workspace": work, "total_captured_turns": 42, "last_byte_offset": 9,
            "updated_at_ms": now_ms() - 2 * HOUR_MS - 60_000});
        put_state(self.data(), "c1", mine.clone());
        for (id, root) in [("s1", "c1"), ("s2", "c1"), ("other-sub", "other")] {
            let mut state = mine.clone();
            state["root_conversation_id"] = json!(root);
            put_state(self.data(), id, state);
        }
        put_state(self.data(), "other", mine);

        let store = &self.store;
        // No commit takes anything out of a memory here, or none could be deleted.
        let first = record(
            &[
                ["events/plan.md", "The plan."],
                ["events/decision.md", "Backups go to the NAS."],
                ["events/shared.md", "Mine."],
                ["events/agenda.md", "Monday."],
                ["events/lost.md", "Short-lived."],
                ["events/blank.md", ""],
                ["events/outage.md", "The NAS was full."],
                ["events/again.md", "Recorded as new two times."],
                ["entities/joint.md", "The NAS, by two of them."],
                ["experiences/backup.md", "Check the lock first."],
                ["experiences/lost.md", "Short-lived as well."],
            ],
            &[],
            &[],
        );
        let second = record(
            &[["events/again.md", "Recorded as new two times."]],
            &[
                ["events/plan.md", "The plan.", "The plan.\nRevised."],
                [
                    "events/agenda.md",
                    "Monday.\nTuesday, says somebody else.",
                    "Monday.\nTuesday, says somebody else.\nWednesday.",
                ],
                ["preferences/team.md", "Rust.", "Rust.\nZig."],
            ],
            &[],
        );
        // New links to other memories are recorded as an update without the text before it.
        let third = record(&[], &[["events/plan.md", "", "The plan.\nRevised."]], &[]);
        let commits = [first, second, third].map(Archive::done);
        store.session("agy-c1", 42, commits.to_vec());
        // The subagent rewrote a memory the conversation created.
        let of_subagent = record(
            &[["events/found.md", "It was the cache."]],
            &[[
                "events/decision.md",
                "Backups go to the NAS.",
                "Backups go to the NAS.\nAt night.",
            ]],
            &[],
        );
        store.session("agy-s1", 3, vec![Archive::done(of_subagent)]);
        store.session("agy-s2", 1, Vec::new());
        store.session("agy-other", 7, Vec::new());
        store.session("agy-other-sub", 7, Vec::new());
        for (name, text) in [
            ("events/plan.md", "\nThe plan.\nRevised.\n"),
            ("events/decision.md", "Backups go to the NAS.\nAt night."),
            ("events/shared.md", "Mine, and somebody else's."),
            (
                "events/agenda.md",
                "Monday.\nTuesday, says somebody else.\nWednesday.",
            ),
            ("events/blank.md", "Nobody recorded this."),
            ("events/outage.md", "The NAS was full."),
            ("events/again.md", "Recorded as new two times."),
            ("entities/joint.md", "The NAS, by two of them."),
            ("experiences/backup.md", "Check the lock first."),
            ("preferences/team.md", "Rust.\nZig."),
            ("events/found.md", "It was the cache."),
            ("events/of-others.md", "Not from here."),
        ] {
            store.memory(name, text);
        }
        let two_commits = json!({"source_extraction_ids": ["1f", "2e"], "version": 1});
        for (name, fields) in [
            ("events/plan.md", json!({"version": 3})),
            ("events/decision.md", json!({"version": 2})),
            ("events/again.md", json!({"version": 2})),
            // There was an event of this name on that day. The record has it as new all the same.
            ("events/outage.md", json!({"version": 2})),
            ("entities/joint.md", two_commits),
        ] {
            store.fields.lock().unwrap().insert(memory(name), fields);
        }

        let scope = "a".repeat(64);
        let queued = ["agy-c1", "agy-other", "agy-c1", "agy-s1"].map(queued_entry);
        put_queue(self.data(), &scope, queued.concat().as_bytes());
        let queued = ["agy-c1", "agy-s2"].map(queued_entry);
        put_queue(self.data(), "", queued.concat().as_bytes());
    }
}

fn put_state(dir: &Path, id: &str, mut state: Value) {
    let dir = dir.join("state");
    fs::create_dir_all(&dir).unwrap();
    state["conversation_id"] = json!(id);
    state["ov_session_id"] = json!(format!("agy-{id}"));
    fs::write(dir.join(format!("{id}.json")), state.to_string()).unwrap();
}

fn state(dir: &Path, id: &str) -> Option<Value> {
    let bytes = fs::read(dir.join("state").join(format!("{id}.json"))).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Why a conversation is not captured, as its state in `dir` says; empty for one that is.
fn mark(dir: &Path, id: &str) -> String {
    let state = state(dir, id).unwrap_or_default();
    state["capture_off"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// The queue of a scope; the legacy file without one.
fn queue_path(dir: &Path, scope: &str) -> PathBuf {
    dir.join("wal").join(scope).join("pending.jsonl")
}

fn put_queue(dir: &Path, scope: &str, content: &[u8]) {
    let path = queue_path(dir, scope);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, content).unwrap();
}

fn queued_entry(session: &str) -> String {
    let entry = json!({"op": "add_message", "session_id": session, "role": "user",
        "parts": [{"type": "text", "text": "a queued turn"}], "created_at_ms": now_ms()});
    format!("{entry}\n")
}

/// The sessions of the entries in a queue file, in order.
fn queued_sessions(path: &Path) -> Vec<String> {
    let text = fs::read_to_string(path).unwrap_or_default();
    text.lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .map(|entry| entry["session_id"].as_str().unwrap().to_string())
        .collect()
}

/// The command in `text` that ends with these arguments, without its indentation.
fn printed_command(text: &str, arguments: &str) -> String {
    let line = text.lines().find(|line| line.ends_with(arguments));
    line.unwrap_or_else(|| panic!("no command `… {arguments}` in:\n{text}"))
        .trim()
        .to_string()
}

/// The output with the program's path replaced, since that differs between machines.
fn shown(out: &CommandOutput) -> String {
    let program = ov_agy_bin().display().to_string();
    out.stdout.replace(&program, "<ov-agy>")
}

/// Waits for a condition; a test that is stuck fails here instead of hanging.
async fn until(what: &str, ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Leaves a step that does not wait for a lock the time to do its damage. A correct one is still
/// waiting afterwards however long this takes.
async fn give_it_time() {
    tokio::time::sleep(Duration::from_millis(700)).await;
}

// ── The preview ────────────────────────────────────────────────────────────

/// Without `--yes` the command names the sessions, the queued entries and every memory by what
/// would become of it, and changes nothing on the machine or on the server.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_preview_lists_what_is_there_and_changes_nothing() {
    let t = Setup::new().await;
    t.populate();
    let before = t.files();

    let out = t.forget(&["c1"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    let expected = "\
Conversation c1 (~/plugin-data, ~/work/app, last active 2h ago)
  server     session agy-c1: 42 messages, 3 commits
  subagents  2 more sessions: agy-s1, agy-s2
  queue      5 entries wait in the offline queue
  created    3 memories, unchanged since; kept unless --memories is given
               viking://user/alice/memories/events/decision.md
               viking://user/alice/memories/events/found.md
               viking://user/alice/memories/events/plan.md
  kept       2 memories it created were changed later
               viking://user/alice/memories/events/agenda.md
               viking://user/alice/memories/events/shared.md
             5 memories it created may hold facts from other conversations
               viking://user/alice/memories/entities/joint.md
               viking://user/alice/memories/events/again.md
               viking://user/alice/memories/events/blank.md
               viking://user/alice/memories/events/outage.md
               viking://user/alice/memories/experiences/backup.md
             1 memory it only updated
               viking://user/alice/memories/preferences/team.md
  gone       2 memories it created: deleted or moved since

Nothing has been deleted. agy's own copy of the conversation stays on this machine.
Delete the sessions and queued entries, and stop capturing this conversation:
  <ov-agy> forget c1 --yes
Delete the 3 memories as well, which is not possible once the sessions are gone:
  <ov-agy> forget c1 --yes --memories
";
    assert_eq!(shown(&out), expected);

    let out = t.forget(&["agy-c1", "--memories"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    let expected = expected
        .replace(
            "since; kept unless --memories is given",
            "since: to be deleted",
        )
        .split("Delete the sessions")
        .next()
        .unwrap()
        .to_string()
        + "\
Delete the sessions, the queued entries and the 3 memories, and stop capturing this conversation:
  <ov-agy> forget c1 --yes --memories
";
    assert_eq!(shown(&out), expected);

    assert_eq!(t.files(), before, "a preview must not write");
    let requests = t.store.take_requests();
    assert_ne!(requests, Vec::<String>::new());
    assert!(
        requests.iter().all(|request| request.starts_with("GET ")),
        "{requests:#?}"
    );
}

/// agy tells its shell which conversation runs there. That names the conversation to preview, and
/// never the one to delete.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_running_conversation_can_be_previewed_but_not_deleted_without_its_id() {
    let t = Setup::new().await;
    t.populate();
    let before = t.files();
    let inside_agy = [("ANTIGRAVITY_CONVERSATION_ID", "c1")];

    let out = t.forget_with(&[], &inside_agy);
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert!(out.stdout.starts_with("Conversation c1 "), "{}", out.stdout);
    assert_eq!(shown(&out), shown(&t.forget(&["c1"])));

    t.store.take_requests();
    for args in [&["--yes"][..], &["--yes", "--memories"]] {
        let out = t.forget_with(args, &inside_agy);
        assert_eq!(out.exit_code, 2, "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(out.stderr.contains("--yes needs the id"), "{}", out.stderr);
    }
    assert_eq!(t.files(), before);
    assert_eq!(t.store.take_requests(), Vec::<String>::new());
}

/// An id that is no agy conversation id is refused before anything is looked up with it, and one
/// that nobody knows leaves no trace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_and_unknown_ids_change_nothing() {
    let t = Setup::new().await;
    t.populate();
    let before = t.files();

    for id in ["", "agy-", "../c1", "c1/x", "c 1", "c1.json", "c1*", "кот"] {
        for more in [&[][..], &["--yes"], &["--yes", "--memories"]] {
            let args: Vec<&str> = std::iter::once(id).chain(more.iter().copied()).collect();
            let out = t.forget(&args);
            assert_eq!(out.exit_code, 2, "{args:?}: {}{}", out.stdout, out.stderr);
            assert!(!out.stderr.is_empty(), "{args:?} must say what is wrong");
        }
        if !id.is_empty() {
            let out = t.forget_with(&[], &[("ANTIGRAVITY_CONVERSATION_ID", id)]);
            assert_eq!(out.exit_code, 2, "{id:?}: {}{}", out.stdout, out.stderr);
        }
    }
    assert_eq!(t.store.take_requests(), Vec::<String>::new());

    // `C1` is another conversation than `c1`, also where the file system ignores case.
    for id in ["nobody", "C1"] {
        for more in [&[][..], &["--yes"], &["--yes", "--memories"]] {
            let args: Vec<&str> = std::iter::once(id).chain(more.iter().copied()).collect();
            let out = t.forget(&args);
            assert_eq!(out.exit_code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
            let nothing = format!("nothing was found for {id}");
            assert!(out.stderr.contains(&nothing), "{args:?}: {}", out.stderr);
        }
    }
    assert_eq!(t.files(), before);
    assert_eq!(t.store.session_ids().len(), 5);
}

/// Outside agy and without an id, the command shows the ten most recent conversations of each
/// product, newest first, without subagents.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_an_id_the_recent_conversations_are_listed() {
    let t = Setup::new().await;
    let out = t.forget(&[]);
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert!(
        out.stdout.contains("No conversation"),
        "an empty machine: {}",
        out.stdout
    );

    let cli = t.product_data("antigravity-cli");
    let desktop = t.product_data("antigravity");
    let work = t.temp.path().join("work/app").display().to_string();
    let used = |hours: u64, turns: usize| {
        json!({"workspace": work, "total_captured_turns": turns, "last_byte_offset": 9,
            "updated_at_ms": now_ms() - hours * HOUR_MS - 60_000})
    };
    for n in 1..=12 {
        put_state(&cli, &format!("cli-{n:02}"), used(n, 5));
    }
    put_state(&desktop, "app-1", used(30, 17));
    let mut subagent = used(1, 5);
    subagent["root_conversation_id"] = json!("cli-01");
    put_state(&cli, "cli-sub", subagent);
    let mut marked = used(3, 8);
    marked["updated_at_ms"] = json!(now_ms() - 3 * HOUR_MS - 30 * 60_000);
    marked["capture_off"] = json!("forgotten");
    put_state(&desktop, "app-2", marked);
    // The same conversation was never captured by the CLI, which has only its mark.
    put_state(
        &cli,
        "app-2",
        json!({"capture_off": "forgotten", "updated_at_ms": now_ms()}),
    );
    fs::write(cli.join("state/no-id.json"), "{}").unwrap();

    let before = t.files();
    let out = t.forget(&[]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    let rows: Vec<Vec<&str>> = out
        .stdout
        .lines()
        .filter(|line| line.contains(" messages  "))
        .map(|line| line.split_whitespace().collect())
        .collect();
    let ids: Vec<&str> = rows.iter().map(|row| row[0]).collect();
    assert_eq!(
        ids,
        [
            "cli-01", "cli-02", "cli-03", "app-2", "cli-04", "cli-05", "cli-06", "cli-07",
            "cli-08", "cli-09", "cli-10", "app-1"
        ]
    );
    assert_eq!(
        rows[0],
        ["cli-01", "cli", "1h", "ago", "5", "messages", "~/work/app"]
    );
    assert_eq!(
        rows[3],
        [
            "app-2",
            "desktop",
            "3h",
            "ago",
            "8",
            "messages",
            "~/work/app",
            "(forgotten)"
        ]
    );
    assert_eq!(rows[11][..5], ["app-1", "desktop", "1d", "ago", "17"]);
    let hint = printed_command(&out.stdout, "forget <conversation id>");
    assert!(
        hint.starts_with(&ov_agy_bin().display().to_string()),
        "{hint}"
    );
    assert_eq!(t.files(), before);
    assert_eq!(t.store.take_requests(), Vec::<String>::new());
}

// ── Deleting ───────────────────────────────────────────────────────────────

/// The command the preview prints runs the launcher of the installed plugin, also from a folder
/// whose name needs quotes. It marks the conversation and its subagents, cleans the queue and
/// deletes their sessions. Memories stay, and so does everything of other conversations.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_printed_command_deletes_the_sessions_and_keeps_the_memories() {
    let t = Setup::new().await;
    t.populate();
    let root = t.temp.path().join("My Plugins/openviking");
    let launcher = root.join("scripts/ov-agy");
    fs::create_dir_all(launcher.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(ov_agy_bin(), &launcher).unwrap();
    let installed = [("PLUGIN_ROOT", root.to_str().unwrap())];
    let memories = t.store.memory_names();

    let preview = t.forget_with(&["c1"], &installed);
    let command = printed_command(&preview.stdout, "forget c1 --yes");
    assert_eq!(command, format!("'{}' forget c1 --yes", launcher.display()));
    t.store.take_requests();

    let out = t.paste(&command);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    let expected = "\
Conversation c1 (~/plugin-data, ~/work/app, last active 2h ago)
  capture    off for this conversation and 2 subagents
  queue      5 entries deleted
  kept       the memories it wrote; without the sessions they can no longer be listed
  server     3 sessions deleted: agy-c1, agy-s1, agy-s2

Forgotten. agy's own copy of the conversation stays on this machine.
What the model stored with the MCP `remember` tool stays as well: OpenViking does not know which \
conversation that came from.
";
    assert_eq!(shown(&out), expected);

    for id in ["c1", "s1", "s2"] {
        assert_eq!(mark(t.data(), id), "forgotten", "{id}");
    }
    for id in ["other", "other-sub"] {
        assert_eq!(mark(t.data(), id), "", "{id}");
    }
    assert_eq!(t.store.session_ids(), ["agy-other", "agy-other-sub"]);
    assert_eq!(t.store.memory_names(), memories);
    let scope = queue_path(t.data(), &"a".repeat(64));
    assert_eq!(queued_sessions(&scope), ["agy-other"]);
    assert!(!queue_path(t.data(), "").exists(), "nothing else was in it");

    // Each delete is checked with a read of the same session.
    let requests = t.store.take_requests();
    for (at, request) in requests.iter().enumerate() {
        assert!(!request.starts_with("DELETE fs"), "{request}");
        if let Some(session) = request.strip_prefix("DELETE ") {
            assert_eq!(requests.get(at + 1), Some(&format!("GET {session}")));
        }
    }

    // Afterwards there is nothing to look at and nothing to delete.
    let gone = "  server     no session agy-c1 at http://";
    let out = t.forget(&["c1"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    assert!(out.stdout.contains(gone), "{}", out.stdout);
    let nothing = "Nothing is left to delete";
    assert!(out.stdout.contains(nothing), "{}", out.stdout);
    assert!(!out.stdout.contains("--yes"), "{}", out.stdout);
    let out = t.paste(&command);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    assert!(out.stdout.contains(gone), "{}", out.stdout);
    assert!(!out.stdout.contains("deleted"), "{}", out.stdout);
}

/// With `--memories`, those the conversation created go when they still hold what it wrote. One
/// that somebody changed stays, also when the conversation wrote it again afterwards, and so does
/// one it only updated, one the server wrote for two conversations at once, one that was written
/// more often than the records say, one that is new in two records, one whose text is not recorded
/// and every experience. The memories go before the sessions, which hold the list of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_memories_nobody_else_touched_are_deleted_and_before_the_sessions() {
    let t = Setup::new().await;
    t.populate();
    let out = t.forget(&["c1", "--yes", "--memories"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    let expected = "\
Conversation c1 (~/plugin-data, ~/work/app, last active 2h ago)
  capture    off for this conversation and 2 subagents
  queue      5 entries deleted
  deleted    3 memories
               viking://user/alice/memories/events/decision.md
               viking://user/alice/memories/events/found.md
               viking://user/alice/memories/events/plan.md
  kept       2 memories it created were changed later
               viking://user/alice/memories/events/agenda.md
               viking://user/alice/memories/events/shared.md
             5 memories it created may hold facts from other conversations
               viking://user/alice/memories/entities/joint.md
               viking://user/alice/memories/events/again.md
               viking://user/alice/memories/events/blank.md
               viking://user/alice/memories/events/outage.md
               viking://user/alice/memories/experiences/backup.md
             1 memory it only updated
               viking://user/alice/memories/preferences/team.md
  gone       2 memories it created: deleted or moved since
  server     3 sessions deleted: agy-c1, agy-s1, agy-s2

Forgotten. agy's own copy of the conversation stays on this machine.
What the model stored with the MCP `remember` tool stays as well: OpenViking does not know which \
conversation that came from.
";
    assert_eq!(shown(&out), expected);
    assert_eq!(
        t.store.memory_names(),
        [
            "entities/joint.md",
            "events/again.md",
            "events/agenda.md",
            "events/blank.md",
            "events/of-others.md",
            "events/outage.md",
            "events/shared.md",
            "experiences/backup.md",
            "preferences/team.md"
        ]
    );
    assert_eq!(t.store.session_ids(), ["agy-other", "agy-other-sub"]);

    let requests = t.store.take_requests();
    let deletes: Vec<&String> = requests
        .iter()
        .filter(|request| request.starts_with("DELETE"))
        .collect();
    let expected: Vec<String> = ["events/decision.md", "events/found.md", "events/plan.md"]
        .iter()
        .map(|name| format!("DELETE fs {}", memory(name)))
        .chain(["agy-c1", "agy-s1", "agy-s2"].map(|id| format!("DELETE sessions/{id}")))
        .collect();
    assert_eq!(deletes, expected.iter().collect::<Vec<_>>());
    // Nobody gets the time to change a memory between its check and its delete.
    for (at, request) in requests.iter().enumerate() {
        if let Some(address) = request.strip_prefix("DELETE fs ") {
            assert_eq!(requests[at - 1], format!("GET content/read {address}"));
        }
    }
}

/// The server words facts anew when it puts them into another memory, and deletes a memory when it
/// finds the same in another one. Once a commit of the conversation or of a subagent took something
/// out of a memory, whoever that belongs to, nothing tells which memory has it now. So all those the
/// conversation created stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commit_that_took_something_out_of_a_memory_keeps_all_of_them() {
    const NAS: &str = "entities/nas.md";
    let folded = "The NAS has 8 TB. It is backed up nightly at two.";
    let foreign = ["preferences/backup.md", "Backups run at 02:00."];
    let none = || record(&[], &[], &[]);
    let created = || record(&[[NAS, folded]], &[], &[]);
    for (what, commit, of_subagent, writes) in [
        (
            "a foreign memory went into a new one",
            record(&[[NAS, folded]], &[], &[foreign]),
            none(),
            1,
        ),
        (
            "a foreign memory went into one it had",
            record(&[[NAS, "The NAS has 8 TB."]], &[], &[]),
            record(&[], &[[NAS, "The NAS has 8 TB.", folded]], &[foreign]),
            2,
        ),
        (
            "a foreign memory said the same",
            created(),
            record(&[], &[], &[foreign]),
            1,
        ),
        (
            "a line of a foreign memory went into a new one",
            record(
                &[[NAS, folded]],
                &[[
                    "entities/lab.md",
                    "Two switches.\nBackups at 02:00.",
                    "Two switches.",
                ]],
                &[],
            ),
            none(),
            1,
        ),
        (
            "an own memory was split",
            created(),
            record(
                &[["events/backup.md", "Backed up at two."]],
                &[[
                    "entities/disks.md",
                    "Eight disks.\nNightly backup.",
                    "Eight disks.",
                ]],
                &[],
            ),
            1,
        ),
        (
            "the memory was deleted before it was new",
            record(&[[NAS, folded]], &[], &[[NAS, "An older text."]]),
            none(),
            1,
        ),
    ] {
        let t = Setup::new().await;
        put_state(t.data(), "c1", json!({}));
        put_state(t.data(), "s1", json!({"root_conversation_id": "c1"}));
        t.store.session("agy-c1", 3, vec![Archive::done(commit)]);
        t.store
            .session("agy-s1", 3, vec![Archive::done(of_subagent)]);
        t.store.memory(NAS, folded);
        let written = json!({"version": writes});
        t.store.fields.lock().unwrap().insert(memory(NAS), written);

        let out = t.forget(&["c1"]);
        assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""), "{what}");
        let shared = "it created may hold facts from other conversations\n";
        assert!(out.stdout.contains(shared), "{what}: {}", out.stdout);
        assert!(out.stdout.contains(&memory(NAS)), "{what}: {}", out.stdout);
        assert!(!out.stdout.contains("--memories"), "{what}: {}", out.stdout);

        let out = t.forget(&["c1", "--yes", "--memories"]);
        assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""), "{what}");
        assert_eq!(t.store.memory_names(), [NAS], "{what}");
        assert_eq!(t.store.session_ids(), Vec::<String>::new(), "{what}");
    }
}

/// Of a long conversation every commit counts, and every memory that would be deleted or was
/// deleted is shown. Of those that stay the list ends after twenty.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_conversation_is_read_and_shown_in_full() {
    let t = Setup::new().await;
    put_state(t.data(), "c1", json!({}));
    let names = |folder: &str, count: usize| -> Vec<String> {
        let numbers = 1..=count;
        numbers.map(|n| format!("{folder}/{n:03}.md")).collect()
    };
    let (created, updated) = (names("events", 35), names("preferences", 24));
    let mut records = Vec::new();
    for name in &created {
        t.store.memory(name, "Text.");
        records.push(record(&[[name.as_str(), "Text."]], &[], &[]));
    }
    for name in &updated {
        records.push(record(&[], &[[name.as_str(), "One.", "One.\nTwo."]], &[]));
    }
    // The server lists a thousand files when it is not asked for more, here those of the newest
    // commits, and the memories are in the oldest.
    records.resize(260, record(&[], &[], &[]));
    let archives = records.into_iter().map(Archive::done).collect();
    t.store.session("agy-c1", 900, archives);

    for (args, label) in [
        (
            &["c1", "--memories"][..],
            "  created    35 memories, unchanged since",
        ),
        (&["c1", "--yes", "--memories"], "  deleted    35 memories\n"),
    ] {
        let out = t.forget(args);
        assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""), "{args:?}");
        assert!(out.stdout.contains(label), "{args:?}: {}", out.stdout);
        for name in &created {
            assert!(out.stdout.contains(&memory(name)), "{args:?}: {name}");
        }
        assert!(
            out.stdout
                .contains("  kept       24 memories it only updated\n"),
            "{args:?}: {}",
            out.stdout
        );
        let shown = updated
            .iter()
            .filter(|name| out.stdout.contains(&memory(name)));
        assert_eq!(shown.count(), 20, "{args:?}");
        assert!(out.stdout.contains("… and 4 more\n"), "{}", out.stdout);
    }
    assert_eq!(t.store.memory_names(), Vec::<String>::new());
}

/// A preview has several requests under way at once. A deletion has one, since the server locks and
/// summarizes folders for each.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memories_are_read_in_parallel_and_deleted_one_by_one() {
    let t = Setup::new().await;
    put_state(t.data(), "c1", json!({}));
    let names: Vec<String> = (1..=24).map(|n| format!("events/{n:02}.md")).collect();
    let adds: Vec<[&str; 2]> = names.iter().map(|name| [name.as_str(), "Text."]).collect();
    let commit = Archive::done(record(&adds, &[], &[]));
    t.store.session("agy-c1", 3, vec![commit]);
    for name in &names {
        t.store.memory(name, "Text.");
    }
    t.store.slow.store(true, Ordering::SeqCst);

    let out = t.forget(&["c1"]);
    assert!(
        out.stdout.contains("created    24 memories"),
        "{}",
        out.stdout
    );
    let at_once = t.store.most_at_once.swap(0, Ordering::SeqCst);
    assert!((2..=8).contains(&at_once), "{at_once}");
    let out = t.forget(&["c1", "--yes", "--memories"]);
    assert!(
        out.stdout.contains("deleted    24 memories"),
        "{}",
        out.stdout
    );
    assert_eq!(t.store.most_at_once.load(Ordering::SeqCst), 1);
}

/// A lock that cannot be taken stops the command before it deletes anything on the server, first
/// when it marks the conversation and then when it cleans the queue, which needs two of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lock_it_cannot_take_stops_it_before_the_server() {
    let t = Setup::new().await;
    t.populate();
    let sessions = t.store.session_ids();
    let queue = queue_path(t.data(), &"a".repeat(64));
    let queued = fs::read(&queue).unwrap();
    // A lock file that is a directory cannot be opened: the same failure as a lock that stays
    // busy, without the minute of waiting.
    let blocked = |name: &str| t.data().join("locks").join(format!("{name}.lock"));

    fs::create_dir_all(blocked("c1")).unwrap();
    let out = t.forget(&["c1", "--yes"]);
    assert_eq!(out.exit_code, 1, "{}{}", out.stdout, out.stderr);
    assert!(out.stderr.contains("lock"), "{}", out.stderr);
    printed_command(&out.stderr, "forget c1 --yes");
    assert_eq!(mark(t.data(), "c1"), "");
    assert_eq!(fs::read(&queue).unwrap(), queued);
    fs::remove_dir(blocked("c1")).unwrap();

    for lock in ["wal-replay-", "wal-"].map(|lock| blocked(&(lock.to_string() + &"a".repeat(64)))) {
        fs::create_dir_all(&lock).unwrap();
        let out = t.forget(&["c1", "--yes"]);
        assert_eq!(out.exit_code, 1, "{}{}", out.stdout, out.stderr);
        assert!(out.stderr.contains("queue"), "{}", out.stderr);
        printed_command(&out.stderr, "forget c1 --yes");
        assert_eq!(mark(t.data(), "c1"), "forgotten");
        assert_eq!(fs::read(&queue).unwrap(), queued);
        fs::remove_dir(&lock).unwrap();
    }

    assert_eq!(t.store.session_ids(), sessions);
    let out = t.forget(&["c1", "--yes"]);
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert_eq!(t.store.session_ids(), ["agy-other", "agy-other-sub"]);
}

// ── The offline queue ──────────────────────────────────────────────────────

/// Only the entries of the conversation and its subagents leave the queues, from every scope and
/// from the legacy file. All other lines keep their place and their bytes, also those this
/// version cannot read, and a queue without such an entry is not written at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_queues_lose_nothing_but_the_entries_of_the_conversation() {
    let t = Setup::new().await;
    put_state(t.data(), "c1", json!({}));
    put_state(t.data(), "s1", json!({"root_conversation_id": "c1"}));
    let mine = ["agy-c1", "agy-s1"].map(queued_entry);
    let kept: [&[u8]; 7] = [
        b"{ \"session_id\" : \"agy-other\", \"op\":\"commit\", \"created_at_ms\":1 }\r\n",
        b"\n",
        b"{\"op\":\"add_message\",\"session_id\":\"agy-c10\",\"future\":[1],\"created_at_ms\":1}\n",
        b"{\"op\":\"commit\",\"session_id\":\"c1\",\"created_at_ms\":1}\n",
        b"{\"op\":\"add_message\",\"session_id\":\"agy-c1\n",
        b"\xff\xfe\n",
        b"{\"session_id\":\"agy-x\",\"op\":\"add_message\",\"parts\":[{\"type\":\"text\",\"text\":\"agy-c1\"}],\"created_at_ms\":1}",
    ];
    let mut mixed = Vec::new();
    for line in &kept {
        mixed.extend_from_slice(mine[mixed.len() % 2].as_bytes());
        mixed.extend_from_slice(line);
    }
    let (scope_a, scope_b, scope_c) = ("a".repeat(64), "b".repeat(64), "c".repeat(64));
    put_queue(t.data(), &scope_a, &mixed);
    put_queue(t.data(), &scope_b, mine.concat().as_bytes());
    put_queue(t.data(), &scope_c, &kept.concat());
    put_queue(t.data(), "", &mixed);
    let untouched = queue_path(t.data(), &scope_c);
    let long_ago = std::time::SystemTime::now() - Duration::from_mins(150);
    let file = OpenOptions::new().write(true).open(&untouched).unwrap();
    file.set_modified(long_ago).unwrap();
    let written = fs::metadata(&untouched).unwrap().modified().unwrap();
    t.store.session("agy-c1", 1, Vec::new());

    let out = t.forget(&["c1"]);
    assert!(
        out.stdout.contains("queue      16 entries wait"),
        "{}{}",
        out.stdout,
        out.stderr
    );
    let out = t.forget(&["c1", "--yes"]);
    assert_eq!(out.exit_code, 0, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains("queue      16 entries deleted"),
        "{}",
        out.stdout
    );

    let lines = |scope: &str| {
        let bytes = fs::read(queue_path(t.data(), scope)).unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let expected = String::from_utf8_lossy(&kept.concat()).into_owned();
    assert_eq!(lines(&scope_a), expected);
    assert_eq!(lines(""), expected);
    assert_eq!(lines(&scope_c), expected);
    assert_eq!(
        fs::metadata(&untouched).unwrap().modified().unwrap(),
        written,
        "a queue without entries of the conversation is not rewritten"
    );
    assert!(!queue_path(t.data(), &scope_b).exists(), "an empty queue");
}

/// A replay that runs writes back what it could not send when it ends, so the queue is cleaned
/// after it. Cleaned earlier, the entries of the conversation would come back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_queue_is_cleaned_after_a_replay_that_is_running() {
    let t = Setup::new().await;
    t.store.refuse("POST sessions/", 503, SERVER_ERROR);
    t.capture("c1", None);
    t.capture("loud", None);
    let queue = active_wal_path(t.data());
    assert_eq!(queued_sessions(&queue), ["agy-c1", "agy-loud"]);

    // The next worker replays the queue, and its first request gets no answer yet.
    t.store.hold_writes.store(true, Ordering::SeqCst);
    let arrived = t.store.writes.load(Ordering::SeqCst);
    let args = t.worker_args("loud", None);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let worker = t.start(&args);
    until("the replay sends an entry", || {
        t.store.writes.load(Ordering::SeqCst) > arrived
    })
    .await;

    let forget = t.start(&["forget", "c1", "--yes"]);
    until("the conversation is marked", || {
        mark(t.data(), "c1") == "forgotten"
    })
    .await;
    give_it_time().await;
    assert!(!forget.is_finished(), "it has to wait for the replay");
    t.store.hold_writes.store(false, Ordering::SeqCst);

    let (worker, forget) = (worker.await.unwrap(), forget.await.unwrap());
    assert_eq!(worker.exit_code, 0, "{}", worker.stderr);
    assert_eq!(forget.exit_code, 0, "{}{}", forget.stdout, forget.stderr);
    let left = queued_sessions(&queue);
    assert!(!left.is_empty(), "the other conversation keeps its entry");
    assert!(left.iter().all(|session| session == "agy-loud"), "{left:?}");
}

// ── When a step fails ──────────────────────────────────────────────────────

/// Without the server the local part is still done, the command says what is left and fails, and
/// the same command finishes the job once the server is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_run_finishes_what_an_unreachable_server_left() {
    let t = Setup::new().await;
    t.populate();
    let down = [
        ("OPENVIKING_URL", "http://127.0.0.1:9"),
        ("OPENVIKING_API_KEY", "key"),
    ];
    let before = t.files();
    let out = t.forget_with(&["c1"], &down);
    assert_eq!(out.exit_code, 1, "a preview that saw half: {}", out.stdout);
    assert!(
        out.stdout.contains("queue      5 entries"),
        "{}",
        out.stdout
    );
    assert!(out.stderr.contains("could not be asked"), "{}", out.stderr);
    assert_eq!(t.files(), before);

    let out = t.forget_with(&["c1", "--yes", "--memories"], &down);
    assert_eq!(out.exit_code, 1, "{}{}", out.stdout, out.stderr);
    for id in ["c1", "s1", "s2"] {
        assert_eq!(mark(t.data(), id), "forgotten", "{id}");
    }
    assert!(!queue_path(t.data(), "").exists());
    for left in ["agy-c1", "agy-s1", "agy-s2"] {
        assert!(out.stderr.contains(left), "{left}: {}", out.stderr);
    }
    assert!(!out.stdout.contains("Forgotten."), "{}", out.stdout);
    assert_eq!(t.store.session_ids().len(), 5, "nothing was reached");

    let again = printed_command(&out.stderr, "forget c1 --yes --memories");
    let out = t.paste(&again);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    assert!(
        out.stdout.contains("deleted    3 memories"),
        "{}",
        out.stdout
    );
    assert_eq!(t.store.session_ids(), ["agy-other", "agy-other-sub"]);
}

/// The settings can name another server than the one that has the conversation. That one having
/// nothing is no success, also when some messages have not left the offline queue yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_without_the_sent_messages_is_no_success() {
    let t = Setup::new().await;
    t.populate();
    let another = Setup::new().await;
    let url = format!("http://{}/store", another.server.addr);
    let there = [
        ("OPENVIKING_URL", url.as_str()),
        ("OPENVIKING_API_KEY", "key"),
    ];
    // Three of the 42 messages are queued.
    let reason = format!("this machine has sent 39 messages, but {url} has no session agy-c1");
    let before = t.files();
    let out = t.forget_with(&["c1"], &there);
    assert_eq!(out.exit_code, 1, "{}", out.stdout);
    assert!(out.stderr.contains(&reason), "{}", out.stderr);
    assert!(!out.stdout.contains("--yes"), "{}", out.stdout);
    assert_eq!(t.files(), before);

    for _ in 0..2 {
        let out = t.forget_with(&["c1", "--yes", "--memories"], &there);
        assert_eq!(out.exit_code, 1, "{}", out.stdout);
        assert!(out.stderr.contains(&reason), "{}", out.stderr);
        assert!(!out.stdout.contains("Forgotten."), "{}", out.stdout);
        assert_eq!(mark(t.data(), "c1"), "forgotten");
    }
    assert_eq!(
        t.store.session_ids().len(),
        5,
        "the right one was not asked"
    );

    let out = t.forget(&["c1", "--yes", "--memories"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    assert_eq!(t.store.session_ids(), ["agy-other", "agy-other-sub"]);
}

/// Why the server may not have what was sent, word for word as `learned` says it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_session_comes_with_the_reasons() {
    let t = Setup::new().await;
    let sent = json!({"total_captured_turns": 39, "last_byte_offset": 9});
    put_state(t.data(), "c1", sent);
    let expected = format!(
        "ov-agy forget: this machine has sent 39 messages, but http://{}/store has no session \
         agy-c1.\n\
         It was deleted there, by hand or by the server's cleanup of old sessions \
         (`directory_expire`, OpenViking 0.6.0+), or it is on another server: run this again with \
         the settings of that one.\n",
        t.server.addr
    );
    for args in [
        &["c1"][..],
        &["c1", "--yes"],
        &["c1", "--yes", "--memories"],
    ] {
        let out = t.forget(args);
        assert_eq!(out.exit_code, 1, "{args:?}: {}", out.stdout);
        assert_eq!(out.stderr, expected, "{args:?}");
    }
}

/// Messages that never left the offline queue are on no server. They are gone after the first run,
/// also when that did not reach the server, and the next one does not ask for them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conversation_no_server_ever_got_can_be_forgotten() {
    let t = Setup::new().await;
    t.store.refuse("POST sessions/", 503, SERVER_ERROR);
    t.capture("c1", None);
    assert_eq!(state(t.data(), "c1").unwrap()["total_captured_turns"], 1);
    assert_eq!(queued_sessions(&active_wal_path(t.data())), ["agy-c1"]);
    let out = t.forget(&["c1"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));

    let down = [
        ("OPENVIKING_URL", "http://127.0.0.1:9"),
        ("OPENVIKING_API_KEY", "key"),
    ];
    let out = t.forget_with(&["c1", "--yes"], &down);
    assert_eq!(out.exit_code, 1, "{}", out.stdout);
    assert!(
        out.stdout.contains("queue      1 entry deleted"),
        "{}",
        out.stdout
    );
    let out = t.forget(&["c1", "--yes"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    assert!(out.stdout.contains("Forgotten."), "{}", out.stdout);
}

/// A session counts as deleted when the server says that it does not have it. A refused delete, an
/// acknowledged one that did nothing and a 404 page of something else than `OpenViking` do not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_that_may_still_be_there_is_a_failure() {
    let t = Setup::new().await;
    t.populate();
    t.store.refuse("DELETE sessions/agy-s1", 500, SERVER_ERROR);
    let out = t.forget(&["c1", "--yes"]);
    assert_eq!(out.exit_code, 1, "{}{}", out.stdout, out.stderr);
    let reason = "agy-s1: HTTP 500: disk on fire  ov-agy forget other --yes\n";
    assert!(out.stderr.contains(reason), "{}", out.stderr);
    assert!(
        out.stderr.contains("Not deleted on the server: agy-s1."),
        "{}",
        out.stderr
    );
    assert!(!out.stdout.contains("Forgotten."), "{}", out.stdout);
    let left = ["agy-other", "agy-other-sub", "agy-s1"];
    assert_eq!(t.store.session_ids(), left, "the others are deleted");

    for request in ["DELETE sessions/agy-s1", "GET sessions/agy-s1"] {
        t.store.accept_everything();
        t.store.refuse(request, 404, "<html>no such page</html>");
        let out = t.forget(&["c1", "--yes"]);
        assert_eq!(out.exit_code, 1, "{request}: {}{}", out.stdout, out.stderr);
    }

    t.store.accept_everything();
    t.store.keep_sessions.store(true, Ordering::SeqCst);
    let out = t.forget(&["c1", "--yes"]);
    assert_eq!(out.exit_code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stderr.contains("Not deleted on the server: agy-s1."),
        "{}",
        out.stderr
    );
    assert_eq!(t.store.session_ids(), left);

    t.store.keep_sessions.store(false, Ordering::SeqCst);
    let out = t.forget(&["c1", "--yes"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    assert_eq!(t.store.session_ids(), ["agy-other", "agy-other-sub"]);
}

/// A memory that cannot be read or deleted stays, is named with the reason in the same line, and
/// keeps the sessions, because they hold the list a second run needs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_memory_that_fails_keeps_the_sessions() {
    let t = Setup::new().await;
    t.populate();
    let unreadable = format!("GET content/read {}", memory("events/found.md"));
    t.store.refuse(&unreadable, 403, ACCESS_DENIED);
    let out = t.forget(&["c1"]);
    assert_eq!(out.exit_code, 0, "{}", out.stderr);
    assert!(
        out.stdout.contains("created    2 memories"),
        "{}",
        out.stdout
    );
    assert!(
        out.stdout.contains(&format!(
            "  failed     1 memory could not be read: kept\n               {} (HTTP 403: Access \
             denied  ov-agy forget other --yes)\n",
            memory("events/found.md")
        )),
        "{}",
        out.stdout
    );

    let undeletable = format!("DELETE fs {}", memory("events/plan.md"));
    t.store.refuse(&undeletable, 500, SERVER_ERROR);
    let out = t.forget(&["c1", "--yes", "--memories"]);
    assert_eq!(out.exit_code, 1, "{}{}", out.stdout, out.stderr);
    assert!(
        out.stdout.contains("deleted    1 memory\n"),
        "{}",
        out.stdout
    );
    for name in ["events/found.md", "events/plan.md"] {
        assert!(out.stdout.contains(&memory(name)), "{}", out.stdout);
        assert!(t.store.memory_names().contains(&name.to_string()));
    }
    assert_eq!(t.store.session_ids().len(), 5, "the sessions hold the list");
    assert!(
        out.stderr.contains("agy-c1, agy-s1, agy-s2"),
        "{}",
        out.stderr
    );
    printed_command(&out.stderr, "forget c1 --yes --memories");

    t.store.accept_everything();
    let out = t.forget(&["c1", "--yes", "--memories"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    assert!(
        out.stdout.contains("deleted    2 memories"),
        "{}",
        out.stdout
    );
    assert_eq!(t.store.session_ids(), ["agy-other", "agy-other-sub"]);
}

// ── Commits ────────────────────────────────────────────────────────────────

/// While the server still extracts memories from a commit nothing is deleted there: the extraction
/// would write more after the list was read, and into the session after it was deleted. That goes
/// for a commit without a record, for one with the first part of it, and for an older one when the
/// newest has failed already.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_extraction_stops_before_the_server_deletes_anything() {
    let half = || record(&[["events/half.md", "Half."]], &[], &[]);
    let pending = Archive::without_record("pending");
    let half_done = Archive {
        record: Some(half()),
        ..pending.clone()
    };
    let failed = Archive::without_record("failed");
    for (running, later) in [
        (pending, None),
        (half_done.clone(), None),
        (half_done, Some(failed)),
    ] {
        let t = Setup::new().await;
        put_state(t.data(), "c1", json!({}));
        put_state(t.data(), "s1", json!({"root_conversation_id": "c1"}));
        put_queue(t.data(), "", queued_entry("agy-c1").as_bytes());
        let finished = record(&[["events/plan.md", "The plan."]], &[], &[]);
        t.store.session("agy-c1", 2, vec![Archive::done(finished)]);
        let of_subagent = |second: Archive| {
            let first = Archive::done(record(&[], &[], &[]));
            let archives = [first, second].into_iter().chain(later.clone());
            t.store.session("agy-s1", 4, archives.collect());
        };
        of_subagent(running);
        t.store.memory("events/plan.md", "The plan.");
        t.store.memory("events/half.md", "Half.");

        let out = t.forget(&["c1"]);
        assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
        let line = "  running    the server still extracts memories from archive_002 of agy-s1";
        assert!(out.stdout.contains(line), "{}", out.stdout);

        t.store.take_requests();
        for args in [&["c1", "--yes"][..], &["c1", "--yes", "--memories"]] {
            let out = t.forget(args);
            assert_eq!(out.exit_code, 1, "{args:?}: {}{}", out.stdout, out.stderr);
            assert!(
                out.stderr.contains("archive_002 of agy-s1"),
                "{}",
                out.stderr
            );
            printed_command(&out.stderr, &format!("forget {}", args.join(" ")));
        }
        assert_eq!(mark(t.data(), "c1"), "forgotten", "the local part is done");
        assert!(!queue_path(t.data(), "").exists());
        let requests = t.store.take_requests();
        assert!(
            !requests.iter().any(|request| request.starts_with("DELETE")),
            "{requests:#?}"
        );

        of_subagent(Archive::done(half()));
        let out = t.forget(&["c1", "--yes", "--memories"]);
        assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
        assert_eq!(t.store.session_ids(), Vec::<String>::new());
        assert_eq!(t.store.memory_names(), Vec::<String>::new());
    }
}

/// The server commits a session by itself when it is large or idle, which can be after the command
/// has looked at it. The session stays then, because the extraction would go on without it and
/// nothing would list what it writes. The next run takes both.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_commit_after_the_first_look_keeps_its_session() {
    let t = Setup::new().await;
    t.populate();
    t.store.commits_itself.store(true, Ordering::SeqCst);
    let out = t.forget(&["c1", "--yes", "--memories"]);
    assert_eq!(out.exit_code, 1, "{}{}", out.stdout, out.stderr);
    for text in ["agy-c1 was committed", "Not deleted on the server: agy-c1."] {
        assert!(out.stderr.contains(text), "{}", out.stderr);
    }
    let left = ["agy-c1", "agy-other", "agy-other-sub"];
    assert_eq!(t.store.session_ids(), left);

    t.store.memory("events/late.md", "Late.");
    {
        let late = record(&[["events/late.md", "Late."]], &[], &[]);
        let mut sessions = t.store.sessions.lock().unwrap();
        let archives = &mut sessions.get_mut("agy-c1").unwrap().archives;
        *archives.last_mut().unwrap() = Archive::done(late);
    }
    let out = t.paste(&printed_command(&out.stderr, "forget c1 --yes --memories"));
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    let late = format!(
        "deleted    1 memory\n               {}\n",
        memory("events/late.md")
    );
    assert!(out.stdout.contains(&late), "{}", out.stdout);
    assert_eq!(t.store.session_ids(), ["agy-other", "agy-other-sub"]);
}

/// A commit without a record and one without an archive may have written memories nobody can list.
/// The command says so and goes on. One that failed can have a record of what it wrote before that.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commits_without_a_record_are_counted() {
    let t = Setup::new().await;
    put_state(t.data(), "c1", json!({}));
    let failed = |record| Archive {
        record,
        ..Archive::without_record("failed")
    };
    let plan = record(&[["events/plan.md", "The plan."]], &[], &[]);
    let found = record(&[["events/found.md", "It was the cache."]], &[], &[]);
    let session = Session {
        messages: 9,
        archives: vec![
            failed(None),
            Archive::done(plan),
            Archive::without_record("completed"),
            failed(Some(found)),
        ],
        lost_commits: 1,
    };
    let sessions = || t.store.sessions.lock().unwrap();
    sessions().insert("agy-c1".to_string(), session);
    t.store.memory("events/plan.md", "The plan.");
    t.store.memory("events/found.md", "It was the cache.");

    let out = t.forget(&["c1"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    assert!(
        out.stdout.contains("agy-c1: 9 messages, 5 commits\n"),
        "{}",
        out.stdout
    );
    let line = "  unlisted   any memories of 3 commits that left no record\n";
    assert!(out.stdout.contains(line), "{}", out.stdout);
    assert!(
        out.stdout.contains("created    2 memories"),
        "{}",
        out.stdout
    );

    let out = t.forget(&["c1", "--yes", "--memories"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    assert!(out.stdout.contains(line), "{}", out.stdout);
    assert_eq!(t.store.session_ids(), Vec::<String>::new());
    assert_eq!(t.store.memory_names(), Vec::<String>::new());
}

// ── Which conversations, and where ─────────────────────────────────────────

/// A conversation is forgotten in every product, also in one that has only queued turns of it or
/// has never seen it: it may continue there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_data_directory_is_covered() {
    let t = Setup::new().await;
    let cli = t.product_data("antigravity-cli");
    let desktop = t.product_data("antigravity");
    let ide = t.product_data("antigravity-ide");
    put_state(&cli, "c1", json!({}));
    put_state(&desktop, "c1", json!({}));
    put_state(&desktop, "s1", json!({"root_conversation_id": "c1"}));
    let queued = ["agy-c1", "agy-s1", "agy-other"].map(queued_entry).concat();
    for dir in [&cli, &desktop, &ide] {
        put_queue(dir, &"a".repeat(64), queued.as_bytes());
    }
    let nothing_written = Archive::done(record(&[], &[], &[]));
    t.store.session("agy-c1", 1, vec![nothing_written]);
    t.store.session("agy-s1", 1, Vec::new());

    let out = t.forget(&["c1", "--yes"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    assert!(!out.stdout.contains("memories"), "{}", out.stdout);
    assert!(
        [
            "Conversation c1 (cli, desktop",
            "Conversation c1 (desktop, cli"
        ]
        .iter()
        .any(|start| out.stdout.starts_with(start)),
        "{}",
        out.stdout
    );
    assert!(out.stdout.contains("6 entries deleted"), "{}", out.stdout);
    for dir in [&cli, &desktop, &ide] {
        assert_eq!(mark(dir, "c1"), "forgotten", "{}", dir.display());
        let queue = queue_path(dir, &"a".repeat(64));
        assert_eq!(queued_sessions(&queue), ["agy-other"], "{}", dir.display());
    }
    assert_eq!(mark(&desktop, "s1"), "forgotten");
    assert_eq!(state(&cli, "s1"), None);
    assert_eq!(t.store.session_ids(), Vec::<String>::new());

    // The directory of runs outside agy had neither state nor a queue.
    assert_eq!(mark(t.data(), "c1"), "forgotten");
    t.capture("c1", None);
    assert_eq!(t.store.session_ids(), Vec::<String>::new());
}

/// The server shows one peer nothing of what another one remembers, and a conversation can have had
/// several. So it is asked as none of them, whatever the state, the folder and the environment say.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_peer_hides_a_memory_of_the_conversation() {
    let t = Setup::new().await;
    let work = t.temp.path().join("work/app");
    fs::create_dir_all(work.join(".openviking")).unwrap();
    let config = json!({"peer": {"id": "of-the-folder"}}).to_string();
    fs::write(work.join(".openviking/config.json"), config).unwrap();
    let of_peer = |peer: &str| format!("viking://user/alice/peers/{peer}/memories/events/plan.md");
    let peers = ["the-first", "the-last", "of-the-folder", "of-the-user"];
    let mut finished = record(&[["events/plan.md", "The plan."]; 4], &[], &[]);
    for (at, peer) in peers.iter().enumerate() {
        finished["operations"]["adds"][at]["uri"] = json!(of_peer(peer));
    }
    let state = json!({"workspace": work.display().to_string(), "peer_id": "the-last"});
    put_state(t.data(), "c1", state);
    for id in ["c1", "unknown-here"] {
        let commit = Archive::done(finished.clone());
        t.store.session(&format!("agy-{id}"), 1, vec![commit]);
        for peer in peers {
            let mut memories = t.store.memories.lock().unwrap();
            memories.insert(of_peer(peer), "The plan.".to_string());
        }
        let args = [id, "--yes", "--memories"];
        let out = t.forget_with(&args, &[("OPENVIKING_PEER_ID", "of-the-user")]);
        assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""), "{id}");
        assert!(
            out.stdout.contains("deleted    4 memories"),
            "{}",
            out.stdout
        );
        assert!(t.store.memories.lock().unwrap().is_empty(), "{id}");
    }
}

/// Without local state the server is asked, unless the offline queue has entries of it. agy may
/// still have the conversation in any product, so all of them get the mark.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conversation_only_the_server_knows_is_marked_in_every_product() {
    let t = Setup::new().await;
    let cli = t.product_data("antigravity-cli");
    let desktop = t.product_data("antigravity");
    t.store.session("agy-old", 5, Vec::new());

    let down = [("OPENVIKING_URL", "http://127.0.0.1:9")];
    let before = t.files();
    let out = t.forget_with(&["old", "--yes"], &down);
    assert_eq!(out.exit_code, 1, "{}{}", out.stdout, out.stderr);
    assert_eq!(t.files(), before, "nobody knows yet whether it exists");

    let out = t.forget(&["old"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    assert!(
        out.stdout
            .starts_with("Conversation old (no state on this machine)\n"),
        "{}",
        out.stdout
    );
    let subagents = "  unlisted   sessions of subagents: only the state of";
    assert!(out.stdout.contains(subagents), "{}", out.stdout);
    assert_eq!(t.files(), before);

    put_queue(&desktop, "", queued_entry("agy-queued").as_bytes());
    for id in ["old", "queued"] {
        let out = t.forget(&[id, "--yes"]);
        assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""), "{id}");
        let hint = "on another machine, run the command there too";
        assert!(out.stdout.contains(hint), "{}", out.stdout);
        for dir in [cli.as_path(), &desktop, t.data()] {
            assert_eq!(mark(dir, id), "forgotten", "{id} in {}", dir.display());
        }
    }
    assert!(!queue_path(&desktop, "").exists());
    assert_eq!(t.store.session_ids(), Vec::<String>::new());
    let never_used = t.paths.ov_home.join("agy-plugin");
    assert!(!never_used.exists(), "no directory is created for a mark");

    // The marks do not make it a conversation of this machine.
    for (args, text) in [
        (&["old"][..], "Nothing is left to delete"),
        (
            &["old", "--yes"],
            "on another machine, run the command there",
        ),
    ] {
        let out = t.forget(args);
        assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
        let start = "Conversation old (no state on this machine)\n";
        assert!(out.stdout.starts_with(start), "{}", out.stdout);
        assert!(out.stdout.contains(text), "{}", out.stdout);
    }
}

/// The marks go into every data directory, and a terminal's `status` reads the one with the newest
/// state. That has to be the one of the conversation, not the one that got its mark last.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_product_of_the_conversation_stays_the_active_one() {
    let t = Setup::new().await;
    let products = ["antigravity", "antigravity-cli", "antigravity-ide"];
    let in_terminal: Vec<(String, String)> = t
        .envs
        .iter()
        .filter(|(key, _)| key != "OPENVIKING_PLUGIN_DATA")
        .cloned()
        .collect();
    let host = || {
        let out = run_with(&["status", "--json", "--offline"], &in_terminal);
        let status: Value = serde_json::from_str(&out.stdout).unwrap();
        status["host"].clone()
    };
    for (at, product) in products.iter().enumerate() {
        let id = format!("c{at}");
        let used = json!({"last_byte_offset": 9, "total_captured_turns": 1});
        put_state(&t.product_data(product), &id, used);
        t.store.session(&format!("agy-{id}"), 1, Vec::new());
    }
    for (at, id, name) in [(1, "c1", "cli"), (0, "c0", "desktop"), (2, "c2", "ide")] {
        let out = run_with(&["forget", id, "--yes"], &in_terminal);
        assert_eq!(out.exit_code, 0, "{}", out.stderr);
        assert_eq!(host(), name, "after {id}");

        // Linux gives files that are written within 10 ms of each other the same time.
        let written = products.map(|product| {
            let mark = t.product_data(product).join(format!("state/{id}.json"));
            fs::metadata(mark).unwrap().modified().unwrap()
        });
        for (other, time) in written.iter().enumerate().filter(|(other, _)| *other != at) {
            let ahead = written[at].duration_since(*time).unwrap_or_default();
            let least = Duration::from_millis(10);
            assert!(ahead > least, "{id}: {ahead:?} after {}", products[other]);
        }
    }
}

/// A subagent's id covers that subagent alone. The output names the conversation it belongs to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subagent_is_forgotten_without_its_conversation() {
    let t = Setup::new().await;
    t.populate();
    let out = t.forget(&["s1"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    let start = "Subagent s1 of conversation c1 (~/plugin-data, ~/work/app, last active 2h ago)\n";
    assert!(out.stdout.starts_with(start), "{}", out.stdout);
    assert!(!out.stdout.contains("subagents"), "{}", out.stdout);

    let out = t.forget(&["s1", "--yes", "--memories"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    assert_eq!(mark(t.data(), "s1"), "forgotten");
    assert_eq!(mark(t.data(), "c1"), "");
    assert_eq!(mark(t.data(), "s2"), "");
    assert_eq!(
        t.store.session_ids(),
        ["agy-c1", "agy-other", "agy-other-sub", "agy-s2"]
    );
    let memories = t.store.memory_names();
    assert!(!memories.contains(&"events/found.md".to_string()));
    assert!(
        memories.contains(&"events/decision.md".to_string()),
        "the subagent only updated it"
    );
}

/// Only its state says which conversation a subagent belongs to. After a month the sweep removes
/// the state of those whose transcript is gone, and of no other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subagent_that_was_idle_for_a_month_is_still_found() {
    let t = Setup::new().await;
    let transcript = |id: &str| t.temp.path().join(format!("{id}.jsonl"));
    for (id, days) in [("c1", 2), ("s1", 31), ("s2", 31)] {
        fs::write(transcript(id), "{}\n").unwrap();
        let mut idle = json!({"updated_at_ms": now_ms() - days * 24 * HOUR_MS,
            "total_captured_turns": 3, "last_byte_offset": 3,
            "transcript_path": transcript(id).display().to_string()});
        if id.starts_with('s') {
            idle["root_conversation_id"] = json!("c1");
        }
        put_state(t.data(), id, idle);
        t.store.session(&format!("agy-{id}"), 3, Vec::new());
    }
    fs::remove_file(transcript("s2")).unwrap();

    let cwd = t.temp.path().display().to_string();
    let swept = run_with(&["sweep", "--cwd", &cwd], &t.envs);
    assert_eq!(swept.exit_code, 0, "{}", swept.stderr);
    for (id, stays) in [("c1", true), ("s1", true), ("s2", false)] {
        assert_eq!(state(t.data(), id).is_some(), stays, "{id}");
    }
    let out = t.forget(&["c1", "--yes"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    assert_eq!(t.store.session_ids(), ["agy-s2"]);
}

// ── Staying forgotten ──────────────────────────────────────────────────────

/// A sweep lists the states once and then takes its time: it commits the idle conversations one by
/// one and removes old state in between. What has changed by then is not old any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sweep_under_way_leaves_a_new_mark_alone() {
    let t = Setup::new().await;
    // The order of the sweep is not known, so many of both kinds take turns. Some old state then
    // comes after the first commit.
    let mut old = Vec::new();
    for at in 0..24 {
        let id = format!("c{at}");
        let idle = |days: u64| json!({"updated_at_ms": now_ms() - days * 24 * HOUR_MS});
        let mut state = idle(31);
        if at % 3 == 0 {
            let path = t.temp.path().join(format!("{id}.jsonl"));
            let message = json!({"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"Where do the backups live?"});
            write_transcript(&path, &[message]);
            state = idle(2);
            state["transcript_path"] = json!(path);
        } else {
            old.push(id.clone());
        }
        put_state(t.data(), &id, state);
    }

    t.store.hold_writes.store(true, Ordering::SeqCst);
    let cwd = t.temp.path().display().to_string();
    let sweep = t.start(&["sweep", "--cwd", &cwd]);
    let writes = || t.store.writes.load(Ordering::SeqCst);
    until("the sweep sends a turn", || writes() > 0).await;
    old.retain(|id| state(t.data(), id).is_some());
    let [forgotten, back, untouched, ..] = &old[..] else {
        panic!("the sweep still has old state before it: {old:?}")
    };
    let out = t.forget(&[forgotten, "--yes"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    // The first message after a month: a hook writes to the state.
    let mut resumed = state(t.data(), back).unwrap();
    resumed["last_recall_hash"] = json!("5f");
    put_state(t.data(), back, resumed.clone());

    t.store.hold_writes.store(false, Ordering::SeqCst);
    let swept = sweep.await.unwrap();
    assert_eq!((swept.exit_code, swept.stderr.as_str()), (0, ""));
    assert_eq!(mark(t.data(), forgotten), "forgotten");
    assert_eq!(state(t.data(), back), Some(resumed));
    assert_eq!(state(t.data(), untouched), None);
}

/// Turns that end after the deletion are not captured, neither in the conversation nor in a
/// subagent that starts later. Such a subagent gets its own mark, for runs that do not name the
/// conversation it belongs to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn later_turns_and_later_subagents_are_not_captured() {
    let t = Setup::new().await;
    t.capture("c1", None);
    t.capture("s1", Some("c1"));
    assert_eq!(t.store.session_ids(), ["agy-c1", "agy-s1"]);

    let out = t.forget(&["c1", "--yes"]);
    assert_eq!((out.exit_code, out.stderr.as_str()), (0, ""));
    t.store.take_requests();

    t.capture("c1", None);
    t.capture("s1", Some("c1"));
    t.capture("late", Some("c1"));
    t.capture("late", None);
    assert_eq!(t.store.session_ids(), Vec::<String>::new());
    assert_eq!(t.store.take_requests(), Vec::<String>::new());
    assert_eq!(mark(t.data(), "late"), "forgotten");
    let late = state(t.data(), "late").unwrap();
    assert_eq!(late["root_conversation_id"], "c1");

    t.capture("elsewhere", Some("c2"));
    assert_eq!(t.store.session_ids(), ["agy-elsewhere"]);
    assert_eq!(mark(t.data(), "elsewhere"), "");
}

/// A subagent can start after the command has looked for subagents and before the conversation is
/// marked, here because the command waits for a lock. It gets its mark like the others.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subagent_that_appears_before_the_mark_is_marked_as_well() {
    let t = Setup::new().await;
    t.capture("c1", None);
    let lock = t.data().join("locks/c1.lock");
    let lock = OpenOptions::new().write(true).open(lock).unwrap();
    lock.lock().unwrap();
    let forget = t.start(&["forget", "c1", "--yes"]);
    give_it_time().await;
    assert_eq!(mark(t.data(), "c1"), "", "it has to wait for the lock");
    put_state(t.data(), "s1", json!({"root_conversation_id": "c1"}));
    lock.unlock().unwrap();

    let out = forget.await.unwrap();
    assert_eq!(out.exit_code, 0, "{}{}", out.stdout, out.stderr);
    for id in ["c1", "s1"] {
        assert_eq!(mark(t.data(), id), "forgotten", "{id}");
    }
}

/// A subagent that is being captured for the first time when its conversation is forgotten has no
/// finished state yet. Its session is deleted all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_subagent_in_its_first_capture_is_not_missed() {
    let t = Setup::new().await;
    t.capture("c1", None);
    t.store.hold_writes.store(true, Ordering::SeqCst);
    let arrived = t.store.writes.load(Ordering::SeqCst);
    let args = t.worker_args("s1", Some("c1"));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let worker = t.start(&args);
    until("the subagent's turn is on its way", || {
        t.store.writes.load(Ordering::SeqCst) > arrived
    })
    .await;

    let forget = t.start(&["forget", "c1", "--yes"]);
    until("the conversation is marked", || {
        mark(t.data(), "c1") == "forgotten"
    })
    .await;
    give_it_time().await;
    t.store.hold_writes.store(false, Ordering::SeqCst);

    let (worker, forget) = (worker.await.unwrap(), forget.await.unwrap());
    assert_eq!(worker.exit_code, 0, "{}", worker.stderr);
    assert_eq!(forget.exit_code, 0, "{}{}", forget.stdout, forget.stderr);
    assert_eq!(t.store.session_ids(), Vec::<String>::new());
    assert_eq!(mark(t.data(), "s1"), "forgotten");
}
