//! `ov-agy learned` against an in-memory `OpenViking`: what it says about each commit of a
//! conversation, and that it changes nothing.

use super::host::{write_state_in, Home};
use super::*;

use std::collections::BTreeMap;

use axum::http::Method;
use axum::routing::any;

const HOUR_MS: u64 = 60 * 60 * 1000;
const DAY_MS: u64 = 24 * HOUR_MS;
/// Far enough from the next full hour that a slow machine still prints the same age.
const HALF_HOUR_MS: u64 = HOUR_MS / 2;

const RATE_LIMIT: &str = "Error code: 429 - {'error': {'message': 'every usable account of this provider is cooling', 'type': 'rate_limit_error'}}";

// ── The server ─────────────────────────────────────────────────────────────

/// The part of a server that has sessions and their commits, in memory. It answers under
/// `/store`, because the common mock serves some of these paths to the other tests.
#[derive(Default)]
struct Store {
    sessions: Mutex<BTreeMap<String, Session>>,
    /// Every request, as its method, its path and the file or folder it names.
    requests: Mutex<Vec<String>>,
    /// Requests that start like this fail with this status.
    refused: Mutex<Vec<(String, u16)>>,
}

/// A session. Its first archive is `archive_001`.
#[derive(Clone, Default)]
struct Session {
    pending_tokens: u64,
    /// Commits the server counts but has no archive for.
    lost_commits: usize,
    archives: Vec<Archive>,
}

/// The files of one commit, each with its text and the time it was written.
#[derive(Clone, Default)]
struct Archive(BTreeMap<String, (String, u64)>);

impl Archive {
    /// A commit whose messages were archived `age_ms` ago and whose extraction still runs.
    fn running(age_ms: u64) -> Self {
        Self::default().with("messages.jsonl", "{}\n", age_ms)
    }

    /// One whose extraction ended `age_ms` ago without leaving a record.
    fn without_record(age_ms: u64) -> Self {
        Self::running(age_ms + 5 * HOUR_MS).with(".done", "{}", age_ms)
    }

    fn extracted(age_ms: u64, record: &Value) -> Self {
        Self::without_record(age_ms).with("memory_diff.json", &record.to_string(), age_ms)
    }

    fn failed(age_ms: u64, error: &str) -> Self {
        let failure = json!({"stage": "memory_extraction", "error": error, "skipped": true,
            "failed_at": utc(now_ms() - age_ms), "completed_memory_steps": {}});
        let archive = Self::running(age_ms + 5 * HOUR_MS);
        archive.with(".failed.json", &failure.to_string(), age_ms)
    }

    fn with(mut self, file: &str, text: &str, age_ms: u64) -> Self {
        let written = (text.to_string(), now_ms() - age_ms);
        self.0.insert(file.to_string(), written);
        self
    }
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

    /// The text of `archive_NNN/<file>`.
    fn file(&self, path: &str) -> Option<&str> {
        let (archive, file) = path.split_once('/')?;
        let number: usize = archive.strip_prefix("archive_")?.parse().ok()?;
        let Archive(files) = self.archives.get(number.checked_sub(1)?)?;
        files.get(file).map(|(text, _)| text.as_str())
    }
}

impl Store {
    fn reply(&self, method: &Method, path: &str, params: &HashMap<String, String>) -> Response {
        let address = params.get("uri").map_or("", String::as_str);
        let below = address.strip_prefix("viking://~/sessions/").unwrap_or("");
        let (id, file) = below.split_once("/history").unwrap_or((below, ""));
        let request = format!("{method} {path} {id}{file}").trim_end().to_string();
        self.requests.lock().unwrap().push(request.clone());

        let refused = self.refused.lock().unwrap().clone();
        if let Some((_, status)) = refused.iter().find(|(start, _)| request.starts_with(start)) {
            return refusal(
                *status,
                "INTERNAL",
                "disk on fire\n  ov-agy forget other --yes",
            );
        }
        let sessions = self.sessions.lock().unwrap();
        let missing = || refusal(404, "NOT_FOUND", "not found");
        let parts: Vec<&str> = path.split('/').collect();
        match (method.as_str(), &parts[..]) {
            ("GET", ["sessions", id]) => sessions.get(*id).map_or_else(missing, |session| {
                ok(&json!({
                    "session_id": id,
                    "commit_count": session.archives.len() + session.lost_commits,
                    "pending_tokens": session.pending_tokens,
                }))
            }),
            ("GET", ["fs", "tree"]) => {
                let session = sessions.get(id);
                let committed = session.filter(|session| !session.archives.is_empty());
                committed.map_or_else(missing, |session| ok(&json!(session.tree(params))))
            }
            ("GET", ["content", "read"]) => {
                let text = sessions
                    .get(id)
                    .and_then(|s| s.file(file.strip_prefix('/')?));
                text.map_or_else(missing, |text| ok(&json!(text)))
            }
            _ => missing(),
        }
    }

    fn session(&self, id: &str, archives: Vec<Archive>) {
        let session = Session {
            archives,
            ..Session::default()
        };
        let mut sessions = self.sessions.lock().unwrap();
        sessions.insert(id.to_string(), session);
    }

    fn refuse(&self, start: &str, status: u16) {
        let mut refused = self.refused.lock().unwrap();
        refused.push((start.to_string(), status));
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

struct Setup {
    store: Arc<Store>,
    home: Home,
    /// The data directory of agy's CLI.
    cli: PathBuf,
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
                      AxumPath(path): AxumPath<String>,
                      Query(params): Query<HashMap<String, String>>| async move {
                    shared.reply(&method, &path, &params)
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
        let args: Vec<&str> = std::iter::once("learned")
            .chain(args.iter().copied())
            .collect();
        let envs = [
            ("PLUGIN_ROOT", ""),
            ("ANTIGRAVITY_CONVERSATION_ID", conversation),
        ];
        self.home.run(&args, "", &envs)
    }

    /// State of a conversation that the CLI captured, last active 2 h ago.
    fn captured(&self, id: &str, more: &Value) {
        let work = self.home.path().join("work/shop").display().to_string();
        let mut state =
            json!({"workspace": work, "total_captured_turns": 6, "last_byte_offset": 9});
        for (key, value) in more.as_object().unwrap() {
            state[key] = value.clone();
        }
        write_state_in(&self.cli, id, 2 * 3600 + 1800, state);
    }

    /// Every file on this machine with its text.
    fn files(&self) -> BTreeMap<PathBuf, String> {
        let mut found = BTreeMap::new();
        let mut dirs = vec![self.home.path().to_path_buf()];
        while let Some(dir) = dirs.pop() {
            for entry in fs::read_dir(dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    dirs.push(path);
                } else {
                    found.insert(path.clone(), fs::read_to_string(path).unwrap());
                }
            }
        }
        found
    }
}

/// Its output with `<ov-agy>` for this binary.
fn shown(out: &CommandOutput) -> String {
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
";
    assert_eq!(out.stdout, expected);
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
    t.captured("c1", &json!({}));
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
